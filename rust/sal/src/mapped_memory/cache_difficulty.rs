//! `sal/mapped_memory/cache_difficulty_state.hpp`: the read cache's lottery and
//! the controller that sets its odds.
//!
//! A read of an object in a read-only segment draws a random number; the
//! object is a candidate for the cache if the number falls in a gap below
//! `u64::MAX` whose width is `u64::MAX - difficulty`, divided by the object's
//! size in cache lines (a large object must be read proportionally more often
//! to be worth its bytes). The compactor moves the candidates into the cache
//! and tells this state how many bytes that was; every few seconds the gap is
//! scaled by `expected bytes / actual bytes`, so that the bytes moved per
//! window come to the cache's size: a write budget.
//!
//! The state is mapped, shared with the C++ implementation, and persistent:
//! the difficulty, the interval and the totals survive a reopen. Its plain
//! (non-atomic) words are the compactor's alone; the difficulty is read by
//! every reader and stored by the compactor; the totals are added to by the
//! compactor and read by whoever reports.
//!
//! The arithmetic is the C++'s, word for word: a store written by one
//! implementation is continued by the other.

use super::allocator_state::cache_difficulty as cd;
use crate::mapping::MemRegion;
use core::sync::atomic::Ordering::Relaxed;

/// `sal::max_cacheable_object_size`: a larger object is never a candidate.
pub const MAX_CACHEABLE_OBJECT_SIZE: u32 = 4096;
/// `sal::cacheline_size`: the unit an object's size is normalized by.
const CACHELINE: u64 = 128;

/// The mapped state. `at` is where it starts in `region`: the allocator
/// state's [`super::allocator_state::OFFSET_CACHE_DIFFICULTY`], or 0 over a
/// buffer of its own (tests).
#[derive(Clone, Copy)]
pub(crate) struct CacheDifficulty<'a> {
    region: &'a MemRegion,
    at: usize,
}

/// A point of `std::chrono::system_clock`, in that clock's own ticks since
/// the epoch, which is how the C++ keeps `_last_update` in the file:
/// nanoseconds where the C++ is built with libstdc++ (Linux), microseconds
/// with libc++ (macOS).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ClockTicks(pub i64);

impl ClockTicks {
    /// Ticks in a millisecond.
    pub const PER_MS: i64 = if cfg!(target_os = "linux") {
        1_000_000
    } else {
        1_000
    };

    pub fn now() -> ClockTicks {
        let since = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        ClockTicks((since.as_nanos() / (1_000_000 / Self::PER_MS as u128)) as i64)
    }
    pub fn plus_ms(self, ms: i64) -> ClockTicks {
        ClockTicks(self.0 + ms * Self::PER_MS)
    }
    /// `duration_cast<milliseconds>(self - earlier)`: truncated toward zero.
    fn ms_since(self, earlier: ClockTicks) -> i64 {
        self.0.wrapping_sub(earlier.0) / Self::PER_MS
    }
}

/// Where a promotion went from and to, for the totals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Promotion {
    pub source_was_pinned: bool,
    pub destination_is_pinned: bool,
    /// How near the source segment is to being the next one unpinned, in
    /// parts per million (0 for a source that is not pinned).
    pub demote_pressure_ppm: u32,
}

impl<'a> CacheDifficulty<'a> {
    pub fn new(region: &'a MemRegion, at: usize) -> Self {
        CacheDifficulty { region, at }
    }
    #[inline]
    fn off(&self, field: usize) -> usize {
        self.at + (field - super::allocator_state::OFFSET_CACHE_DIFFICULTY)
    }
    #[inline]
    fn total(&self, field: usize) -> &core::sync::atomic::AtomicU64 {
        self.region.atomic_u64(self.off(field))
    }

    /// The constructor's state: a cache of `cache_bytes`, a window of a
    /// minute, the initial difficulty, everything else zero.
    pub fn init(&self, cache_bytes: u64, now: ClockTicks) {
        self.region.fill(self.at, cd::SIZE, 0);
        self.region
            .write::<u64>(self.off(cd::TOTAL_CACHE_SIZE), cache_bytes);
        self.region.write::<i64>(self.off(cd::LAST_UPDATE), now.0);
        self.region
            .write::<i64>(self.off(cd::FREQUENCY_WINDOW_MS), 60_000);
        self.region
            .write::<u64>(self.off(cd::CACHE_DIFFICULTY), cd::INITIAL_DIFFICULTY);
    }

