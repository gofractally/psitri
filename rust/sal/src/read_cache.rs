//! The read cache (the C++ engine's "rcache"): the objects that are read most
//! are moved together, so that what is hot lies in few segments and what is
//! cold is left alone.
//!
//! No object's reads are counted. A read of an object draws a random number
//! against the store's *difficulty* ([`crate::mapped_memory::cache_difficulty`]); an object
//! that is read often wins the draw often. The first win sets a bit in the
//! object's control block, a second win before the decay has cleared that bit
//! sets another and puts the object's address on the reading session's queue
//! ([`crate::mapped_memory::rcache_queue`]). The compactor takes addresses off
//! the queues and moves the objects into its own segment, as it moves any
//! object: a copy, then the control block is pointed at it; the old bytes are
//! freed space. A sweep clears the two bits of every control block once per
//! window, so the two wins have to come within a window.
//!
//! # What a read costs
//!
//! The draw is the session's own generator and one comparison against one
//! shared word that is only ever read here. Nothing shared is written unless
//! the draw wins, and then it is one compare-exchange on the control block the
//! reader has loaded anyway, tried once: a word that another thread changed
//! meanwhile is left for the next read, which is only more randomness. The
//! queue is the session's own (one producer). Nothing waits, nothing loops.
//! (A read that wins is also where the store measures which segments its
//! reads go to: [`crate::session_io`] says what that adds to it.)
//!
//! The draw comes before every other condition (the C++ asks first whether
//! the object lies below its segment's modify boundary, which reads the
//! segment's header): the conditions are independent, and the order only
//! decides what memory a read that loses the draw touches. Here: none.
//!
//! # Disabled
//!
//! With `enable_read_cache` off nothing of this runs: no draw, no sweep
//! thread, no promotion pass, no space asked of the allocator, and the
//! controller does not tick (in the C++ at this revision only the queueing is
//! off).

use crate::allocator::Allocator;
use crate::allocator_session::AllocatorSession;
use crate::control_block::ControlBlockData;
use crate::mapped_memory::allocator_state as state;
use crate::mapped_memory::cache_difficulty::{self, CacheDifficulty, ClockTicks, Promotion};
use crate::numbers::PtrAddress;
use crate::segment_thread::ThreadControl;
use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

/// What a session holds for the read cache: its generator and which queue is
/// its own. Read and written by the session's thread only (the atomic is for
/// the type to be `Sync`, as a [`crate::Reader`] is; it is never contended).
pub struct SessionCache<'a> {
    rng: AtomicU64,
    session: u32,
    /// The session's I/O counters ([`crate::session_io`]): a read that wins
    /// the draw is counted there as hot or cold.
    io: &'a crate::session_io::SessionIo,
}

impl<'a> SessionCache<'a> {
    pub(crate) fn new(session: u32, io: &'a crate::session_io::SessionIo) -> SessionCache<'a> {
        // (Any seed that differs between sessions: nothing of the store's
        // format depends on the sequence.)
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let seed =
            time ^ ((session as u64) << 32) ^ ((std::process::id() as u64) << 17) ^ 0xABBA_7777;
        SessionCache {
            rng: AtomicU64::new(seed),
            session,
            io,
        }
    }
    #[inline(always)]
    pub(crate) fn io(&self) -> &'a crate::session_io::SessionIo {
        self.io
    }

