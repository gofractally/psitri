//! `sal/session_io.hpp`: what a store's users read and write, counted where it
//! costs them next to nothing (gofractally/psitri#63).
//!
//! # The rules every counter here keeps
//!
//! * **One writer, no locked instruction.** Each of the 64 session numbers has
//!   a block of 64-bit words on cache lines of its own ([`SessionIo`], aligned
//!   to 128 bytes). A session is used by one thread at a time, so its block
//!   has one writer, which adds with a load and a relaxed store. No other
//!   session writes those lines.
//! * **A sampler sums.** Whoever reports (a health sample, a monitor) loads the
//!   words with relaxed loads. A sum may be a few events behind; it is never
//!   wrong by more than what was under way.
//! * **Totals only.** Nothing here reads a clock. A rate is two readings and
//!   the time between them, worked out by the sampler.
//! * **Only what the code has in hand.** A size that was just read, a branch
//!   that was already taken. Nothing is looked up for a counter on a path a
//!   user waits on.
//!
//! # Where the blocks live
//!
//! In the memory of the process that has the store open for writing, owned by
//! what the allocator and its [`crate::HealthReader`]s share: not in a file.
//! The figures are since this open (as `session_ops.bin`'s are, which is
//! zeroed at every open and read by no other process), so a file would add
//! only a layout to keep. A store opened read-only has no sessions and no
//! counts. A block is zero when the store is opened and is not cleared when
//! its number is given to a new session: sums over the blocks do not decrease
//! while the store is open.
//!
//! # What is counted, and where
//!
//! | word | added by | where |
//! |---|---|---|
//! | `user_read_bytes` | the session's thread | the engine's public reads: bytes of the keys and values handed to the caller |
//! | `user_write_bytes` | the session's thread | the engine's public writes: bytes of the keys and values the caller gave |
//! | `read_samples`, `hot_*`, `cold_*`, the heat table | the session's thread | a read that won the read cache's draw ([`crate::read_cache`]): off the path of a read that loses it |
//!
//! # Hot and cold reads are estimated from the reads the cache samples
//!
//! Whether an object lies in a pinned segment is not something a read knows:
//! it has the object's location, and the segment's state is another word in
//! another place. A read that loses the read cache's draw touches no memory
//! for the cache, and it touches none for these counters either. A read that
//! wins the draw (rare while the store is busy: the difficulty sees to that)
//! already leaves the fast path; there the segment's `pinned` flag is loaded
//! and the read is counted as standing for `1 / p` reads, `p` being the
//! chance it had of winning ([`reads_per_win`]): an object of `c` cache lines
//! wins with `(gap / c + 1) / 2^64`. The sums are unbiased estimates of the
//! reads (and of their bytes) that found their object in a pinned segment and
//! in another one. They cover the objects the read cache considers at all:
//! those of at most 4,096 bytes, read by a user's session (not the
//! compactor's) while the read cache is on. `read_samples` is the number of
//! draws won, which says how much evidence is behind an estimate.
//!
//! The same reads are added to a table of the session's own by segment
//! ([`SessionIoTable::segment_reads`] merges the 64 tables): reads per
//! segment, for a picture of where the reads go.
//!
//! The estimates are kept as `f64` (in the bits of an atomic word): `1 / p`
//! is not a whole number, and rounding it would bias the sums where draws are
//! won often.
//!
//! # Physical writes are measured by the sampler alone
//!
//! Bytes written into segments are the advance of each segment's allocation
//! position, which every allocation moves anyway. [`AllocMeter`] turns two
//! readings of the positions into the bytes allocated between them, with no
//! cost to a writer: see there for what a reading touches.

use crate::config::MAX_SEGMENT_COUNT;
use crate::health::SegmentHealth;
use crate::mapped_memory::allocator_state::segment_meta as meta;
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use core::sync::atomic::{AtomicPtr, AtomicU64};

/// Session numbers (`session_data::session_cap`).
pub const SESSION_CAP: usize = 64;