    /// `configure_cache(cache_bytes, window)`: the budget and the window it is
    /// spread over. Stored as atomics here (the C++ has plain stores, which is
    /// one family of gofractally/psitri#53: the compactor reads both while the
    /// caller writes them); the compactor takes both once per update
    /// ([`Self::settings`]).
    pub fn configure(&self, cache_bytes: u64, window_sec: u64) {
        self.total(cd::TOTAL_CACHE_SIZE).store(cache_bytes, Relaxed);
        self.total(cd::FREQUENCY_WINDOW_MS)
            .store(window_sec.wrapping_mul(1000), Relaxed);
    }

    /// (cache bytes, window in milliseconds) as they are now.
    pub fn settings(&self) -> (u64, i64) {
        (
            self.total(cd::TOTAL_CACHE_SIZE).load(Relaxed),
            self.total(cd::FREQUENCY_WINDOW_MS).load(Relaxed) as i64,
        )
    }

    /// `get_cache_difficulty()`.
    #[inline]
    pub fn difficulty(&self) -> u64 {
        self.total(cd::CACHE_DIFFICULTY).load(Relaxed)
    }
    /// (Tests, and a store that is told its difficulty.)
    pub fn set_difficulty(&self, difficulty: u64) {
        self.total(cd::CACHE_DIFFICULTY).store(difficulty, Relaxed);
    }

    /// `should_cache(random, size_bytes)`: whether a read that drew `random`
    /// makes an object of `size_bytes` a candidate.
    #[inline]
    pub fn should_cache(&self, random: u64, size_bytes: u32) -> bool {
        should_cache(self.difficulty(), random, size_bytes)
    }

    /// `target_promoted_bytes_per_sec()` for the given settings.
    fn target_bytes_per_sec(cache_bytes: u64, window_ms: i64) -> u64 {
        if window_ms <= 0 {
            return 0;
        }
        // (u64 arithmetic that wraps, as the C++'s does.)
        cache_bytes.wrapping_mul(1000) / window_ms as u64
    }
    /// The budget as a rate: bytes a second.
    pub fn target_promoted_bytes_per_sec(&self) -> u64 {
        let (cache_bytes, window_ms) = self.settings();
        Self::target_bytes_per_sec(cache_bytes, window_ms)
    }

    fn bytes_since_update(&self) -> u64 {
        self.region.read::<u64>(self.off(cd::BYTES_SINCE_UPDATE))
    }
    fn last_update(&self) -> ClockTicks {
        ClockTicks(self.region.read::<i64>(self.off(cd::LAST_UPDATE)))
    }

    /// `compactor_policy_satisfied_bytes(bytes, now)`: bytes that count toward
    /// the budget, whether they were moved or found already where they belong.
    /// The compactor's thread only.
    fn policy_satisfied(&self, bytes: u64, now: ClockTicks) {
        let since = self.bytes_since_update().wrapping_add(bytes);
        self.region
            .write::<u64>(self.off(cd::BYTES_SINCE_UPDATE), since);
        if bytes != 0 {
            self.total(cd::TOTAL_POLICY_SATISFIED_BYTES)
                .fetch_add(bytes, Relaxed);
        }
        self.update_difficulty(now);
    }

    /// `compactor_promote_bytes(bytes, now)`: the two-argument form. With no
    /// bytes it is the controller's tick, once per promotion pass.
    pub fn promote_bytes(&self, bytes: u64, now: ClockTicks) {
        self.policy_satisfied(bytes, now);
        if bytes != 0 {
            self.total(cd::TOTAL_PROMOTED_BYTES)
                .fetch_add(bytes, Relaxed);
        }
    }