    /// The next number of the session's generator (splitmix64: one addition
    /// and three multiply-shifts, on a word nobody else touches).
    #[inline(always)]
    fn next(&self) -> u64 {
        let mut z = self.rng.load(Relaxed).wrapping_add(0x9E37_79B9_7F4A_7C15);
        self.rng.store(z, Relaxed);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub(crate) fn draw(&self) -> u64 {
        self.next()
    }

    /// `allocator_session::get_ref`'s part for the read cache: the session
    /// read the object `address` (control block word `word`, `size` bytes).
    #[inline(always)]
    pub(crate) fn sampled_read(
        &self,
        alloc: &Allocator,
        address: PtrAddress,
        word: ControlBlockData,
        size: usize,
    ) {
        if !alloc.read_cache_on() {
            return;
        }
        let random = self.next() ^ address.0 as u64;
        if size > cache_difficulty::MAX_CACHEABLE_OBJECT_SIZE as usize {
            return;
        }
        let difficulty = alloc.cache_difficulty_now();
        if !cache_difficulty::should_cache(difficulty, random, size as u32) {
            return;
        }
        self.won(alloc, address, word, size as u32, difficulty);
    }

    /// The draw was won against `difficulty` (rare: the difficulty sees to
    /// that).
    #[cold]
    #[inline(never)]
    fn won(
        &self,
        alloc: &Allocator,
        address: PtrAddress,
        word: ControlBlockData,
        size: u32,
        difficulty: u64,
    ) {
        if word.is_custom() {
            return;
        }
        // The measurement of gofractally/psitri#63, here because this read has
        // left the fast path already: it stands for one over the chance it
        // had of winning (against the difficulty it was drawn against) reads
        // of an object that lay in a pinned segment, or in another one
        // ([`crate::session_io`], which says what this costs the read). An
        // object above its segment's modify boundary is counted too: the
        // cache leaves it alone (below), but it was read where it lies.
        let segment = word.loc().segment();
        self.io.sampled_read(
            segment,
            alloc.segment_is_pinned(segment),
            crate::session_io::reads_per_win(difficulty, size),
            size as u64,
        );
        // Only an object below its segment's modify boundary: one that a
        // writer may still change in place is not the compactor's to move.
        if !alloc.is_read_only_loc(word.loc()) {
            return;
        }
        let Some(cb) = alloc.control_blocks().control_block(address) else {
            return;
        };
        if cb.try_mark_read_cache_pending() {
            // (A full queue: the address is not queued, and its bit stays set
            // until the sweep clears it: nothing else is done about it.)
            let _ = alloc.rcache_queue(self.session).try_push(address);
        }
    }
}

/// `sal::max_cacheable_object_size * 1024 * 2`: the room the promoter makes
/// sure of before it takes a batch of addresses off a queue.
const PROMOTE_BATCH_SPACE: u64 = 1024 * cache_difficulty::MAX_CACHEABLE_OBJECT_SIZE as u64 * 2;
const PROMOTE_BATCH: usize = 1024;

/// What a promotion pass did, for tests and tools.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PromoteStats {
    /// Addresses taken off the queues.
    pub taken: u64,
    /// Objects moved.
    pub moved: u64,
    /// Bytes of their copies.
    pub bytes_moved: u64,
    /// Addresses left on a queue because there was no room to copy into.
    pub deferrals: u64,
}

/// Where the pinned segments' ages lie, for how hard a hot object's segment
/// is pressed to give it up (`demote_pressure_ppm`): the oldest pinned
/// segment is the next to be unpinned, the newest the last.
#[derive(Clone, Copy)]
struct PinnedAges {
    oldest: u64,
    newest: u64,
}
impl PinnedAges {
    fn of(alloc: &Allocator) -> PinnedAges {
        let (mut oldest, mut newest) = (u64::MAX, 0u64);
        for seg in 0..alloc.segment_count() as u32 {
            if alloc.meta_flags(seg).load(Relaxed) & state::segment_meta::PINNED == 0 {
                continue;
            }
            let vage = alloc.segment_vage(seg);
            if vage == 0 {
                continue;
            }
            oldest = oldest.min(vage);
            newest = newest.max(vage);
        }
        PinnedAges { oldest, newest }
    }
    /// 1,000,000 for the oldest pinned segment, 0 for the newest.
    fn demote_pressure_ppm(&self, vage: u64) -> u32 {
        if self.oldest == u64::MAX || self.newest <= self.oldest {
            return 0;
        }
        if vage <= self.oldest {
            return 1_000_000;
        }
        if vage >= self.newest {
            return 0;
        }
        ((self.newest - vage) as u128 * 1_000_000 / (self.newest - self.oldest) as u128) as u32
    }
}

/// `accept_hot_refresh`: whether an object that is already in a pinned
/// segment is moved again, by how soon its segment is to be unpinned.
fn accept_hot_refresh(random: u64, ppm: u32) -> bool {
    if ppm >= 1_000_000 {
        return true;
    }
    if ppm == 0 {
        return false;
    }
    ((((random as u128) * 1_000_000) >> 64) as u32) < ppm
}

/// `allocator::compactor_promote_rcache_data`: takes the addresses the
/// sessions queued and moves their objects into `ses`'s segment (the
/// compactor's). Returns whether a queue still holds addresses.
///
/// The compactor's thread only. Nothing is done, and nothing is asked of the
/// allocator, for a queue that is empty.
pub(crate) fn promote_rcache_data(
    alloc: &Allocator,
    ses: &mut AllocatorSession<'_>,
    stats: &mut PromoteStats,
) -> crate::Result<bool> {
    let difficulty = alloc.cache_difficulty();
    if alloc.take_cache_restart() {
        // the settings changed: nothing measured under the old ones counts
        difficulty.set_difficulty(state::cache_difficulty::INITIAL_DIFFICULTY);
        difficulty.restart_interval(ClockTicks::now());
    }
    let mut more_work = false;
    let mut ages: Option<PinnedAges> = None;
    let mut ids = [PtrAddress(0); PROMOTE_BATCH];
    let cfg = alloc.config_rw();
    for session in 0..state::session_data::SESSION_CAP as u32 {
        let queue = alloc.rcache_queue(session);
        if queue.usage() == 0 {
            continue;
        }
        if !ses.try_ensure_background_space(PROMOTE_BATCH_SPACE)? {
            stats.deferrals += 1;
            return Ok(true);
        }
        let n = queue.pop(&mut ids);
        more_work |= queue.usage() > 0;
        stats.taken += n as u64;
        let ages = *ages.get_or_insert_with(|| PinnedAges::of(alloc));
        // the read lock: the copies read objects, and the session must not be
        // passed by a recycle of anything it reads
        let _ = ses.reader();
        let r = (|| -> crate::Result<()> {
            for &address in &ids[..n] {
                promote_one(alloc, ses, &difficulty, &cfg, ages, address, stats)?;
            }
            Ok(())
        })();
        // given back before the next queue, as after a compacted segment
        ses.release_read_lock();
        r?;
    }
    // the controller's tick, once per pass
    difficulty.promote_bytes(0, ClockTicks::now());
    Ok(more_work)
}