/// C++ `sal::session_kind`: what a session number is in use for, as its owner
/// said ([`crate::AllocatorSession::set_kind`]). A session is a writer's
/// unless it says otherwise.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum SessionKind {
    /// Allocates and commits.
    Write = 1,
    /// Reads committed trees.
    Read = 2,
    /// A thread of the store's own: the compactor's, the release thread's.
    Background = 3,
}
impl SessionKind {
    fn from_word(word: u64) -> Option<SessionKind> {
        match word {
            1 => Some(SessionKind::Write),
            2 => Some(SessionKind::Read),
            3 => Some(SessionKind::Background),
            _ => None,
        }
    }
}

/// C++ `sal::session_io_counts`: the counters of one session, or their sum
/// over sessions, as a sampler read them. Totals since the store was opened.
/// (The four estimates are kept as `f64` and given here to the nearest whole
/// number.)
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct SessionIoCounts {
    /// Bytes of keys and values the engine handed to its caller.
    pub user_read_bytes: u64,
    /// Bytes of keys and values the engine's caller gave it to write (a
    /// removal counts its key).
    pub user_write_bytes: u64,
    /// Reads that won the read cache's draw: the evidence behind the four
    /// estimates below.
    pub read_samples: u64,
    /// Estimated reads of objects that lay in a pinned segment.
    pub hot_reads: u64,
    /// Estimated bytes of those objects.
    pub hot_read_bytes: u64,
    /// Estimated reads of objects that lay in a segment that was not pinned.
    pub cold_reads: u64,
    /// Estimated bytes of those objects.
    pub cold_read_bytes: u64,
}
impl SessionIoCounts {
    /// Adds `other` to this.
    pub fn add(&mut self, other: &SessionIoCounts) {
        self.user_read_bytes = self.user_read_bytes.wrapping_add(other.user_read_bytes);
        self.user_write_bytes = self.user_write_bytes.wrapping_add(other.user_write_bytes);
        self.read_samples = self.read_samples.wrapping_add(other.read_samples);
        self.hot_reads = self.hot_reads.wrapping_add(other.hot_reads);
        self.hot_read_bytes = self.hot_read_bytes.wrapping_add(other.hot_read_bytes);
        self.cold_reads = self.cold_reads.wrapping_add(other.cold_reads);
        self.cold_read_bytes = self.cold_read_bytes.wrapping_add(other.cold_read_bytes);
    }
}

/// C++ `sal::session_io_row`: one session number as a sampler sees it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct SessionIoRow {
    /// What the number is in use for now; `None`: it is free.
    pub kind: Option<SessionKind>,
    /// Its counters. They are those of every session that has had the number
    /// since the store was opened.
    pub counts: SessionIoCounts,
}

/// Segments one piece of a session's heat table covers.
const HEAT_CHUNK: usize = 1024;
const HEAT_CHUNKS: usize = MAX_SEGMENT_COUNT as usize / HEAT_CHUNK;
const _: () = assert!(MAX_SEGMENT_COUNT as usize % HEAT_CHUNK == 0);
type HeatChunk = [AtomicU64; HEAT_CHUNK];
type HeatDir = [AtomicPtr<HeatChunk>; HEAT_CHUNKS];

/// The words of one session number. See the module documentation.
#[repr(C, align(128))]
pub(crate) struct SessionIo {
    user_read_bytes: AtomicU64,
    user_write_bytes: AtomicU64,
    read_samples: AtomicU64,
    /// The four estimates: `f64` bits.
    hot_reads: AtomicU64,
    hot_read_bytes: AtomicU64,
    cold_reads: AtomicU64,
    cold_read_bytes: AtomicU64,
    /// [`SessionKind`] as a number; 0 while the session number is free.
    kind: AtomicU64,
    /// Estimated reads by segment (`f64` bits), in pieces made when the
    /// session first samples a read in their range: a session that samples
    /// nothing has no table.
    heat: AtomicPtr<HeatDir>,
}
const _: () = assert!(core::mem::size_of::<SessionIo>() == 128);