    /// `compactor_promote_bytes(bytes, source_was_pinned, destination_is_pinned,
    /// demote_pressure_ppm, now)`: an object was moved.
    pub fn promoted(&self, bytes: u64, how: Promotion, now: ClockTicks) {
        self.policy_satisfied(bytes, now);
        if bytes == 0 {
            return;
        }
        let add = |field: usize, n: u64| {
            self.total(field).fetch_add(n, Relaxed);
        };
        add(cd::TOTAL_PROMOTED_BYTES, bytes);
        if how.destination_is_pinned {
            if how.source_was_pinned {
                add(cd::TOTAL_HOT_TO_HOT_PROMOTIONS, 1);
                add(cd::TOTAL_HOT_TO_HOT_PROMOTED_BYTES, bytes);
                add(
                    cd::TOTAL_HOT_TO_HOT_DEMOTE_PRESSURE_PPM,
                    how.demote_pressure_ppm as u64,
                );
                add(
                    cd::TOTAL_HOT_TO_HOT_BYTE_DEMOTE_PRESSURE_PPM,
                    (how.demote_pressure_ppm as u64).wrapping_mul(bytes),
                );
            } else {
                add(cd::TOTAL_COLD_TO_HOT_PROMOTIONS, 1);
                add(cd::TOTAL_COLD_TO_HOT_PROMOTED_BYTES, bytes);
            }
        } else {
            add(cd::TOTAL_PROMOTED_TO_COLD_PROMOTIONS, 1);
            add(cd::TOTAL_PROMOTED_TO_COLD_BYTES, bytes);
        }
    }

    /// `compactor_skip_young_hot_bytes(bytes, demote_pressure_ppm, now)`: a
    /// candidate that is already in a pinned segment young enough to stay
    /// there. Its bytes count toward the budget without being moved.
    pub fn skipped_young_hot(&self, bytes: u64, demote_pressure_ppm: u32, now: ClockTicks) {
        self.policy_satisfied(bytes, now);
        if bytes == 0 {
            return;
        }
        self.total(cd::TOTAL_YOUNG_HOT_SKIPS).fetch_add(1, Relaxed);
        self.total(cd::TOTAL_YOUNG_HOT_SKIPPED_BYTES)
            .fetch_add(bytes, Relaxed);
        self.total(cd::TOTAL_YOUNG_HOT_SKIP_DEMOTE_PRESSURE_PPM)
            .fetch_add(demote_pressure_ppm as u64, Relaxed);
        self.total(cd::TOTAL_YOUNG_HOT_SKIP_BYTE_DEMOTE_PRESSURE_PPM)
            .fetch_add((demote_pressure_ppm as u64).wrapping_mul(bytes), Relaxed);
    }

    /// `compactor_update_difficulty(now)`: the controller. An update is due
    /// when the update interval (a 64th of the window, between one and five
    /// seconds) has passed, or sooner once the interval's share of the budget
    /// has arrived. The gap is then scaled by expected over actual bytes,
    /// eightfold with none, and moved by no more than a factor of four down
    /// or eight up.
    ///
    /// The budget and the window are taken once, here, so that one update
    /// works with one pair of settings whatever a setter does meanwhile.
    fn update_difficulty(&self, now: ClockTicks) {
        let (cache_bytes, target_ms) = self.settings();
        let elapsed_ms = now.ms_since(self.last_update());
        if elapsed_ms <= 0 || target_ms <= 0 {
            return;
        }
        let target_bps = Self::target_bytes_per_sec(cache_bytes, target_ms);
        if target_bps == 0 {
            return;
        }
        let update_ms = (target_ms / 64).clamp(1000, 5000);
        let mut target_bytes_for_update = ((target_bps as u128 * update_ms as u128) / 1000) as u64;
        if target_bytes_for_update == 0 {
            target_bytes_for_update = 1;
        }
        let actual_bytes = self.bytes_since_update();
        if elapsed_ms < update_ms && actual_bytes < target_bytes_for_update {
            return;
        }
        let mut expected_bytes = ((target_bps as u128 * elapsed_ms as u128) / 1000) as u64;
        if expected_bytes == 0 {
            expected_bytes = 1;
        }
        const MAX: u64 = u64::MAX;
        let mut current_gap = MAX - self.difficulty();
        if current_gap == 0 {
            current_gap = 1;
        }
        let mut new_gap = if actual_bytes == 0 {
            // nothing useful arrived in this interval: relax quickly
            if current_gap > MAX / 8 {
                MAX
            } else {
                current_gap * 8
            }
        } else {
            let mut scaled = current_gap as u128 * expected_bytes as u128 / actual_bytes as u128;
            if scaled == 0 {
                scaled = 1;
            }
            if scaled > MAX as u128 {
                scaled = MAX as u128;
            }
            scaled as u64
        };
        let mut min_gap = current_gap / 4;
        if min_gap == 0 {
            min_gap = 1;
        }
        let max_gap = if current_gap > MAX / 8 {
            MAX
        } else {
            current_gap * 8
        };
        if new_gap < min_gap {
            new_gap = min_gap;
        }
        if new_gap > max_gap {
            new_gap = max_gap;
        }
        self.total(cd::CACHE_DIFFICULTY)
            .store(MAX - new_gap, Relaxed);
        self.region
            .write::<u64>(self.off(cd::BYTES_SINCE_UPDATE), 0);
        self.region.write::<i64>(self.off(cd::LAST_UPDATE), now.0);
    }