fn promote_one(
    alloc: &Allocator,
    ses: &mut AllocatorSession<'_>,
    difficulty: &CacheDifficulty<'_>,
    cfg: &crate::RuntimeConfig,
    ages: PinnedAges,
    address: PtrAddress,
    stats: &mut PromoteStats,
) -> crate::Result<()> {
    let Some(cb) = alloc.control_blocks().control_block(address) else {
        return Ok(());
    };
    let word = cb.load();
    // (The address may name something else by now: a custom control block's
    // marker is the very bit taken off below, and is not ours to take.)
    if word.is_custom() || word.ref_count() == 0 {
        return Ok(());
    }
    if !cb.try_end_pending_cache() {
        return Ok(()); // freed and given out again, or the sweep was here first
    }
    let loc = word.loc();
    if !alloc.is_read_only_loc(loc) {
        return Ok(());
    }
    let offset = loc.absolute_address();
    let Ok(obj) = alloc.object_at(address, offset) else {
        return Ok(());
    };
    let size = obj.size() as u32;
    let source_segment = loc.segment();
    let source_was_pinned =
        alloc.meta_flags(source_segment).load(Relaxed) & state::segment_meta::PINNED != 0;
    let ppm = if source_was_pinned {
        ages.demote_pressure_ppm(alloc.segment_vage(source_segment))
    } else {
        0
    };
    let now = ClockTicks::now();
    if source_was_pinned && !accept_hot_refresh(ses.cache_random() ^ address.0 as u64, ppm) {
        // hot already, in a segment that is not about to be unpinned: its
        // bytes count toward the budget and are not written again
        difficulty.skipped_young_hot(size as u64, ppm, now);
        return Ok(());
    }
    let header = obj.header();
    // a promoted object is as young as now
    let vage = crate::allocator::now_msec();
    let Some((dst_offset, compact_size)) =
        crate::compactor::copy_out(alloc, ses, alloc.ops(), cfg, obj, &header, vage)?
    else {
        return Ok(());
    };
    let destination = crate::location::Location::from_absolute_address(dst_offset as u64);
    if cb.cas_move(loc, destination) {
        let destination_is_pinned = alloc.meta_flags(destination.segment()).load(Relaxed)
            & state::segment_meta::PINNED
            != 0;
        difficulty.promoted(
            size as u64,
            Promotion {
                source_was_pinned,
                destination_is_pinned,
                demote_pressure_ppm: ppm,
            },
            now,
        );
        ses.record_freed_space(offset as usize, size);
        alloc.add_compactor_bytes_copied(compact_size as u64);
        stats.moved += 1;
        stats.bytes_moved += compact_size as u64;
    } else if !ses.unalloc(dst_offset, compact_size) {
        // released, or moved by its owner, meanwhile: the copy is dead space
        ses.record_freed_space(dst_offset, compact_size);
    }
    Ok(())
}