/// One more, by the word's only writer: a load and a store.
#[inline(always)]
fn add(word: &AtomicU64, by: u64) {
    word.store(word.load(Relaxed).wrapping_add(by), Relaxed);
}
#[inline(always)]
fn add_f64(word: &AtomicU64, by: f64) {
    word.store((f64::from_bits(word.load(Relaxed)) + by).to_bits(), Relaxed);
}
fn load_f64(word: &AtomicU64) -> f64 {
    f64::from_bits(word.load(Relaxed))
}
/// An estimate to the nearest whole number.
fn load_rounded(word: &AtomicU64) -> u64 {
    load_f64(word).round() as u64
}

/// A zeroed boxed array of atomics, made on the heap (a piece of a heat
/// table is 8 KiB: too much for a reader's stack).
fn zeroed_box<T>() -> *mut T {
    let layout = std::alloc::Layout::new::<T>();
    // SAFETY: `T` is an array of atomics here: not zero-sized, and all bytes
    // zero is a valid value of it.
    let p = unsafe { std::alloc::alloc_zeroed(layout) } as *mut T;
    if p.is_null() {
        std::alloc::handle_alloc_error(layout);
    }
    p
}
/// The piece `slot` points to, made if there is none. Only the session's
/// thread makes pieces of its own table; the exchange is so that a use this
/// module does not intend (two threads on one session number) loses a count,
/// not a piece.
fn piece<T>(slot: &AtomicPtr<T>) -> &T {
    let mut p = slot.load(Acquire);
    if p.is_null() {
        let new = zeroed_box::<T>();
        match slot.compare_exchange(core::ptr::null_mut(), new, Release, Acquire) {
            Ok(_) => p = new,
            Err(theirs) => {
                // SAFETY: `new` came from `zeroed_box` just now and was not shared.
                unsafe { drop(Box::from_raw(new)) };
                p = theirs;
            }
        }
    }
    // SAFETY: a piece is freed only when the table is dropped (`Drop for
    // SessionIo`), which borrows it mutably: not while `slot` is borrowed.
    unsafe { &*p }
}

impl SessionIo {
    /// The engine handed `bytes` of keys and values to its caller.
    #[inline(always)]
    pub(crate) fn user_read(&self, bytes: u64) {
        add(&self.user_read_bytes, bytes);
    }
    /// The engine's caller gave `bytes` of keys and values to write.
    #[inline(always)]
    pub(crate) fn user_write(&self, bytes: u64) {
        add(&self.user_write_bytes, bytes);
    }
    /// A read of an object of `size` bytes in `segment` won the read cache's
    /// draw and stands for `reads` reads ([`reads_per_win`]).
    pub(crate) fn sampled_read(&self, segment: u32, pinned: bool, reads: f64, size: u64) {
        add(&self.read_samples, 1);
        let (count, bytes) = if pinned {
            (&self.hot_reads, &self.hot_read_bytes)
        } else {
            (&self.cold_reads, &self.cold_read_bytes)
        };
        add_f64(count, reads);
        add_f64(bytes, reads * size as f64);
        if (segment as usize) < HEAT_CHUNKS * HEAT_CHUNK {
            let dir = piece(&self.heat);
            let chunk = piece(&dir[segment as usize / HEAT_CHUNK]);
            add_f64(&chunk[segment as usize % HEAT_CHUNK], reads);
        }
    }
    pub(crate) fn set_kind(&self, kind: Option<SessionKind>) {
        self.kind.store(kind.map_or(0, |k| k as u64), Relaxed);
    }
    fn row(&self) -> SessionIoRow {
        SessionIoRow {
            kind: SessionKind::from_word(self.kind.load(Relaxed)),
            counts: SessionIoCounts {
                user_read_bytes: self.user_read_bytes.load(Relaxed),
                user_write_bytes: self.user_write_bytes.load(Relaxed),
                read_samples: self.read_samples.load(Relaxed),
                hot_reads: load_rounded(&self.hot_reads),
                hot_read_bytes: load_rounded(&self.hot_read_bytes),
                cold_reads: load_rounded(&self.cold_reads),
                cold_read_bytes: load_rounded(&self.cold_read_bytes),
            },
        }
    }
    /// Adds this session's estimated reads of the first `out.len()` segments.
    fn add_segment_reads(&self, out: &mut [f64]) {
        let dir = self.heat.load(Acquire);
        if dir.is_null() {
            return;
        }
        // SAFETY: as in `piece`: freed only by `drop`.
        let dir = unsafe { &*dir };
        for (slot, out) in dir.iter().zip(out.chunks_mut(HEAT_CHUNK)) {
            let chunk = slot.load(Acquire);
            if chunk.is_null() {
                continue;
            }
            // SAFETY: as above.
            let chunk = unsafe { &*chunk };
            for (word, total) in chunk.iter().zip(out) {
                *total += load_f64(word);
            }
        }
    }
}
impl Drop for SessionIo {
    fn drop(&mut self) {
        let dir = *self.heat.get_mut();
        if dir.is_null() {
            return;
        }
        // SAFETY: the pointers came from `zeroed_box` (`piece`), and nothing
        // else refers to them: `&mut self`.
        unsafe {
            for slot in (*dir).iter_mut() {
                let chunk = *slot.get_mut();
                if !chunk.is_null() {
                    drop(Box::from_raw(chunk));
                }
            }
            drop(Box::from_raw(dir));
        }
    }
}