    /// Starts the interval again: after the budget or the window was changed,
    /// so that bytes counted against the old target are not held against the
    /// new one (the second family of gofractally/psitri#53). The compactor's
    /// thread only.
    pub fn restart_interval(&self, now: ClockTicks) {
        self.region
            .write::<u64>(self.off(cd::BYTES_SINCE_UPDATE), 0);
        self.region.write::<i64>(self.off(cd::LAST_UPDATE), now.0);
    }

    /// The totals, for whoever reports ([`CacheTotals`]).
    pub fn totals(&self) -> CacheTotals {
        let get = |field: usize| self.total(field).load(Relaxed);
        CacheTotals {
            policy_satisfied_bytes: get(cd::TOTAL_POLICY_SATISFIED_BYTES),
            promoted_bytes: get(cd::TOTAL_PROMOTED_BYTES),
            hot_to_hot_promotions: get(cd::TOTAL_HOT_TO_HOT_PROMOTIONS),
            hot_to_hot_promoted_bytes: get(cd::TOTAL_HOT_TO_HOT_PROMOTED_BYTES),
            hot_to_hot_demote_pressure_ppm: get(cd::TOTAL_HOT_TO_HOT_DEMOTE_PRESSURE_PPM),
            hot_to_hot_byte_demote_pressure_ppm: get(cd::TOTAL_HOT_TO_HOT_BYTE_DEMOTE_PRESSURE_PPM),
            young_hot_skips: get(cd::TOTAL_YOUNG_HOT_SKIPS),
            young_hot_skipped_bytes: get(cd::TOTAL_YOUNG_HOT_SKIPPED_BYTES),
            young_hot_skip_demote_pressure_ppm: get(cd::TOTAL_YOUNG_HOT_SKIP_DEMOTE_PRESSURE_PPM),
            young_hot_skip_byte_demote_pressure_ppm: get(
                cd::TOTAL_YOUNG_HOT_SKIP_BYTE_DEMOTE_PRESSURE_PPM,
            ),
            cold_to_hot_promotions: get(cd::TOTAL_COLD_TO_HOT_PROMOTIONS),
            cold_to_hot_promoted_bytes: get(cd::TOTAL_COLD_TO_HOT_PROMOTED_BYTES),
            promoted_to_cold_promotions: get(cd::TOTAL_PROMOTED_TO_COLD_PROMOTIONS),
            promoted_to_cold_bytes: get(cd::TOTAL_PROMOTED_TO_COLD_BYTES),
        }
    }
}

/// `cache_difficulty_state::should_cache` for a given difficulty.
#[inline]
pub(crate) fn should_cache(difficulty: u64, random: u64, size_bytes: u32) -> bool {
    if size_bytes > MAX_CACHEABLE_OBJECT_SIZE {
        return false;
    }
    let mut clines = (size_bytes as u64 + CACHELINE - 1) / CACHELINE;
    if clines == 0 {
        clines = 1;
    }
    let gap = u64::MAX - difficulty;
    if gap == 0 {
        return random == u64::MAX;
    }
    let mut adjusted = gap / clines;
    if adjusted == 0 {
        adjusted = 1;
    }
    random >= u64::MAX - adjusted
}