/// `allocator::clear_read_bits_loop`: the sweep. Every ten milliseconds it
/// clears the two bits of the control blocks that correspond to the time gone
/// by, so that every control block is visited once per window; a control
/// block whose bits are clear is not written to
/// ([`crate::ControlBlock::clear_pending_cache`]).
///
/// The window is read each pass (it can be changed while the store is open)
/// and is taken as one second at least: nothing here divides by a window the
/// mapped configuration may hold as zero.
pub(crate) fn decay_loop(alloc: &Allocator, thread: &ThreadControl) {
    let position = alloc
        .header_region_ref()
        .atomic_u32(state::OFFSET_NEXT_CLEAR_READ_BIT_POSITION);
    let started = std::time::Instant::now();
    let mut last_index = position.load(Relaxed) as u64;
    loop {
        // (off: it waits, and looks again a few times a second)
        let on = alloc.read_cache_on();
        if !thread.yield_for(Duration::from_millis(if on { 10 } else { 250 })) {
            break;
        }
        if !on {
            continue;
        }
        let max = alloc.control_blocks().allocated_address_count();
        if max == 0 {
            continue;
        }
        let window = alloc.read_cache_window_sec().max(1) as f64;
        let elapsed = started.elapsed().as_secs_f64();
        let fraction = (elapsed % window) / window;
        let index = ((fraction * max as f64) as u64).min(max);
        if last_index > max {
            last_index = 0;
        }
        let clear = |from: u64, to: u64| {
            for i in from..to {
                if let Some(cb) = alloc.control_blocks().control_block(PtrAddress(i as u32)) {
                    cb.clear_pending_cache();
                }
            }
        };
        if index < last_index {
            // wrapped: the rest of the space, then from its start
            clear(last_index, max);
            last_index = 0;
        }
        clear(last_index, index);
        last_index = index;
        position.store(last_index as u32, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    //! `libraries/sal/test/read_cache_tests.cpp`, the tests on a store, and
    //! what it does not have: an object that is moved, the sweep, and a
    //! disabled cache that does nothing at all.
    use super::*;
    use crate::allocator::{DestroyContext, Object, ObjectTypeOps, OpenMode, RecoveryContext};
    use crate::config::{RuntimeConfig, SyncType};
    use crate::mapped_memory::allocator_state::cache_difficulty::INITIAL_DIFFICULTY;
    use crate::{AllocHeader, CacheTotals, HeaderType, Result};
    use std::sync::Arc;

    struct Plain;
    impl ObjectTypeOps for Plain {
        fn destroy(&self, _: Object<'_>, _: &mut DestroyContext<'_>) -> Result<()> {
            Ok(())
        }
        fn registered_types(&self) -> u128 {
            1 << 5
        }
        fn compact_to(&self, obj: Object<'_>, dst: &mut [u8]) -> bool {
            dst[AllocHeader::SIZE..].copy_from_slice(&obj.bytes()[AllocHeader::SIZE..]);
            true
        }
        fn recovery_walk(&self, _: Object<'_>, _: &mut RecoveryContext<'_>) -> Result<()> {
            Ok(())
        }
    }

    struct Store {
        dir: std::path::PathBuf,
        alloc: Option<Arc<Allocator>>,
    }
    impl Store {
        fn new(name: &str, enabled: bool, window_sec: u64) -> Store {
            Store::with_budget(
                name,
                enabled,
                window_sec,
                RuntimeConfig::default().max_pinned_cache_size_mb,
            )
        }
        /// A store whose pinned cache is `pinned_mb` (32 per segment).
        fn with_budget(name: &str, enabled: bool, window_sec: u64, pinned_mb: u64) -> Store {
            let dir =
                std::env::temp_dir().join(format!("sal-read-cache-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let cfg = RuntimeConfig {
                enable_read_cache: enabled as u8,
                read_cache_window_sec: window_sec,
                max_pinned_cache_size_mb: pinned_mb,
                ..RuntimeConfig::default()
            };
            let alloc = Allocator::open_read_write(&dir, cfg, OpenMode::CreateNew, Box::new(Plain))
                .unwrap();
            Store {
                dir,
                alloc: Some(Arc::new(alloc)),
            }
        }
        fn alloc(&self) -> &Arc<Allocator> {
            self.alloc.as_ref().unwrap()
        }
        /// `n` objects of 128 bytes each filled with their number, synced:
        /// below their segment's modify boundary.
        fn objects(&self, n: u32) -> Vec<PtrAddress> {
            let mut ses = AllocatorSession::new(self.alloc()).unwrap();
            let addresses = (0..n)
                .map(|i| {
                    ses.alloc(HeaderType(5), 128, &[], |bytes, _| {
                        bytes[AllocHeader::SIZE..].fill(i as u8)
                    })
                    .unwrap()
                })
                .collect();
            ses.sync(SyncType::None, &[]).unwrap();
            ses.finish().unwrap();
            addresses
        }
        fn word(&self, address: PtrAddress) -> ControlBlockData {
            self.alloc()
                .control_blocks()
                .control_block(address)
                .unwrap()
                .load()
        }
    }
    impl Drop for Store {
        fn drop(&mut self) {
            if let Some(alloc) = self.alloc.take() {
                if let Ok(alloc) = Arc::try_unwrap(alloc) {
                    let _ = alloc.close();
                }
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn the_second_read_of_an_object_queues_it() {
        let store = Store::new("second-read", true, 18_000);
        let alloc = store.alloc();
        alloc.set_read_cache_difficulty(0); // every draw wins
        let addresses = store.objects(3);
        let ses = AllocatorSession::new(alloc).unwrap();
        ses.resolve(addresses[1]).unwrap();
        assert_eq!(alloc.read_cache_backlog(), 0, "the first read only marks");
        assert!(store.word(addresses[1]).active() && !store.word(addresses[1]).pending_cache());
        ses.resolve(addresses[1]).unwrap();
        assert_eq!(alloc.read_cache_backlog(), 1, "the second queues");
        assert!(store.word(addresses[1]).pending_cache());
        for _ in 0..5 {
            ses.resolve(addresses[1]).unwrap();
        }
        assert_eq!(alloc.read_cache_backlog(), 1, "and it is queued once");
        // an object nobody read has no bit
        assert!(!store.word(addresses[0]).active());
    }

    #[test]
    fn a_draw_that_loses_touches_nothing() {
        let store = Store::new("loses", true, 18_000);
        let alloc = store.alloc();
        alloc.set_read_cache_difficulty(u64::MAX); // no draw wins (but one in 2^64)
        let addresses = store.objects(2);
        let ses = AllocatorSession::new(alloc).unwrap();
        for _ in 0..1000 {
            ses.resolve(addresses[0]).unwrap();
        }
        assert!(!store.word(addresses[0]).active());
        assert_eq!(alloc.read_cache_backlog(), 0);
    }

    #[test]
    fn an_object_a_writer_may_still_change_is_not_a_candidate() {
        let store = Store::new("unsynced", true, 18_000);
        let alloc = store.alloc();
        alloc.set_read_cache_difficulty(0);
        let mut ses = AllocatorSession::new(alloc).unwrap();
        // not synced: above the modify boundary
        let address = ses
            .alloc(HeaderType(5), 128, &[], |bytes, _| {
                bytes[AllocHeader::SIZE..].fill(7)
            })
            .unwrap();
        for _ in 0..4 {
            ses.resolve(address).unwrap();
        }
        assert!(!store.word(address).active());
        assert_eq!(alloc.read_cache_backlog(), 0);
        ses.finish().unwrap();
    }

    #[test]
    fn a_queued_object_is_moved_and_counted() {
        // room for one pinned segment: the segment the objects were written
        // to stops being pinned when the next one is handed out
        let store = Store::with_budget("moved", true, 18_000, 32);
        let alloc = store.alloc();
        alloc.set_read_cache_difficulty(0);
        let addresses = store.objects(10);
        let hot = addresses[4];
        let before = store.word(hot).loc();
        let source = before.segment();
        assert_eq!(
            alloc.pinned_segments(),
            vec![source],
            "what a writer is given is pinned"
        );
        store.objects(1);
        let pinned = alloc.pinned_segments();
        assert_eq!(pinned.len(), 1, "the budget is one segment");
        assert_ne!(pinned, vec![source], "the older one gave way");
        let freed_before = alloc.segment_freed_space(source);
        let copied_before = alloc.compactor_bytes_copied();
        {
            let ses = AllocatorSession::new(alloc).unwrap();
            ses.resolve(hot).unwrap();
            ses.resolve(hot).unwrap();
        }
        assert_eq!(alloc.read_cache_backlog(), 1);
        let stats = alloc.promote_read_cache_now().unwrap();
        assert_eq!(
            stats,
            PromoteStats {
                taken: 1,
                moved: 1,
                bytes_moved: 128,
                deferrals: 0
            }
        );
        assert_eq!(alloc.read_cache_backlog(), 0);
        // it is somewhere else, whole, and the bytes it left are freed space
        let after = store.word(hot);
        assert_ne!(after.loc(), before, "the control block points at the copy");
        assert!(
            after.active() && !after.pending_cache(),
            "pending is taken off, active stays"
        );
        assert_eq!(alloc.segment_freed_space(source), freed_before + 128);
        assert_eq!(alloc.compactor_bytes_copied(), copied_before + 128);
        {
            let ses = AllocatorSession::new(alloc).unwrap();
            let obj = ses.resolve(hot).unwrap();
            assert!(obj.bytes()[AllocHeader::SIZE..].iter().all(|b| *b == 4));
            // (That read made it pending again: `active` stays set through a
            // promotion, so one more sampled read queues it. It is taken off
            // the queue here so that the last assertion sees an empty one;
            // what becomes of such an object is the next test.)
            assert_eq!(alloc.read_cache_backlog(), 1);
            let mut drop = [PtrAddress(0); 4];
            assert_eq!(alloc.rcache_queue(ses.session_num()).pop(&mut drop), 1);
            alloc
                .control_blocks()
                .control_block(hot)
                .unwrap()
                .clear_pending_cache();
            // the others are where they were (one read each: marked, not queued)
            for (i, address) in addresses.iter().enumerate().filter(|(_, a)| **a != hot) {
                assert!(ses.resolve(*address).unwrap().bytes()[AllocHeader::SIZE..]
                    .iter()
                    .all(|b| *b == i as u8));
            }
        }
        // counted: from a segment that is not pinned into one that is
        let destination = after.loc().segment();
        assert!(alloc.pinned_segments().contains(&destination));
        let totals = alloc.read_cache_totals();
        assert_eq!(
            totals,
            CacheTotals {
                policy_satisfied_bytes: 128,
                promoted_bytes: 128,
                cold_to_hot_promotions: 1,
                cold_to_hot_promoted_bytes: 128,
                ..CacheTotals::default()
            }
        );
        // a pass with nothing queued moves nothing
        assert_eq!(
            alloc.promote_read_cache_now().unwrap(),
            PromoteStats::default()
        );
    }

    #[test]
    fn a_hot_object_in_a_young_pinned_segment_is_counted_and_not_moved() {
        // (the C++ test "compactor skips young hot objects")
        let store = Store::new("young-hot", true, 18_000);
        let alloc = store.alloc();
        alloc.set_read_cache_difficulty(0);
        let addresses = store.objects(4);
        let hot = addresses[1];
        let before = store.word(hot).loc();
        assert!(alloc.pinned_segments().contains(&before.segment()));
        {
            let ses = AllocatorSession::new(alloc).unwrap();
            ses.resolve(hot).unwrap();
            ses.resolve(hot).unwrap();
        }
        assert_eq!(alloc.read_cache_backlog(), 1);
        let copied_before = alloc.compactor_bytes_copied();
        let stats = alloc.promote_read_cache_now().unwrap();
        assert_eq!((stats.taken, stats.moved), (1, 0));
        assert_eq!(alloc.read_cache_backlog(), 0);
        assert_eq!(store.word(hot).loc(), before, "it stays where it is");
        assert_eq!(
            alloc.compactor_bytes_copied(),
            copied_before,
            "nothing was written for it"
        );
        let totals = alloc.read_cache_totals();
        assert_eq!(
            (totals.young_hot_skips, totals.young_hot_skipped_bytes),
            (1, 128)
        );
        assert_eq!(totals.promoted_bytes, 0);
    }

    #[test]
    fn an_object_freed_after_it_was_queued_is_left_alone() {
        let store = Store::new("freed", true, 18_000);
        let alloc = store.alloc();
        alloc.set_read_cache_difficulty(0);
        let addresses = store.objects(4);
        let mut ses = AllocatorSession::new(alloc).unwrap();
        ses.resolve(addresses[2]).unwrap();
        ses.resolve(addresses[2]).unwrap();
        assert_eq!(alloc.read_cache_backlog(), 1);
        ses.release(addresses[2]).unwrap();
        ses.finish().unwrap();
        let stats = alloc.promote_read_cache_now().unwrap();
        assert_eq!((stats.taken, stats.moved), (1, 0));
        assert_eq!(alloc.read_cache_totals(), CacheTotals::default());
    }

    #[test]
    fn the_settings_change_while_the_store_is_open() {
        use crate::allocator::ReadCacheSettings;
        let store = Store::with_budget("settings", false, 18_000, 0);
        let alloc = store.alloc();
        let was = alloc.read_cache_settings();
        assert_eq!(
            was,
            ReadCacheSettings {
                enabled: false,
                window_sec: 18_000,
                pinned_cache_mb: 0
            }
        );
        // a window of 0 is refused and nothing changes
        assert!(alloc
            .set_read_cache_settings(ReadCacheSettings {
                window_sec: 0,
                ..was
            })
            .is_err());
        assert_eq!(alloc.read_cache_settings(), was);

        let addresses = store.objects(4);
        assert_eq!(alloc.pinned_segments(), Vec::<u32>::new());
        alloc.set_read_cache_difficulty(0);
        {
            let ses = AllocatorSession::new(alloc).unwrap();
            ses.resolve(addresses[0]).unwrap();
            ses.resolve(addresses[0]).unwrap();
        }
        assert_eq!(alloc.read_cache_backlog(), 0, "off: no read is sampled");

        // on, with room for two pinned segments and a window of ten minutes
        let new = ReadCacheSettings {
            enabled: true,
            window_sec: 600,
            pinned_cache_mb: 64,
        };
        alloc.set_read_cache_settings(new).unwrap();
        assert_eq!(alloc.read_cache_settings(), new);
        assert_eq!(alloc.cache_difficulty().settings(), (64 << 20, 600_000));
        {
            let ses = AllocatorSession::new(alloc).unwrap();
            ses.resolve(addresses[0]).unwrap();
            ses.resolve(addresses[0]).unwrap();
        }
        assert_eq!(alloc.read_cache_backlog(), 1, "sampled at once");
        // the compactor's next pass starts the controller again (the
        // difficulty this test had set to 0 is the initial one), and what it
        // moves goes to a segment that is pinned now
        let stats = alloc.promote_read_cache_now().unwrap();
        assert_eq!((stats.taken, stats.moved), (1, 1));
        assert_eq!(
            alloc.read_cache_difficulty(),
            state::cache_difficulty::INITIAL_DIFFICULTY
        );
        assert_eq!(alloc.read_cache_totals().cold_to_hot_promotions, 1);
        assert_eq!(alloc.pinned_segments().len(), 1);

        // a smaller budget: pinned segments over it give way at the next pass
        store.objects(1);
        store.objects(1);
        assert_eq!(alloc.pinned_segments().len(), 2);
        alloc
            .set_read_cache_settings(ReadCacheSettings {
                pinned_cache_mb: 0,
                ..new
            })
            .unwrap();
        alloc.recycle_segments().unwrap();
        assert_eq!(alloc.pinned_segments(), Vec::<u32>::new());
        // the same settings again change nothing (no restart is asked for)
        alloc.promote_read_cache_now().unwrap();
        alloc.set_read_cache_difficulty(7);
        alloc
            .set_read_cache_settings(alloc.read_cache_settings())
            .unwrap();
        alloc.promote_read_cache_now().unwrap();
        assert_eq!(alloc.read_cache_difficulty(), 7);
    }

    #[test]
    fn a_hot_set_scattered_over_segments_ends_up_together_and_is_then_left_alone() {
        use std::collections::BTreeSet;
        // one pinned segment's budget; four segments of 4 KiB objects
        let store = Store::with_budget("skew", true, 18_000, 32);
        let alloc = store.alloc();
        alloc.set_read_cache_difficulty(0);
        const SIZE: u32 = 4000; // (with its header: within what the cache takes, 4096)
        const COUNT: u32 = 4 * 8192;
        let addresses: Vec<PtrAddress> = {
            let mut ses = AllocatorSession::new(alloc).unwrap();
            let all = (0..COUNT)
                .map(|i| {
                    ses.alloc(HeaderType(5), SIZE as usize, &[], |bytes, _| {
                        bytes[AllocHeader::SIZE..].fill(i as u8)
                    })
                    .unwrap()
                })
                .collect();
            ses.sync(SyncType::None, &[]).unwrap();
            ses.finish().unwrap();
            all
        };
        // every 163rd object is hot: about 200 of them, in every segment
        let hot: Vec<PtrAddress> = addresses.iter().copied().step_by(163).collect();
        let segments_of = |set: &[PtrAddress]| -> BTreeSet<u32> {
            set.iter().map(|a| store.word(*a).loc().segment()).collect()
        };
        let before = segments_of(&hot);
        assert!(before.len() >= 4, "scattered: {before:?}");
        let cold_before: Vec<_> = addresses.iter().map(|a| store.word(*a).loc()).collect();

        // (An object of 32 cache lines wins one draw in 32 at difficulty 0:
        // the larger the object, the more reads it takes. Read until each
        // has won twice.)
        let read_until_all_are_queued = || {
            // (the controller answers a burst of promotions over this small
            // budget by raising the difficulty: set back, so that the test
            // is about where objects go, not how often they are chosen)
            alloc.set_read_cache_difficulty(0);
            let ses = AllocatorSession::new(alloc).unwrap();
            for _ in 0..5000 {
                for a in &hot {
                    ses.resolve(*a).unwrap();
                }
                if hot.iter().all(|a| store.word(*a).pending_cache()) {
                    return;
                }
            }
            panic!("not every hot object was queued");
        };
        read_until_all_are_queued();
        assert_eq!(alloc.read_cache_backlog(), hot.len() as u64);
        let stats = alloc.promote_read_cache_now().unwrap();
        assert_eq!(stats.taken, hot.len() as u64);
        // Together: what was moved lies in one segment, a pinned one. (What
        // was already in the newest pinned segment when the pass began may
        // have stayed there: one more segment at most.)
        let after = segments_of(&hot);
        assert!(after.len() <= 2, "together: {after:?}");
        let moved: Vec<PtrAddress> = hot
            .iter()
            .copied()
            .filter(|a| !before.contains(&store.word(*a).loc().segment()))
            .collect();
        assert!(
            moved.len() as u64 >= hot.len() as u64 * 3 / 4,
            "{} of {}",
            moved.len(),
            hot.len()
        );
        assert_eq!(moved.len() as u64, stats.moved);
        let destination = segments_of(&moved);
        assert_eq!(destination.len(), 1);
        assert!(alloc
            .pinned_segments()
            .contains(destination.iter().next().unwrap()));
        // nothing else moved
        let hot_set: BTreeSet<u32> = hot.iter().map(|a| a.0).collect();
        for (a, was) in addresses.iter().zip(&cold_before) {
            if !hot_set.contains(&a.0) {
                assert_eq!(store.word(*a).loc(), *was);
            }
        }
        // every object still reads as what was written
        {
            let ses = AllocatorSession::new(alloc).unwrap();
            for (i, a) in addresses.iter().enumerate().step_by(163) {
                assert!(ses.resolve(*a).unwrap().bytes()[AllocHeader::SIZE..]
                    .iter()
                    .all(|b| *b == i as u8));
            }
        }
        // Read again and again: what is in the young pinned segment is
        // counted and left where it is. Nothing more is written for it.
        let copied = alloc.compactor_bytes_copied();
        for _ in 0..3 {
            read_until_all_are_queued();
            alloc.promote_read_cache_now().unwrap();
        }
        let again: Vec<_> = moved
            .iter()
            .map(|a| store.word(*a).loc().segment())
            .collect();
        assert!(again.iter().all(|s| destination.contains(s)));
        let rewritten = alloc.compactor_bytes_copied() - copied;
        // (only the few that had stayed in the writer's last segment, once
        // that segment stopped being pinned, may still be moved)
        assert!(
            rewritten <= (hot.len() - moved.len()) as u64 * SIZE as u64,
            "{rewritten} bytes written again"
        );
        assert!(alloc.read_cache_totals().young_hot_skips >= moved.len() as u64);
    }

    #[test]
    fn disabled_is_off() {
        let store = Store::new("disabled", false, 18_000);
        let alloc = store.alloc();
        alloc.set_read_cache_difficulty(0);
        let addresses = store.objects(4);
        let mut threads = Allocator::start_background_threads(alloc).unwrap();
        {
            let ses = AllocatorSession::new(alloc).unwrap();
            for _ in 0..4 {
                ses.resolve(addresses[0]).unwrap();
            }
        }
        assert!(!store.word(addresses[0]).active(), "no read marks anything");
        assert_eq!(alloc.read_cache_backlog(), 0);
        assert_eq!(
            alloc.promote_read_cache_now().unwrap(),
            PromoteStats::default()
        );
        // the compactor runs for a while: nothing of the cache moves, and the
        // controller does not tick (the difficulty stays what it was set to)
        std::thread::sleep(Duration::from_millis(300));
        assert!(threads.stop());
        assert_eq!(alloc.read_cache_totals(), CacheTotals::default());
        assert_eq!(alloc.read_cache_difficulty(), 0);
        assert_eq!(alloc.compactor_bytes_copied(), 0);
    }

    #[test]
    fn the_sweep_clears_a_mark_within_a_window() {
        let store = Store::new("sweep", true, 1); // a window of one second
        let alloc = store.alloc();
        alloc.set_read_cache_difficulty(0);
        let addresses = store.objects(4);
        {
            let ses = AllocatorSession::new(alloc).unwrap();
            ses.resolve(addresses[3]).unwrap();
        }
        assert!(store.word(addresses[3]).active());
        let mut threads = Allocator::start_background_threads(alloc).unwrap();
        let cleared = (0..300).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            !store.word(addresses[3]).active()
        });
        assert!(threads.stop());
        assert!(cleared, "the mark was cleared within three windows");
        // one read after the sweep is a first read again
        {
            let ses = AllocatorSession::new(alloc).unwrap();
            ses.resolve(addresses[3]).unwrap();
        }
        assert_eq!(alloc.read_cache_backlog(), 0);
    }

    #[test]
    fn a_new_stores_difficulty_is_the_constructors() {
        let store = Store::new("new", true, 18_000);
        assert_eq!(store.alloc().read_cache_difficulty(), INITIAL_DIFFICULTY);
    }

    #[test]
    fn an_object_about_to_lose_its_place_is_refreshed_more_often() {
        let ages = PinnedAges {
            oldest: 1_000,
            newest: 2_000,
        };
        assert_eq!(ages.demote_pressure_ppm(1_000), 1_000_000);
        assert_eq!(ages.demote_pressure_ppm(500), 1_000_000);
        assert_eq!(ages.demote_pressure_ppm(2_000), 0);
        assert_eq!(ages.demote_pressure_ppm(1_750), 250_000);
        let none = PinnedAges {
            oldest: u64::MAX,
            newest: 0,
        };
        assert_eq!(none.demote_pressure_ppm(5), 0);
        assert!(accept_hot_refresh(0, 1_000_000));
        assert!(!accept_hot_refresh(u64::MAX, 0));
        // a quarter of the draws at 250,000 parts per million
        assert!(accept_hot_refresh(u64::MAX / 8, 250_000));
        assert!(!accept_hot_refresh(u64::MAX / 2, 250_000));
    }
}