/// The blocks of the 64 session numbers.
pub(crate) struct SessionIoTable {
    rows: Box<[SessionIo; SESSION_CAP]>,
}
impl Default for SessionIoTable {
    fn default() -> SessionIoTable {
        let rows = zeroed_box::<[SessionIo; SESSION_CAP]>();
        // SAFETY: from `zeroed_box`, not shared; all bytes zero is a valid
        // `SessionIo` (zero counters, no kind, a null table).
        SessionIoTable {
            rows: unsafe { Box::from_raw(rows) },
        }
    }
}
impl SessionIoTable {
    pub(crate) fn session(&self, session: u32) -> &SessionIo {
        &self.rows[session as usize]
    }
    /// One row per session number, into the first 64 of `out`. Returns how
    /// many were written.
    pub(crate) fn rows(&self, out: &mut [SessionIoRow]) -> usize {
        let n = out.len().min(SESSION_CAP);
        for (row, out) in self.rows.iter().zip(&mut out[..n]) {
            *out = row.row();
        }
        n
    }
    /// The counters summed over the 64 numbers, and the numbers in use by
    /// kind: (read, write, background).
    pub(crate) fn totals(&self) -> (SessionIoCounts, [u32; 3]) {
        let mut sum = SessionIoCounts::default();
        let mut kinds = [0u32; 3];
        for row in self.rows.iter() {
            let row = row.row();
            sum.add(&row.counts);
            match row.kind {
                Some(SessionKind::Read) => kinds[0] += 1,
                Some(SessionKind::Write) => kinds[1] += 1,
                Some(SessionKind::Background) => kinds[2] += 1,
                None => {}
            }
        }
        (sum, kinds)
    }
    /// Estimated reads of each of the first `out.len()` segments since the
    /// store was opened, summed over the sessions' tables.
    pub(crate) fn segment_reads(&self, out: &mut [f64]) {
        out.fill(0.0);
        for row in self.rows.iter() {
            row.add_segment_reads(out);
        }
    }
}

/// C++ `sal::reads_per_win`: how many reads a read that won the read cache's
/// draw stands for: one over its chance of winning. `should_cache` lets a
/// read of an object of `size_bytes` win when its random number is one of the
/// top `adjusted + 1` of the 2^64, `adjusted` being the difficulty's gap
/// divided by the object's size in cache lines (at least 1).
///
/// The arithmetic is spelled out because the C++ must give the same number
/// for the same arguments: `2^64 / (adjusted + 1)` in `f64`, the divisor
/// converted from the `u64` (saturated at `u64::MAX`).
pub fn reads_per_win(difficulty: u64, size_bytes: u32) -> f64 {
    const CACHELINE: u64 = 128;
    const TWO_64: f64 = 18_446_744_073_709_551_616.0;
    let clines = ((size_bytes as u64 + CACHELINE - 1) / CACHELINE).max(1);
    let gap = u64::MAX - difficulty;
    if gap == 0 {
        // only the one number `u64::MAX` wins
        return TWO_64;
    }
    let adjusted = (gap / clines).max(1);
    TWO_64 / adjusted.saturating_add(1) as f64
}