/// The read cache's totals since the store was created (they are in the
/// mapped state and are not reset when the store is opened).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheTotals {
    /// Bytes that counted toward the budget: moved, or already hot and young.
    pub policy_satisfied_bytes: u64,
    /// Bytes moved.
    pub promoted_bytes: u64,
    pub hot_to_hot_promotions: u64,
    pub hot_to_hot_promoted_bytes: u64,
    pub hot_to_hot_demote_pressure_ppm: u64,
    pub hot_to_hot_byte_demote_pressure_ppm: u64,
    pub young_hot_skips: u64,
    pub young_hot_skipped_bytes: u64,
    pub young_hot_skip_demote_pressure_ppm: u64,
    pub young_hot_skip_byte_demote_pressure_ppm: u64,
    pub cold_to_hot_promotions: u64,
    pub cold_to_hot_promoted_bytes: u64,
    /// Moved into a segment that is not pinned.
    pub promoted_to_cold_promotions: u64,
    pub promoted_to_cold_bytes: u64,
}

#[cfg(test)]
mod tests {
    //! `libraries/sal/test/read_cache_tests.cpp`, the tests of the state alone.
    use super::*;

    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    struct State {
        _words: Box<[u64; cd::SIZE / 8]>,
        region: MemRegion,
        start: ClockTicks,
    }
    impl State {
        fn new() -> State {
            let mut words = Box::new([0u64; cd::SIZE / 8]);
            // SAFETY: the buffer is owned by this struct, which outlives the
            // region; nothing else points into it.
            let region = unsafe { MemRegion::new(words.as_mut_ptr().cast(), cd::SIZE) };
            let start = ClockTicks::now();
            let state = State {
                _words: words,
                region,
                start,
            };
            state.get().init(32 * 32 * MIB, start);
            state
        }
        fn get(&self) -> CacheDifficulty<'_> {
            CacheDifficulty::new(&self.region, 0)
        }
        fn gap(&self) -> u64 {
            u64::MAX - self.get().difficulty()
        }
    }

    #[test]
    fn a_new_state_is_the_constructors() {
        let s = State::new();
        assert_eq!(s.get().difficulty(), cd::INITIAL_DIFFICULTY);
        assert_eq!(s.get().settings(), (GIB, 60_000));
        assert_eq!(s.get().totals(), CacheTotals::default());
    }

    #[test]
    fn difficulty_stays_high_after_one_idle_update() {
        // "cache difficulty stays above half the range after one zero-byte update"
        let s = State::new();
        s.get().promote_bytes(0, s.start.plus_ms(10_000));
        assert!(s.get().difficulty() > 1u64 << 63);
    }

    #[test]
    fn configure_sets_the_budget_and_the_window() {
        let s = State::new();
        s.get().configure(8 * GIB, 18_000);
        assert_eq!(s.get().settings(), (8 * GIB, 18_000_000));
        assert_eq!(s.get().target_promoted_bytes_per_sec(), 8 * GIB / 18_000);
    }

    #[test]
    fn undershoot_relaxes_the_gap_eightfold_each_update() {
        let s = State::new();
        s.get().configure(GIB, 600);
        let gap = s.gap();
        s.get().promote_bytes(0, s.start.plus_ms(5_000));
        assert_eq!(s.gap(), gap * 8);
        s.get().promote_bytes(0, s.start.plus_ms(10_000));
        assert_eq!(s.gap(), gap * 64);
    }

    #[test]
    fn overshoot_tightens_the_gap_by_no_more_than_four() {
        let s = State::new();
        s.get().configure(GIB, 600);
        let gap = s.gap();
        // sixteen times the bytes five seconds are to bring
        let target = s.get().target_promoted_bytes_per_sec() * 5;
        s.get().promote_bytes(16 * target, s.start.plus_ms(5_000));
        assert_eq!(s.gap(), gap / 4);
    }

    #[test]
    fn an_update_comes_early_once_the_intervals_bytes_have_arrived() {
        let s = State::new();
        s.get().configure(GIB, 600);
        let gap = s.gap();
        // before the interval and under its share: nothing
        s.get().promote_bytes(1, s.start.plus_ms(1_000));
        assert_eq!(s.gap(), gap);
        // the whole interval's share after one second of five: five times too fast
        let share = s.get().target_promoted_bytes_per_sec() * 5;
        s.get().promote_bytes(share, s.start.plus_ms(1_000));
        assert_eq!(s.gap(), gap / 4, "scaled by 1/5, held at a quarter");
    }

    #[test]
    fn a_larger_object_needs_a_rarer_draw() {
        // a draw between the thresholds of one and of two cache lines
        let difficulty = cd::INITIAL_DIFFICULTY;
        let gap = u64::MAX - difficulty;
        let random = u64::MAX - gap + gap / 4;
        assert!(should_cache(difficulty, random, 128));
        assert!(!should_cache(difficulty, random, 256));
        assert!(should_cache(difficulty, u64::MAX, 4096));
        assert!(
            !should_cache(difficulty, u64::MAX, 4097),
            "too large to cache at any draw"
        );
        assert!(should_cache(difficulty, u64::MAX, 0), "no size is one line");
        // no gap at all: only the one draw
        assert!(should_cache(u64::MAX, u64::MAX, 64));
        assert!(!should_cache(u64::MAX, u64::MAX - 1, 64));
        // the whole range: every draw
        assert!(should_cache(0, 0, 128));
    }

    #[test]
    fn the_totals_say_where_bytes_went() {
        let s = State::new();
        let now = s.start;
        let cold_to_hot = Promotion {
            source_was_pinned: false,
            destination_is_pinned: true,
            demote_pressure_ppm: 0,
        };
        let hot_to_hot = Promotion {
            source_was_pinned: true,
            destination_is_pinned: true,
            demote_pressure_ppm: 250_000,
        };
        let to_cold = Promotion {
            source_was_pinned: false,
            destination_is_pinned: false,
            demote_pressure_ppm: 0,
        };
        s.get().promoted(100, cold_to_hot, now);
        s.get().promoted(200, hot_to_hot, now);
        s.get().promoted(300, to_cold, now);
        s.get().skipped_young_hot(50, 10_000, now);
        s.get().promoted(0, hot_to_hot, now);
        s.get().skipped_young_hot(0, 999, now);
        assert_eq!(
            s.get().totals(),
            CacheTotals {
                policy_satisfied_bytes: 650,
                promoted_bytes: 600,
                hot_to_hot_promotions: 1,
                hot_to_hot_promoted_bytes: 200,
                hot_to_hot_demote_pressure_ppm: 250_000,
                hot_to_hot_byte_demote_pressure_ppm: 250_000 * 200,
                young_hot_skips: 1,
                young_hot_skipped_bytes: 50,
                young_hot_skip_demote_pressure_ppm: 10_000,
                young_hot_skip_byte_demote_pressure_ppm: 10_000 * 50,
                cold_to_hot_promotions: 1,
                cold_to_hot_promoted_bytes: 100,
                promoted_to_cold_promotions: 1,
                promoted_to_cold_bytes: 300,
            }
        );
    }

    #[test]
    fn no_budget_or_no_window_leaves_the_difficulty_alone() {
        let s = State::new();
        s.get().configure(0, 600);
        s.get().promote_bytes(0, s.start.plus_ms(60_000));
        assert_eq!(s.get().difficulty(), cd::INITIAL_DIFFICULTY);
        s.get().configure(GIB, 0);
        s.get().promote_bytes(0, s.start.plus_ms(120_000));
        assert_eq!(s.get().difficulty(), cd::INITIAL_DIFFICULTY);
    }

    #[test]
    fn an_idle_cache_relaxes_to_every_read_and_stays() {
        let s = State::new();
        s.get().configure(GIB, 600);
        for step in 1..=10 {
            s.get().promote_bytes(0, s.start.plus_ms(5_000 * step));
        }
        assert_eq!(s.get().difficulty(), 0);
    }

    #[test]
    fn a_restarted_interval_forgets_what_was_counted() {
        let s = State::new();
        s.get().configure(GIB, 600);
        let gap = s.gap();
        let share = s.get().target_promoted_bytes_per_sec() * 5;
        s.get().promote_bytes(share / 2, s.start.plus_ms(100));
        s.get().restart_interval(s.start.plus_ms(200));
        // half a share again: with the first half it would have been an update
        s.get().promote_bytes(share / 2, s.start.plus_ms(300));
        assert_eq!(s.gap(), gap);
    }
}