/// C++ `sal::alloc_meter`: bytes allocated in the store's segments, measured
/// from outside by the advance of each segment's allocation position.
///
/// Give it a reading of every segment ([`crate::HealthReader::segments`] and
/// [`crate::HealthReader::segment_alloc_positions`], taken together) as often
/// as a rate is wanted. Each call returns the bytes allocated since the call
/// before (0 for the first, which only notes where the segments stand) and
/// adds them to [`AllocMeter::allocated_bytes`].
///
/// What is counted is everything that moves an allocation position: the
/// objects users' sessions write and copy, the compactor's copies (also those
/// that promote into the read cache), sync headers and the padding behind
/// them. A segment that was emptied and given out again counts from zero.
///
/// What a reading cannot see: a segment that was given out again *and* written
/// past where it stood, all between two readings, is counted short by where it
/// stood; and what was written to a segment after the last reading of its
/// earlier use is not counted. Both need a whole segment to be written,
/// closed, compacted and reused between two readings.
#[derive(Clone, Debug, Default)]
pub struct AllocMeter {
    /// Bytes allocated since the meter's first reading.
    pub allocated_bytes: u64,
    last: Vec<(u32, u32, u64)>,
    started: bool,
}
impl AllocMeter {
    pub fn new() -> AllocMeter {
        AllocMeter::default()
    }
    /// A reading: `segments[i]` and `positions[i]` are segment `i`'s meta and
    /// allocation position (the shorter of the two slices bounds what is
    /// read). Returns the bytes allocated since the reading before.
    pub fn update(&mut self, segments: &[SegmentHealth], positions: &[u32]) -> u64 {
        let n = segments.len().min(positions.len());
        let mut advance = 0u64;
        for seg in 0..n {
            let (flags, pos, vage) = (segments[seg].flags, positions[seg], segments[seg].vage);
            let (was_flags, was_pos, was_vage) = self.last.get(seg).copied().unwrap_or((0, 0, 0));
            let was_active = was_flags & meta::ACTIVE != 0;
            // Given out again since the last reading: it stands lower than it
            // stood; or it was not being written then and is now; or it was
            // closed then and is closed now with another age (written and
            // closed in between).
            let reused = pos < was_pos
                || (!was_active && flags & meta::ACTIVE != 0)
                || (!was_active && vage != was_vage && pos != was_pos);
            advance += if reused { pos } else { pos - was_pos } as u64;
            if seg < self.last.len() {
                self.last[seg] = (flags, pos, vage);
            } else {
                self.last.push((flags, pos, vage));
            }
        }
        if !self.started {
            self.started = true;
            return 0;
        }
        self.allocated_bytes += advance;
        advance
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_is_its_own_two_lines_and_starts_at_zero() {
        assert_eq!(core::mem::align_of::<SessionIo>(), 128);
        let table = SessionIoTable::default();
        let (sum, kinds) = table.totals();
        assert_eq!(sum, SessionIoCounts::default());
        assert_eq!(kinds, [0, 0, 0]);
        let a = table.session(0) as *const SessionIo as usize;
        let b = table.session(1) as *const SessionIo as usize;
        assert_eq!(b - a, 128);
        assert_eq!(a % 128, 0);
    }

    #[test]
    fn counts_are_summed_and_kinds_counted() {
        let table = SessionIoTable::default();
        table.session(3).user_read(100);
        table.session(3).user_read(28);
        table.session(9).user_write(7);
        table.session(63).user_read(1);
        table.session(3).set_kind(Some(SessionKind::Read));
        table.session(9).set_kind(Some(SessionKind::Write));
        table.session(10).set_kind(Some(SessionKind::Write));
        table.session(11).set_kind(Some(SessionKind::Background));
        let (sum, kinds) = table.totals();
        assert_eq!(sum.user_read_bytes, 129);
        assert_eq!(sum.user_write_bytes, 7);
        assert_eq!(kinds, [1, 2, 1]);
        let mut rows = [SessionIoRow::default(); SESSION_CAP];
        assert_eq!(table.rows(&mut rows), SESSION_CAP);
        assert_eq!(rows[3].kind, Some(SessionKind::Read));
        assert_eq!(rows[3].counts.user_read_bytes, 128);
        assert_eq!(rows[0].kind, None);
        // a number given back keeps its counts
        table.session(3).set_kind(None);
        assert_eq!(table.totals().0.user_read_bytes, 129);
        assert_eq!(table.totals().1, [0, 2, 1]);
    }

    #[test]
    fn sampled_reads_go_to_hot_or_cold_and_to_their_segment() {
        let table = SessionIoTable::default();
        let s = table.session(5);
        s.sampled_read(2, true, 1024.0, 256);
        s.sampled_read(2, true, 1024.0, 128);
        s.sampled_read(7, false, 512.0, 4096);
        table.session(6).sampled_read(7, false, 1.25, 128);
        // far apart: another piece of the table
        table.session(6).sampled_read(5000, true, 2.0, 128);
        let (sum, _) = table.totals();
        assert_eq!(sum.read_samples, 5);
        assert_eq!(sum.hot_reads, 2050);
        assert_eq!(sum.hot_read_bytes, 1024 * 256 + 1024 * 128 + 256);
        // (each session's estimate to the nearest whole number: 512 and 1)
        assert_eq!(sum.cold_reads, 513);
        assert_eq!(sum.cold_read_bytes, 512 * 4096 + 160);
        let mut reads = vec![9.0; 5001];
        table.segment_reads(&mut reads);
        assert_eq!(reads[2], 2048.0);
        assert_eq!(reads[7], 513.25);
        assert_eq!(reads[5000], 2.0);
        assert_eq!(reads.iter().sum::<f64>(), 2563.25);
        // a shorter map takes what it has room for
        let mut few = [1.0; 8];
        table.segment_reads(&mut few);
        assert_eq!(few, [0.0, 0.0, 2048.0, 0.0, 0.0, 0.0, 0.0, 513.25]);
        // a segment number no store has is counted, and put nowhere
        s.sampled_read(u32::MAX, false, 1.0, 128);
        assert_eq!(table.totals().0.read_samples, 6);
    }

    /// The numbers the C++ `sal::reads_per_win` must give too
    /// (`libraries/sal/test`).
    #[test]
    fn reads_per_win_is_one_over_the_chance_of_the_draw() {
        const TWO_64: f64 = 18_446_744_073_709_551_616.0;
        // every read of a one-line object wins
        assert_eq!(reads_per_win(0, 128), 1.0);
        assert_eq!(reads_per_win(0, 1), 1.0);
        assert_eq!(reads_per_win(0, 0), 1.0);
        // two lines: every other read
        assert_eq!(reads_per_win(0, 256), 2.0);
        assert_eq!(reads_per_win(0, 129), 2.0);
        // three lines: 2^64 / ((2^64 - 1) / 3 + 1), a hair under 3
        let three = reads_per_win(0, 384);
        assert!(three > 2.999_999 && three <= 3.0, "{three}");
        assert_eq!(reads_per_win(0, 4096), 32.0);
        // the initial difficulty: one draw in 1024 per cache line
        let initial = 0xFFC0_0000_0000_0000u64;
        assert_eq!(reads_per_win(initial, 128), 1024.0);
        assert_eq!(reads_per_win(initial, 256), 2048.0);
        assert_eq!(reads_per_win(initial, 4096), 32768.0);
        // half of all numbers win
        assert_eq!(reads_per_win(1 << 63, 128), 2.0);
        // the hardest: a gap of one (two numbers win), and of none (one does)
        assert_eq!(reads_per_win(u64::MAX - 1, 128), TWO_64 / 2.0);
        assert_eq!(reads_per_win(u64::MAX - 1, 4096), TWO_64 / 2.0);
        assert_eq!(reads_per_win(u64::MAX, 128), TWO_64);
        // against the draw itself: of the 2^16 numbers spread evenly over the
        // range, as many win as the estimate says
        for (difficulty, size) in [(0u64, 128u32), (0, 384), (1 << 63, 128), (3 << 62, 256)] {
            let wins = (0..1u64 << 16)
                .filter(|i| {
                    crate::mapped_memory::cache_difficulty::should_cache(
                        difficulty,
                        (i << 48) | 0xFFFF_FFFF_FFFF,
                        size,
                    )
                })
                .count() as f64;
            let expected = 65536.0 / reads_per_win(difficulty, size);
            assert!(
                (wins - expected).abs() <= 1.0,
                "{difficulty:#x} {size}: {wins} wins, {expected} expected"
            );
        }
    }

    fn seg(flags: u32, vage: u64) -> SegmentHealth {
        SegmentHealth {
            vage,
            freed: 0,
            flags,
        }
    }

    #[test]
    fn the_meter_counts_the_advance_of_the_positions() {
        use meta::{ACTIVE, FREE, PENDING, READ_ONLY};
        let mut m = AllocMeter::new();
        // the first reading only notes where the segments stand
        assert_eq!(
            m.update(&[seg(ACTIVE, 0), seg(READ_ONLY, 5)], &[1000, 4000]),
            0
        );
        assert_eq!(m.allocated_bytes, 0);
        // the active one advances
        assert_eq!(
            m.update(&[seg(ACTIVE, 0), seg(READ_ONLY, 5)], &[1600, 4000]),
            600
        );
        // it is closed (its last header moves it once more); a third segment
        // appears (the file grew) and is being written
        assert_eq!(
            m.update(
                &[seg(READ_ONLY, 9), seg(READ_ONLY, 5), seg(ACTIVE, 0)],
                &[1728, 4000, 300]
            ),
            128 + 300
        );
        // nothing moves: nothing is counted
        assert_eq!(
            m.update(
                &[seg(READ_ONLY, 9), seg(READ_ONLY, 5), seg(ACTIVE, 0)],
                &[1728, 4000, 300]
            ),
            0
        );
        // segment 1 is emptied and waits; its position stays until it is reused
        assert_eq!(
            m.update(
                &[
                    seg(READ_ONLY, 9),
                    seg(READ_ONLY | PENDING, 5),
                    seg(ACTIVE, 0)
                ],
                &[1728, 4000, 300]
            ),
            0
        );
        assert_eq!(
            m.update(
                &[seg(READ_ONLY, 9), seg(FREE, 5), seg(ACTIVE, 0)],
                &[1728, 4000, 300]
            ),
            0
        );
        // given out again: it counts from zero, also once it stands higher
        // than it stood
        assert_eq!(
            m.update(
                &[seg(READ_ONLY, 9), seg(ACTIVE, 0), seg(ACTIVE, 0)],
                &[1728, 256, 300]
            ),
            256
        );
        assert_eq!(
            m.update(
                &[seg(READ_ONLY, 9), seg(ACTIVE, 0), seg(ACTIVE, 0)],
                &[1728, 5000, 300]
            ),
            5000 - 256
        );
        // segment 0 was freed, reused, written past where it stood and closed,
        // all between two readings: its age tells
        assert_eq!(
            m.update(
                &[seg(READ_ONLY, 12), seg(ACTIVE, 0), seg(ACTIVE, 0)],
                &[2000, 5000, 300]
            ),
            2000
        );
        // reused and still being written, standing lower than it stood
        assert_eq!(
            m.update(
                &[seg(READ_ONLY, 12), seg(ACTIVE, 0), seg(ACTIVE, 0)],
                &[2000, 128, 300]
            ),
            128
        );
        assert_eq!(m.allocated_bytes, 600 + 428 + 256 + 4744 + 2000 + 128);
    }
}
