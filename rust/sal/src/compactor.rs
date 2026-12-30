//! `src/allocator.cpp`, the compactor: `compactor_loop`,
//! `compact_pinned_segment` / `compact_unpinned_segment`,
//! `compact_deadest_segments` and `compact_segment`.
//!
//! A segment that is wholly read-only (its session finalized and synced it) is
//! the compactor's to take. Its dead space is counted as objects die or move
//! (`segment_meta::_freed_space`). When enough segments hold enough of it, the
//! compactor copies what is still live out of them into its own session's
//! segment and hands the emptied segments back for reuse.
//!
//! # The move protocol
//!
//! For each object header found in the segment:
//!
//! 1. *Is it the live copy?* The control block of the address the header carries
//!    must have a reference count above zero and point at this very location.
//!    Otherwise the object was freed, or moved, or the address now names
//!    something else: skipped.
//! 2. *Copy.* Room is taken in the compactor's active segment (a header with the
//!    same address and sequence), the engine writes the content
//!    ([`crate::ObjectTypeOps::compact_to`]), the checksum is written when the
//!    configuration asks. Nothing points at the copy yet.
//! 3. *Publish.* [`crate::ControlBlock::cas_move`]: the control block is pointed
//!    at the copy if it still points at the source and is still referenced. If
//!    not (the object was released, or its one owner moved it, meanwhile), the
//!    copy is given back.
//! 4. The source's bytes are counted as freed. **They stay where they are**: a
//!    session that loaded the control block before step 3 is still reading them.
//!
//! When the whole segment has been walked, the compactor syncs what it wrote and
//! pushes the segment onto the read-lock queue. It is reused only when every
//! session that held its read lock at that moment has given it back
//! ([`crate::mapped_memory`]'s read-lock queue, and
//! `Allocator::provider_process_recycled_segments`).
//!
//! # What is different from the C++
//!
//! * A pinned segment is one the provider marked when it handed it out (see
//!   `Allocator::pin_for_use_locked`); it is locked into memory only when
//!   `Allocator::set_mlock_pinned` says so, where the C++ always locks. The two
//!   thresholds apply by the flag, as in the C++.
//! * A compaction gives up no references (the C++ `pending_release_list` is for
//!   typed values, whose hooks this port does not have).

use crate::alloc_header::{self, AllocHeader, HeaderType};
use crate::allocator::Allocator;
use crate::allocator_session::{AllocatorSession, FRESH_ALLOCATION_CAPACITY};
use crate::config::{SyncType, CACHELINE_SIZE, MAX_COMPACT_THRESHOLD_MB, MB, SEGMENT_SIZE};
use crate::error::{Error, Result};
use crate::location::Location;
use crate::mapped_memory::allocator_state as state;
use crate::mapped_memory::segment::{Segment, SEGMENT_END_POS, SEGMENT_FOOTER_SIZE};
use crate::mapping::MemRegion;
use crate::segment_thread::{SegmentThread, ThreadControl};
use core::sync::atomic::Ordering::{Acquire, Relaxed};
use std::sync::Arc;
use std::time::Duration;

/// The background threads of an allocator (`start_background_threads`): the
/// compactor. Stopped and joined by [`BackgroundThreads::stop`] and by `Drop`.
///
/// The thread holds the allocator alive (an `Arc`); the owner stops the threads
/// before it closes the allocator, which needs it exclusively.
pub struct BackgroundThreads {
    compactor: SegmentThread,
    /// The read cache's sweep (it waits while the read cache is off).
    decay: SegmentThread,
    /// The release thread ([`crate::release`]).
    release: SegmentThread,
}
impl BackgroundThreads {
    /// `stop_background_threads()`: returns when the threads have ended. False
    /// when one of them had panicked. The compactor finishes the segment it
    /// is copying first, and the sync that ends it: the stop waits that long.
    pub fn stop(&mut self) -> bool {
        let decay = self.decay.stop();
        // the release thread before the compactor, as in C++ (it finishes the
        // pass it is in; what stays queued is applied by the close)
        let release = self.release.stop();
        self.compactor.stop() && decay && release
    }
    /// Whether the compactor thread has ended (it ends when stopped, once a
    /// flush of the store has failed, or by a panic).
    pub fn compactor_finished(&self) -> bool {
        self.compactor.finished()
    }
}

/// What [`Allocator::force_defrag`] did.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefragStats {
    /// Segments in the file before defragmentation.
    pub segments_before: u64,
    /// Segments in the file after packing and truncating the free tail.
    pub segments_after: u64,
    /// Segments moved into compacted destinations.
    pub segments_moved: u64,
    /// Objects copied out and redirected.
    pub objects_moved: u64,
    /// Bytes of those objects' copies.
    pub bytes_moved: u64,
    /// Bytes of live objects after defragmentation (allocated bytes less freed).
    pub bytes_live: u64,
    /// `segments_after * SEGMENT_SIZE - bytes_live`: segment-rounded slack.
    pub padding_bytes: u64,
}

/// What a compaction did, for tests and tools.
#[derive(Clone, Copy, Debug, Default)]
pub struct CompactStats {
    /// Segments walked to their end and queued for reuse.
    pub segments: u64,
    /// Objects copied out and redirected.
    pub objects_moved: u64,
    /// Bytes of those objects' copies.
    pub bytes_moved: u64,
    /// Segments that kept an object that could not be moved (it failed its
    /// checksum, or its header is damaged): not recycled.
    pub left_behind: u64,
}

impl Allocator {
    /// `start_background_threads()`: starts the compactor thread. The allocator
    /// must be open for writing.
    pub fn start_background_threads(this: &Arc<Allocator>) -> Result<BackgroundThreads> {
        if this.read_only() {
            return Err(Error::InvalidArgument(
                "a read-only store has no background threads".into(),
            ));
        }
        let alloc = Arc::clone(this);
        let compactor = SegmentThread::start(
            "compactor",
            this.header_region(),
            state::OFFSET_COMPACT_THREAD_STATE,
            move |thread| compactor_loop(&alloc, thread),
        )
        .map_err(|e| Error::io(this.dir(), e))?;
        this.mark_compactor_started();
        // The read cache's sweep: started whether or not the cache is on (it
        // can be turned on while the store is open); off, it only waits.
        let alloc = Arc::clone(this);
        let decay = SegmentThread::start(
            "read_bit_decay",
            this.header_region(),
            state::OFFSET_READ_BIT_DECAY_THREAD_STATE,
            move |thread| crate::read_cache::decay_loop(&alloc, thread),
        )
        .map_err(|e| Error::io(this.dir(), e))?;
        let alloc = Arc::clone(this);
        let release = SegmentThread::start(
            "release",
            this.header_region(),
            state::OFFSET_RELEASE_THREAD_STATE,
            move |thread| crate::release::release_loop(&alloc, thread),
        )
        .map_err(|e| Error::io(this.dir(), e))?;
        Ok(BackgroundThreads {
            compactor,
            decay,
            release,
        })
    }

    /// Runs one promotion pass of the read cache on the calling thread
    /// ([`crate::read_cache`]): for tools and tests; the compactor thread does
    /// it in its loop. Nothing is done when the read cache is off.
    pub fn promote_read_cache_now(&self) -> Result<crate::read_cache::PromoteStats> {
        let mut stats = crate::read_cache::PromoteStats::default();
        if !self.read_cache_on() {
            return Ok(stats);
        }
        let _one = self.compaction_lock();
        // as the compactor's loop does between passes: emptied segments come
        // back, and pinned segments over the budget stop being pinned
        self.recycle_segments()?;
        let mut ses = AllocatorSession::new_of_kind(self, crate::SessionKind::Background)?;
        let result = crate::read_cache::promote_rcache_data(self, &mut ses, &mut stats);
        let finished = ses.finish();
        self.recycle_segments()?;
        result.and(finished).map(|()| stats)
    }

    /// Compacts, on the calling thread, every segment that is the compactor's to
    /// take and holds at least `min_freed` bytes of dead space (0: every
    /// read-only segment), and takes back what no reader holds. For tools and
    /// tests; the compactor thread chooses by the configured thresholds.
    pub fn compact_now(&self, min_freed: u32) -> Result<CompactStats> {
        let mut ses = AllocatorSession::new_of_kind(self, crate::SessionKind::Background)?;
        let mut stats = CompactStats::default();
        // the segments there are now: not the ones this pass fills
        // (`qualifies` decides, with the caller's threshold for both kinds)
        // (and no wait since sealing: the caller's threshold alone)
        let thresholds = CompactThresholds {
            unpinned_bytes: min_freed as u64,
            pinned_bytes: min_freed as u64,
            cannot_grow_bytes: 0,
            min_sealed_ms: 0,
        };
        let now_ms = crate::allocator::now_msec();
        let candidates: Vec<u32> = (0..self.segment_count() as u32)
            .filter(|&seg| {
                let flags = self
                    .meta_flags(seg)
                    .load(core::sync::atomic::Ordering::Acquire);
                qualifies(
                    seg,
                    self.segment_freed_space(seg),
                    flags,
                    SEALED_NOT_KNOWN,
                    now_ms,
                    &thresholds,
                )
            })
            .collect();
        let mut result = Ok(());
        for seg in candidates {
            if let Err(e) = compact_segment(self, &mut ses, seg, None, &mut stats) {
                result = Err(e);
                break;
            }
        }
        let finished = ses.finish();
        self.recycle_segments()?;
        result.and(finished).map(|()| stats)
    }

    /// Force defragmentation: move every live object into packed segments at
    /// the lowest segment numbers, then cut the contiguous free tail from the
    /// file. The final occupied segments are contiguous at the head; the file
    /// size is rounded up to whole 32 MiB segments, so at most one segment of
    /// padding remains (`padding_bytes` in [`DefragStats`]).
    ///
    /// Requires a quiescent store: no open read or write sessions, no active
    /// writer segment, and no pending compactor work. Background sessions
    /// (including `psitri::big`'s auxiliary session) are allowed; if the
    /// background compactor thread is running, it is asked to park, releases
    /// its working segment, and stays parked until the defrag is done. The
    /// caller must also ensure no other thread uses a handle to the store
    /// concurrently.
    ///
    /// Only what is not already packed is copied: a contiguous prefix of clean
    /// segments (no dead objects) that leaves room for the rest is left where
    /// it is, so a second call on a packed store moves nothing. Unlike the
    /// threshold compactor this ignores thresholds, deferral and the
    /// whole-segment gate; when no free segment exists a temporary segment is
    /// used and released before returning.
    pub fn force_defrag(&self) -> Result<DefragStats> {
        if self.read_only() {
            return Err(Error::InvalidArgument(
                "the store is open read-only: it has no allocator to defragment".into(),
            ));
        }
        let _serial = self.defrag_serial();
        let _paused = self.pause_compactor_for_defrag()?;
        let _one = self.compaction_lock();
        self.check_flushes()?;
        let kinds = self.session_kinds();
        if kinds[0] != 0 || kinds[1] != 0 {
            return Err(Error::InvalidArgument(
                "force_defrag requires no open read or write sessions".into(),
            ));
        }
        recycle_segments_wait(self)?;
        let before = self.segment_count();
        let state_mask = !state::segment_meta::PINNED;
        for seg in 0..before as u32 {
            let flags = self.meta_flags(seg).load(Acquire);
            let st = flags & state_mask;
            if st != state::segment_meta::READ_ONLY && st != state::segment_meta::FREE {
                return Err(Error::InvalidArgument(format!(
                    "force_defrag requires a quiescent store: segment {seg} is not sealed \
                     (state {st:#x})"
                )));
            }
        }
        let mut stats = DefragStats {
            segments_before: before,
            ..DefragStats::default()
        };
        // What is live in each segment, and whether it holds any dead object
        // (a hole that has to be rewritten even if the segment is already low).
        let mut seg_live = vec![0u64; before as usize];
        let mut seg_dirty = vec![false; before as usize];
        let mut total_live = 0u64;
        for seg in 0..before as u32 {
            if self.meta_flags(seg).load(Acquire) & state_mask != state::segment_meta::READ_ONLY {
                continue;
            }
            let (live, dirty) = scan_defrag_segment(self, seg);
            seg_live[seg as usize] = live;
            seg_dirty[seg as usize] = dirty;
            total_live = total_live.saturating_add(live);
        }
        // A store whose live segments are already clean and contiguous from
        // segment 0 is packed, however much unused room its segments have: no
        // segment has to be rewritten (a second call on a packed store is a
        // no-op, also with large objects that leave much room unused).
        let mut clean_contiguous = true;
        let mut expected_live_segment = 0u32;
        for seg in 0..before as u32 {
            if self.meta_flags(seg).load(Acquire) & state_mask != state::segment_meta::READ_ONLY {
                continue;
            }
            if seg_live[seg as usize] == 0
                || seg_dirty[seg as usize]
                || seg != expected_live_segment
            {
                clean_contiguous = false;
                break;
            }
            expected_live_segment += 1;
        }
        // Which clean segments to leave in place. A clean segment below the
        // target segment count is kept if its unused room fits in the total
        // slack (so the other live objects still fit into fresh segments).
        // Prefer the fullest clean segments: each kept segment saves copying
        // its live bytes, and keeping it does not depend on where it sits.
        let mut seg_kept = vec![false; before as usize];
        if clean_contiguous {
            for seg in 0..before as u32 {
                if seg_live[seg as usize] > 0 {
                    seg_kept[seg as usize] = true;
                }
            }
        } else {
            let capacity = FRESH_ALLOCATION_CAPACITY as u64;
            let target_segments = if total_live == 0 {
                0
            } else {
                total_live.div_ceil(capacity)
            };
            let slack = target_segments
                .saturating_mul(capacity)
                .saturating_sub(total_live);
            let mut candidates: Vec<u32> = (0..before as u32)
                .filter(|&seg| {
                    (seg as u64) < target_segments
                        && seg_live[seg as usize] > 0
                        && !seg_dirty[seg as usize]
                        && self.meta_flags(seg).load(Acquire) & state_mask
                            == state::segment_meta::READ_ONLY
                })
                .collect();
            candidates.sort_by_key(|&seg| std::cmp::Reverse(seg_live[seg as usize]));
            let mut kept_waste = 0u64;
            for seg in candidates {
                let waste = capacity.saturating_sub(seg_live[seg as usize]);
                if kept_waste.saturating_add(waste) <= slack {
                    kept_waste += waste;
                    seg_kept[seg as usize] = true;
                }
            }
        }
        let sources: Vec<u32> = (0..before as u32)
            .filter(|&seg| {
                !seg_kept[seg as usize]
                    && self.meta_flags(seg).load(Acquire) & state_mask
                        == state::segment_meta::READ_ONLY
            })
            .collect();
        let source_has_live = sources.iter().any(|&seg| seg_live[seg as usize] > 0);
        if source_has_live {
            let (free, room) = self.segments_free_and_room();
            if free == 0 && room == 0 {
                return Err(Error::InvalidArgument(
                    "force_defrag needs one free segment or room to grow".into(),
                ));
            }
        }
        let mut cs = CompactStats::default();
        if !sources.is_empty() {
            let mut queue = sources;
            let mut next = 0usize;
            let mut ses: Option<AllocatorSession<'_>> = None;
            while next < queue.len() {
                let seg = queue[next];
                next += 1;
                let flags = self.meta_flags(seg).load(Acquire);
                if flags & state_mask != state::segment_meta::READ_ONLY {
                    continue;
                }
                if ses.is_none() {
                    ses = Some(AllocatorSession::new_of_kind(
                        self,
                        crate::SessionKind::Background,
                    )?);
                }
                self.defrag_clear_free_pins();
                compact_segment_locked(self, ses.as_mut().unwrap(), seg, None, &mut cs)?;
                recycle_segments_wait(self)?;
                // If a free segment below the destination is available now,
                // seal the destination and continue into the lower segment:
                // the sealed destination is queued as a source so its objects
                // move down once, instead of all sources being copied into a
                // segment that is later moved as a whole. Only the first
                // temporary batch needs the extra copy.
                let dest = ses.as_ref().and_then(|s| s.active_segment());
                if let Some(dest) = dest {
                    if let Some(low) = self.lowest_free_segment()? {
                        if low < dest {
                            ses.take().unwrap().finish()?;
                            recycle_segments_wait(self)?;
                            if self.meta_flags(dest).load(Acquire) & state_mask
                                == state::segment_meta::READ_ONLY
                            {
                                queue.push(dest);
                            }
                        }
                    }
                }
            }
            if let Some(ses) = ses.take() {
                ses.finish()?;
                recycle_segments_wait(self)?;
            }
        }
        // If the initial destination was a grown segment at the end (or a
        // pinned free segment above a lower hole), move the highest movable
        // live segments down into the lowest free segments until every live
        // segment sits contiguously at the head. Kept clean segments are not
        // moved unless a hole below them cannot be filled otherwise.
        loop {
            recycle_segments_wait(self)?;
            let total = self.segment_count() as u32;
            let mut lowest_free: Option<u32> = None;
            let mut highest_movable: Option<u32> = None;
            let mut highest_any: Option<u32> = None;
            let mut live_bytes: u64 = 0;
            for seg in 0..total {
                let flags = self.meta_flags(seg).load(Acquire);
                let st = flags & state_mask;
                if st == state::segment_meta::FREE {
                    if lowest_free.is_none() {
                        lowest_free = Some(seg);
                    }
                } else if st == state::segment_meta::READ_ONLY {
                    let freed = self.segment_freed_space(seg);
                    let live = SEGMENT_SIZE.saturating_sub(freed as u64);
                    if live > SEGMENT_FOOTER_SIZE {
                        highest_any = Some(seg);
                        live_bytes += live;
                        let kept = seg_kept.get(seg as usize).copied().unwrap_or(false);
                        if !kept {
                            highest_movable = Some(seg);
                        }
                    }
                } else {
                    return Err(Error::InvalidArgument(format!(
                        "force_defrag found segment {seg} in unexpected state {st:#x}"
                    )));
                }
            }
            let Some(low) = lowest_free else {
                stats.bytes_live = live_bytes;
                break;
            };
            let high = if let Some(high) = highest_movable.filter(|&high| low < high) {
                high
            } else if let Some(high) = highest_any.filter(|&high| low < high) {
                // Only a kept segment sits above the hole: move it.
                if let Some(slot) = seg_kept.get_mut(high as usize) {
                    *slot = false;
                }
                high
            } else {
                stats.bytes_live = live_bytes;
                break;
            };
            self.defrag_clear_free_pins();
            let mut move_stats = CompactStats::default();
            let mut ses = AllocatorSession::new_of_kind(self, crate::SessionKind::Background)?;
            compact_segment_locked(self, &mut ses, high, None, &mut move_stats)?;
            ses.finish()?;
            recycle_segments_wait(self)?;
            cs.segments += move_stats.segments;
            cs.objects_moved += move_stats.objects_moved;
            cs.bytes_moved += move_stats.bytes_moved;
            cs.left_behind += move_stats.left_behind;
        }
        self.truncate_free_tail()?;
        stats.segments_moved = cs.segments;
        stats.objects_moved = cs.objects_moved;
        stats.bytes_moved = cs.bytes_moved;
        stats.segments_after = self.segment_count();
        stats.padding_bytes = stats
            .segments_after
            .saturating_mul(SEGMENT_SIZE)
            .saturating_sub(stats.bytes_live);
        Ok(stats)
    }
}

/// Live object bytes in segment `seg` and whether it holds any dead object (a
/// header whose control block no longer points at it). Read-only: used by
/// `force_defrag` to decide what is already packed.
fn scan_defrag_segment(alloc: &Allocator, seg: u32) -> (u64, bool) {
    let s = alloc.segment(seg);
    let base = s.base();
    let end = (s.alloc_pos_acquire() as u64).min(SEGMENT_END_POS) as usize;
    let segs = alloc.segs_region();
    let mut pos = 0usize;
    let mut live = 0u64;
    let mut dead = false;
    while pos + AllocHeader::SIZE <= end {
        let header = segs.read::<AllocHeader>(base + pos);
        let size = header.size() as usize;
        if size < AllocHeader::SIZE || pos + size > SEGMENT_END_POS as usize {
            dead = true;
            break;
        }
        if header.header_type() == HeaderType::SYNC_HEAD {
            pos += size;
            continue;
        }
        let address = header.address();
        let is_live = alloc
            .control_blocks()
            .control_block(address)
            .is_some_and(|cb| {
                let word = cb.load();
                !word.is_custom()
                    && word.ref_count() != 0
                    && word.loc().absolute_address() == (base + pos) as u64
            });
        if is_live {
            live += size as u64;
        } else {
            dead = true;
        }
        pos += size;
    }
    (live, dead)
}

/// Takes back emptied segments, waiting a little while a background reader
/// (the release thread, between two entries) still holds an older read lock.
fn recycle_segments_wait(alloc: &Allocator) -> Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        alloc.recycle_segments()?;
        if !alloc.read_lock_queue().has_queued_segments() {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(Error::InvalidArgument(
                "force_defrag: segments emptied by the compactor are still held by a session"
                    .into(),
            ));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// `compactor_loop`.
fn compactor_loop(alloc: &Allocator, thread: &ThreadControl) {
    let Ok(mut ses) = AllocatorSession::new_of_kind(alloc, crate::SessionKind::Background) else {
        return; // all 64 session numbers are taken: nothing to compact with
    };
    let mut stats = CompactStats::default();
    let mut promoted = crate::read_cache::PromoteStats::default();
    let mut hybrid = HybridPolicy::new(alloc.hybrid_compaction_config());
    loop {
        // A flush of the store has failed: nothing more of it is flushed, so
        // nothing this thread moved could be given back. It stops; the owner
        // ends the process ([`crate::Error::FlushFailed`]).
        if alloc.flush_failure().is_some() || !thread.yield_for(Duration::ZERO) {
            break;
        }
        // `force_defrag` asked the compactor to park: release the destination
        // segment (so every live segment is sealed) and wait until the defrag
        // is done. Normally the destination stays active across idle waits and
        // busy passes, as in the C++ loop.
        if alloc.compactor_pause_requested() {
            let parked = {
                let _one = alloc.compaction_lock();
                let _ = ses.release_working_segment();
                let _ = alloc.recycle_segments();
                alloc.compactor_mark_paused()
            };
            if parked && !alloc.compactor_wait_while_paused(|| !thread.stopping()) {
                break;
            }
            continue;
        }
        let mut worked = false;
        let mut parked = false;
        // Hold the compaction lock for the whole run of busy passes: the
        // destination segment stays active and is filled across them, and no
        // other compaction can interleave with it. The active segment is kept
        // between busy passes and idle waits (as in the C++ loop); only a
        // pause request or a stop seals it.
        {
            let _one = alloc.compaction_lock();
            loop {
                // The read cache, when it is on: what the sessions queued is
                // moved before and after a compaction, as in the C++ loop. Off:
                // nothing of it is done.
                // (an error: no room to copy into, or the file could not be
                // extended: the compactor waits, it does not stop)
                let cache = alloc.read_cache_on();
                let mut pass_worked = false;
                let mut promote = |ses: &mut AllocatorSession<'_>| {
                    cache
                        && crate::read_cache::promote_rcache_data(alloc, ses, &mut promoted)
                            .unwrap_or(false)
                };
                pass_worked |= promote(&mut ses);
                pass_worked |=
                    compact_threshold_pass(alloc, &mut ses, thread, &mut stats, &mut hybrid, true)
                        .unwrap_or(false);
                pass_worked |= promote(&mut ses);
                pass_worked |=
                    compact_threshold_pass(alloc, &mut ses, thread, &mut stats, &mut hybrid, false)
                        .unwrap_or(false);
                let before = stats.segments;
                let _ = compact_deadest_segments(alloc, &mut ses, thread, &mut stats);
                pass_worked |= stats.segments != before;
                let _ = alloc.recycle_segments();
                if !pass_worked {
                    break;
                }
                worked = true;
                if alloc.flush_failure().is_some()
                    || alloc.compactor_pause_requested()
                    || !thread.yield_for(Duration::ZERO)
                {
                    break;
                }
            }
            if alloc.compactor_pause_requested()
                || thread.stopping()
                || alloc.flush_failure().is_some()
            {
                let _ = ses.release_working_segment();
                let _ = alloc.recycle_segments();
                if alloc.compactor_pause_requested() {
                    parked = alloc.compactor_mark_paused();
                }
            }
        }
        if parked {
            if !alloc.compactor_wait_while_paused(|| !thread.stopping()) {
                break;
            }
            continue;
        }
        if !worked && !thread.yield_for(Duration::from_millis(1)) {
            break;
        }
    }
    let _ = ses.finish();
}

/// C++ `sal::compact_thresholds`: the freed space from which a segment is worth
/// compacting, in bytes, by kind.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct CompactThresholds {
    pub unpinned_bytes: u64,
    pub pinned_bytes: u64,
    /// Not 0 while the store cannot grow: space is then what is short, not
    /// write volume, and a segment qualifies from this much freed space on,
    /// whatever its kind ([`DEADEST_MIN_FREED_BYTES`];
    /// `compact_deadest_segments` takes the deadest of them). 0: the store can
    /// grow, the thresholds above decide alone.
    pub cannot_grow_bytes: u64,
    /// The least time, milliseconds, a segment has been sealed (its writer has
    /// finished it: the close time in its footer) before the threshold of its
    /// kind takes it ([`Allocator::set_compact_min_sealed_ms`];
    /// gofractally/psitri#63). A segment that has just been sealed is still
    /// losing what was short-lived in it: moved now, bytes are copied that are
    /// dead a moment later. 0, the default: no wait. The clause of a store that
    /// cannot grow does not wait: there space is what is short.
    pub min_sealed_ms: u64,
}
impl CompactThresholds {
    /// What the threshold pass goes by: the thresholds of the two kinds alone.
    pub const fn for_threshold_pass(&self) -> CompactThresholds {
        CompactThresholds {
            unpinned_bytes: self.unpinned_bytes,
            pinned_bytes: self.pinned_bytes,
            cannot_grow_bytes: 0,
            min_sealed_ms: self.min_sealed_ms,
        }
    }
    /// What the pass of a store that cannot grow goes by: the cannot-grow
    /// clause alone.
    pub const fn for_deadest_pass() -> CompactThresholds {
        CompactThresholds {
            unpinned_bytes: u64::MAX,
            pinned_bytes: u64::MAX,
            cannot_grow_bytes: DEADEST_MIN_FREED_BYTES,
            min_sealed_ms: 0,
        }
    }
}
/// Configuration of the Rust-only hybrid compaction policy. It lives in
/// process memory (not in the store's files).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HybridCompactionConfig {
    /// Run the hybrid policy in the background compactor's threshold passes.
    /// Off by default until a recorded measurement shows its benefit and cost;
    /// enable it explicitly with `set_hybrid_compaction_config`.
    pub enabled: bool,
    /// Defer a segment over its threshold while the observed free rate says it
    /// will reach the target residual live size within this many milliseconds.
    pub defer_horizon_ms: u64,
    /// How long a segment may go without any newly freed bytes before its
    /// threshold starts decaying toward the floor.
    pub decay_start_ms: u64,
    /// Half-life of the remaining distance from the current threshold to the
    /// floor once decay has started.
    pub decay_half_life_ms: u64,
    /// Free rate below which natural progress is too slow to defer compaction.
    pub min_free_rate_bytes_per_sec: u64,
    /// Floor of the decayed threshold as parts per million of a wholly-freed
    /// segment (`WHOLLY_FREED_BYTES`).
    pub floor_fraction_ppm: u64,
    /// Extra threshold (parts per million) applied to a cold segment when the
    /// residency proxy says none of it is in the OS page cache.
    pub cold_boost_ppm: u64,
    /// Effective OS page-cache budget used by the age/churn residency proxy.
    /// 0 disables the residency adjustment (p is taken as 1).
    pub cache_bytes: u64,
    /// Minimum time between per-segment free-rate samples.
    pub sample_interval_ms: u64,
    /// Longest continuous deferral before the segment is compacted anyway.
    /// 0 means no cap.
    pub max_defer_ms: u64,
    /// Minimum observation time before a rate estimate can defer compaction.
    pub min_observation_ms: u64,
}
impl Default for HybridCompactionConfig {
    fn default() -> Self {
        HybridCompactionConfig {
            // Off until a recorded measurement shows what the rule wins and what
            // it costs in disk writes. It can be enabled at run time.
            enabled: false,
            defer_horizon_ms: 30_000,
            decay_start_ms: 120_000,
            decay_half_life_ms: 120_000,
            min_free_rate_bytes_per_sec: 4 * 1024,
            floor_fraction_ppm: 125_000, // 1/8 of a segment (4 MiB)
            cold_boost_ppm: 250_000,     // up to +25% for a cold segment
            cache_bytes: 8 * 1024 * 1024 * 1024,
            sample_interval_ms: 100,
            max_defer_ms: 60_000,
            min_observation_ms: 1_000,
        }
    }
}

/// C++ `sal::deadest_min_freed_bytes`: the least freed space from which a
/// segment of a store that cannot grow is worth moving (64 KiB).
pub const DEADEST_MIN_FREED_BYTES: u64 = 64 * 1024;

/// Per-segment state of the hybrid policy. Owned by the compactor thread; no
/// atomics or mapped layout.
#[derive(Clone, Copy, Debug, Default)]
struct SegmentPolicyState {
    initialized: bool,
    last_freed: u32,
    last_sample_ms: u64,
    first_seen_ms: u64,
    /// Last time `freed` increased (or the first observation).
    last_change_ms: u64,
    rate_bytes_per_sec: f64,
    /// Estimated age of the segment since its writes, milliseconds.
    age_ms: u64,
    /// When continuous deferral began, or 0.
    defer_since_ms: u64,
}

/// Rust-only hybrid compaction policy. It derives its inputs from passive
/// stats the compactor already reads (freed bytes, segment metadata, virtual
/// age) and from the session I/O allocation counter; it stores only process
/// memory and never changes the on-disk format.
pub(crate) struct HybridPolicy {
    cfg: HybridCompactionConfig,
    segments: Vec<SegmentPolicyState>,
    last_io_bytes: u64,
    last_io_ms: u64,
    churn_bytes_per_sec: f64,
    io_initialized: bool,
}

impl HybridPolicy {
    pub(crate) fn new(cfg: HybridCompactionConfig) -> HybridPolicy {
        HybridPolicy {
            cfg,
            segments: Vec::new(),
            last_io_bytes: 0,
            last_io_ms: 0,
            churn_bytes_per_sec: 0.0,
            io_initialized: false,
        }
    }

    pub(crate) fn set_config(&mut self, cfg: HybridCompactionConfig) {
        self.cfg = cfg;
        if !cfg.enabled {
            self.segments.clear();
        }
    }

    fn segment_mut(&mut self, seg: u32) -> &mut SegmentPolicyState {
        let idx = seg as usize;
        if idx >= self.segments.len() {
            self.segments.resize(idx + 1, SegmentPolicyState::default());
        }
        &mut self.segments[idx]
    }

    pub(crate) fn forget(&mut self, seg: u32) {
        if let Some(s) = self.segments.get_mut(seg as usize) {
            if s.initialized || s.defer_since_ms != 0 {
                *s = SegmentPolicyState::default();
            }
        }
    }

    /// Updates the global churn estimate from the passive session allocation
    /// counter. Called at most once per `sample_interval_ms` and only by the
    /// compactor thread.
    pub(crate) fn sample_global(&mut self, alloc: &Allocator, now_ms: u64) {
        if !self.cfg.enabled {
            return;
        }
        if now_ms < self.last_io_ms {
            self.io_initialized = false;
        }
        if !self.io_initialized {
            self.last_io_bytes = alloc.allocated_bytes_total();
            self.last_io_ms = now_ms;
            self.io_initialized = true;
            return;
        }
        let dt = now_ms.saturating_sub(self.last_io_ms);
        if dt < self.cfg.sample_interval_ms.max(1) {
            return;
        }
        let now_bytes = alloc.allocated_bytes_total();
        let delta = now_bytes.saturating_sub(self.last_io_bytes);
        let inst = delta as f64 * 1000.0 / dt as f64;
        let alpha = (dt as f64 / 1000.0).min(1.0);
        self.churn_bytes_per_sec += alpha * (inst - self.churn_bytes_per_sec);
        self.last_io_bytes = now_bytes;
        self.last_io_ms = now_ms;
    }

    fn residency_probability(&self, age_ms: u64) -> f64 {
        if self.cfg.cache_bytes == 0 || self.churn_bytes_per_sec <= 1.0 || age_ms == 0 {
            return 1.0;
        }
        let t_cache_ms = self.cfg.cache_bytes as f64 * 1000.0 / self.churn_bytes_per_sec;
        if t_cache_ms <= 0.0 {
            return 0.0;
        }
        (-(age_ms as f64) / t_cache_ms).exp().clamp(0.0, 1.0)
    }

    fn effective_threshold(
        &self,
        base: u64,
        state: &SegmentPolicyState,
        now_ms: u64,
        cannot_grow: bool,
    ) -> u64 {
        if !self.cfg.enabled || cannot_grow || base == 0 || base >= WHOLLY_FREED_BYTES {
            return base;
        }
        let floor =
            ((WHOLLY_FREED_BYTES as u128 * self.cfg.floor_fraction_ppm as u128) / 1_000_000) as u64;
        let floor = floor.min(base);
        let p = self.residency_probability(state.age_ms);
        let cold_boost = 1.0 + (1.0 - p) * (self.cfg.cold_boost_ppm as f64 / 1_000_000.0);
        let boosted = (base as f64 * cold_boost).min(WHOLLY_FREED_BYTES as f64);
        let idle = now_ms.saturating_sub(state.last_change_ms);
        let decayed = if idle > self.cfg.decay_start_ms && self.cfg.decay_half_life_ms > 0 {
            let d = (idle - self.cfg.decay_start_ms) as f64;
            let factor =
                (-(d / self.cfg.decay_half_life_ms as f64) * core::f64::consts::LN_2).exp();
            floor as f64 + (boosted - floor as f64) * factor
        } else if idle > self.cfg.decay_start_ms {
            floor as f64
        } else {
            boosted
        };
        decayed.clamp(floor as f64, boosted).round() as u64
    }

    /// Whether natural progress justifies deferring compaction of a qualifying
    /// segment. Updates the segment's deferral clock.
    fn should_defer(&mut self, seg: u32, freed: u32, now_ms: u64, cannot_grow: bool) -> bool {
        if !self.cfg.enabled || cannot_grow {
            return false;
        }
        let cfg = self.cfg;
        let Some(state) = self.segments.get_mut(seg as usize) else {
            return false;
        };
        if !state.initialized {
            return false;
        }
        let rate = state.rate_bytes_per_sec;
        let observed = now_ms.saturating_sub(state.first_seen_ms);
        if rate < cfg.min_free_rate_bytes_per_sec as f64 || observed < cfg.min_observation_ms {
            state.defer_since_ms = 0;
            return false;
        }
        let live = SEGMENT_SIZE.saturating_sub(freed as u64);
        let target_live = SEGMENT_SIZE / 8;
        if live <= target_live {
            state.defer_since_ms = 0;
            return false;
        }
        let remaining = live - target_live;
        let eta_ms = (remaining as f64 * 1000.0 / rate).ceil() as u64;
        if eta_ms <= cfg.defer_horizon_ms {
            if state.defer_since_ms == 0 {
                state.defer_since_ms = now_ms.max(1);
            }
            return cfg.max_defer_ms == 0
                || now_ms.saturating_sub(state.defer_since_ms) < cfg.max_defer_ms;
        }
        state.defer_since_ms = 0;
        false
    }

    fn observe(&mut self, seg: u32, freed: u32, flags: u32, age_ms: u64, now_ms: u64) {
        use state::segment_meta as m;
        if (flags & !m::PINNED) != m::READ_ONLY {
            self.forget(seg);
            return;
        }
        let cfg = self.cfg;
        let state = self.segment_mut(seg);
        if !state.initialized || freed < state.last_freed || now_ms < state.last_sample_ms {
            *state = SegmentPolicyState {
                initialized: true,
                last_freed: freed,
                last_sample_ms: now_ms,
                first_seen_ms: now_ms,
                last_change_ms: now_ms,
                rate_bytes_per_sec: 0.0,
                age_ms,
                defer_since_ms: 0,
            };
            return;
        }
        let dt = now_ms.saturating_sub(state.last_sample_ms);
        if dt >= cfg.sample_interval_ms.max(1) {
            let delta = freed.saturating_sub(state.last_freed);
            let inst = delta as f64 * 1000.0 / dt as f64;
            let alpha = (dt as f64 / 1000.0).min(1.0);
            state.rate_bytes_per_sec += alpha * (inst - state.rate_bytes_per_sec);
            if delta > 0 {
                state.last_change_ms = now_ms;
            }
            state.last_freed = freed;
            state.last_sample_ms = now_ms;
        }
        state.age_ms = age_ms;
    }

    /// Hybrid version of [`qualifies`] + deferral, used by the background
    /// threshold passes. Calls `forget` for segments that left `read_only`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn qualifies_segment(
        &mut self,
        alloc: &Allocator,
        seg: u32,
        freed: u32,
        flags: u32,
        age_ms: u64,
        now_ms: u64,
        thresholds: &CompactThresholds,
        cannot_grow: bool,
    ) -> bool {
        use state::segment_meta as m;
        if !self.cfg.enabled {
            let sealed_ms =
                sealed_ms_for(alloc.segs_region(), seg, freed, flags, now_ms, thresholds);
            return qualifies(seg, freed, flags, sealed_ms, now_ms, thresholds);
        }
        if (flags & !m::PINNED) != m::READ_ONLY {
            self.forget(seg);
            return false;
        }
        self.observe(seg, freed, flags, age_ms, now_ms);
        let base = if flags & m::PINNED != 0 {
            thresholds.pinned_bytes
        } else {
            thresholds.unpinned_bytes
        };
        let state = self.segments[seg as usize];
        let effective = self.effective_threshold(base, &state, now_ms, cannot_grow);
        let eff_thresholds = CompactThresholds {
            unpinned_bytes: effective,
            pinned_bytes: effective,
            cannot_grow_bytes: thresholds.cannot_grow_bytes,
            min_sealed_ms: thresholds.min_sealed_ms,
        };
        let sealed_ms = sealed_ms_for(
            alloc.segs_region(),
            seg,
            freed,
            flags,
            now_ms,
            &eff_thresholds,
        );
        if !qualifies(seg, freed, flags, sealed_ms, now_ms, &eff_thresholds) {
            if let Some(s) = self.segments.get_mut(seg as usize) {
                s.defer_since_ms = 0;
            }
            return false;
        }
        !self.should_defer(seg, freed, now_ms, cannot_grow)
    }
}

/// C++ `sal::wholly_freed_bytes`: the freed-space count of a segment in which
/// nothing is live: everything but its footer. (The count never reaches
/// `SEGMENT_SIZE`: the footer is never freed.)
pub const WHOLLY_FREED_BYTES: u64 = SEGMENT_SIZE - SEGMENT_FOOTER_SIZE;

/// C++ `sal::compact_threshold_bytes`: a configured threshold (MiB,
/// 0..=[`MAX_COMPACT_THRESHOLD_MB`]) in bytes of freed space. The largest value
/// means "only a segment that is wholly freed": it is the freed count of such
/// a segment, not the segment size, which no count reaches. (A value above the
/// range, which only a configuration given at open can hold, stays what it
/// always was: more than any segment frees, so nothing qualifies.)
pub const fn compact_threshold_bytes(mb: u32) -> u64 {
    if mb == MAX_COMPACT_THRESHOLD_MB {
        WHOLLY_FREED_BYTES
    } else {
        mb as u64 * MB
    }
}

/// C++ `sal::qualifies`: does segment `seg` qualify for compaction now?
/// (gofractally/psitri#52)
///
/// THE one decision: the compactor's pass (`compact_threshold_pass`) and the health
/// figures' count of compactable segments (`HealthShared::sample`) both call
/// it, so the two cannot disagree, and a change of policy is a change of this
/// function's body. The C++ has the same function with the same cases, but
/// for the wait since sealing, which is this port's so far.
///
/// * `seg`: the segment (not looked at today: for a policy that keeps state
///   per segment)
/// * `freed`: its freed-space count, bytes
/// * `flags`: its state word (`segment_meta::segment_flags`)
/// * `sealed_ms`: when its writer finished it, on the store's clock,
///   milliseconds: the close time in its footer
///   ([`Allocator::segment_sealed_ms`]), or [`SEALED_NOT_KNOWN`]. Looked at
///   only where `thresholds.min_sealed_ms` is not 0 ([`sealed_ms_for`] reads
///   the footer only then)
/// * `now_ms`: the store's clock, milliseconds
/// * `thresholds`: the thresholds in force
///   ([`Allocator::compact_thresholds_now`])
///
/// Today: the state word gives the segment to the compactor (read-only and in
/// no other state; `pinned` is beside the state), its freed space is at or
/// over the threshold of its kind and it has been sealed for
/// `thresholds.min_sealed_ms` at least; or, while the store cannot grow, its
/// freed space is at or over `thresholds.cannot_grow_bytes`, whenever it was
/// sealed.
///
/// "Sealed for at least": `now_ms - sealed_ms >= min_sealed_ms`, both in
/// whole milliseconds (a segment can be taken up to 1 ms early). A sealing
/// time that is not known, or that lies after `now_ms`, is taken for long
/// ago: such a segment qualifies now.
///
/// The clock counts from the machine's start, so a segment sealed before the
/// last restart can carry any time. One after now qualifies until the clock
/// reaches it and, if it has not been moved by then, does not for the
/// `min_sealed_ms` that follow; one before now by less than the wait does
/// not until the clock has passed it by `min_sealed_ms`. Either way such a
/// segment is held back once, for `min_sealed_ms` at most. A segment sealed
/// AFTER the caller read `now_ms` is not such a segment and must wait:
/// [`sealed_ms_for`] holds a time after `now_ms` against the clock as it
/// is by then. (A time from before the restart that falls between the two
/// readings is taken for one of these, in that one evaluation.)
#[inline]
pub const fn qualifies(
    seg: u32,
    freed: u32,
    flags: u32,
    sealed_ms: u64,
    now_ms: u64,
    thresholds: &CompactThresholds,
) -> bool {
    use state::segment_meta as m;
    let _ = seg;
    let sealed_long_enough = thresholds.min_sealed_ms == 0
        || sealed_ms == SEALED_NOT_KNOWN
        || sealed_ms > now_ms
        || now_ms - sealed_ms >= thresholds.min_sealed_ms;
    flags & !m::PINNED == m::READ_ONLY
        && ((sealed_long_enough
            && freed as u64
                >= if flags & m::PINNED != 0 {
                    thresholds.pinned_bytes
                } else {
                    thresholds.unpinned_bytes
                })
            || (thresholds.cannot_grow_bytes != 0 && freed as u64 >= thresholds.cannot_grow_bytes))
}

/// A sealing time for [`qualifies`] that says nothing: the segment is taken
/// for sealed long ago.
pub const SEALED_NOT_KNOWN: u64 = 0;

/// What a caller that read the clock at `now_ms` gives [`qualifies`] for a
/// close time `close_ms` it read from a footer after that. A pass reads the
/// clock once and then scans; a segment that is sealed during the scan
/// carries a time after `now_ms`, and [`qualifies`] takes a time after now
/// for one from before the machine's last start: long ago. So a time after
/// `now_ms` is held against the clock as it is at this moment (`clock`):
/// not after that either, the segment was sealed since the caller read its
/// clock, and it is given `now_ms`: sealed this moment, it waits.
#[inline]
pub(crate) fn sealed_as_of(close_ms: u64, now_ms: u64, clock: impl FnOnce() -> u64) -> u64 {
    if close_ms > now_ms && close_ms <= clock() {
        now_ms
    } else {
        close_ms
    }
}

/// The sealing time [`qualifies`] is to be given, with `now_ms`, for segment
/// `seg` of the segment file `segs`: the close time in the segment's footer
/// ([`sealed_as_of`] `now_ms`), read only where the answer can depend on it
/// (a wait is set, and the segment is the compactor's to take and over the
/// threshold of its kind); [`SEALED_NOT_KNOWN`] otherwise. So with no wait
/// set, which is the default, no pass and no health sample reads a segment,
/// as before; with one, one word in the last page of each segment that is
/// read-only and over its threshold is read at each pass and each sample:
/// while the segment waits, and after its wait for as long as the pass does
/// not move it (an idle compactor makes a pass about every millisecond).
///
/// The caller has loaded `flags` with acquire if it acts on the answer (the
/// footer's close time is stored before the state word hands the segment
/// over), read `now_ms` from the store's clock, and `seg` lies in the file.
#[inline]
pub(crate) fn sealed_ms_for(
    segs: MemRegion,
    seg: u32,
    freed: u32,
    flags: u32,
    now_ms: u64,
    thresholds: &CompactThresholds,
) -> u64 {
    // (the clause of a store that cannot grow never asks for the time)
    if thresholds.min_sealed_ms == 0
        || !qualifies(
            seg,
            freed,
            flags,
            SEALED_NOT_KNOWN,
            0,
            &thresholds.for_threshold_pass(),
        )
    {
        return SEALED_NOT_KNOWN;
    }
    sealed_as_of(
        Segment::new(segs, seg).close_time(),
        now_ms,
        crate::allocator::now_msec,
    )
}

/// One segment in a list of a threshold pass: what the list is ordered by
/// (its virtual age, or its freed space), its number, and its freed space as
/// the scan read it.
#[derive(Clone, Copy)]
struct Listed {
    key: u64,
    seg: u32,
    freed: u64,
}
/// C++ `insert_sorted_pair`: `list` stays the (at most) `n` entries with the
/// largest keys, the largest first; of two with one key, the one given first.
fn keep_largest(list: &mut Vec<Listed>, n: usize, entry: Listed) {
    if list.len() < n || entry.key > list[list.len() - 1].key {
        let at = list.partition_point(|l| l.key >= entry.key);
        list.insert(at, entry);
        list.truncate(n);
    }
}
/// The freed space the segments of a list hold between them: what moving
/// them gives back.
fn held(list: &[Listed]) -> u64 {
    list.iter().map(|l| l.freed).sum()
}
/// The gate of a pass (C++ `gives_a_segment_back`): the freed space the
/// segments it moves must hold between them for the move to give one whole
/// segment back. That is what one segment holds, the segment less its footer,
/// and not the segment size: n segments that hold this much freed space
/// have at most n - 1 segments of live data to be copied, and a segment
/// with nothing live in it holds exactly this much and no more. (Compared
/// with the segment size, one wholly freed segment never passed the gate
/// alone: it waited, 32 MiB of the file, until a second segment of its kind
/// qualified. gofractally/psitri#67)
pub const GIVES_A_SEGMENT_BACK: u64 = WHOLLY_FREED_BYTES;

/// `compact_pinned_segment` (`pinned`, n = 16) or `compact_unpinned_segment`
/// (the others, n = 8): which segments of one kind are compacted in a pass,
/// of those whose dead space is at or over that kind's threshold
/// (gofractally/psitri#66):
///
/// * the n youngest of them, when those n give back at least one whole
///   segment between them (a segment that a younger one pushed out of the
///   list during the scan is not moved, and its freed space does not count);
/// * when they do not, the n deadest of them, if those do. With n or fewer
///   qualifying the two lists are the same segments. With more, the youngest
///   are the ones that have only just crossed the threshold: at a threshold
///   under a segment / n (4 MiB not pinned, 2 MiB pinned) they need not hold a
///   segment between them, and whatever is older would wait behind them,
///   however dead, while the store grows;
/// * none, when no n of them give a segment back.
///
/// True when a segment was compacted.
fn compact_threshold_pass(
    alloc: &Allocator,
    ses: &mut AllocatorSession<'_>,
    thread: &ThreadControl,
    stats: &mut CompactStats,
    hybrid: &mut HybridPolicy,
    pinned: bool,
) -> Result<bool> {
    let n: usize = if pinned { 16 } else { 8 };
    // The thresholds as they are now: loaded from the mapped configuration at
    // each pass, never kept between passes (`Allocator::set_compact_thresholds`).
    let full_thresholds = alloc.compact_thresholds_now();
    let cannot_grow = full_thresholds.cannot_grow_bytes != 0;
    let thresholds = full_thresholds.for_threshold_pass();
    let now_ms = crate::allocator::now_msec();
    hybrid.set_config(alloc.hybrid_compaction_config());
    hybrid.sample_global(alloc, now_ms);
    let total = alloc.segment_count() as u32;
    // of the segments that qualify: the n youngest (by virtual age) and the n
    // deadest (by freed space)
    let mut youngest: Vec<Listed> = Vec::with_capacity(n + 1);
    let mut deadest: Vec<Listed> = Vec::with_capacity(n + 1);
    for seg in 0..total {
        // (acquire: the state word hands the segment over; see `may_compact`)
        let flags = alloc
            .meta_flags(seg)
            .load(core::sync::atomic::Ordering::Acquire);
        if (flags & state::segment_meta::PINNED != 0) != pinned {
            continue;
        }
        let freed = alloc.segment_freed_space(seg);
        let vage = alloc.meta_vage(seg).load(Relaxed);
        let age_ms = if vage != 0 && now_ms >= vage {
            now_ms - vage
        } else {
            0
        };
        if !hybrid.qualifies_segment(
            alloc,
            seg,
            freed,
            flags,
            age_ms,
            now_ms,
            &thresholds,
            cannot_grow,
        ) {
            continue;
        }
        let freed = freed as u64;
        let key = vage;
        keep_largest(&mut youngest, n, Listed { key, seg, freed });
        let key = freed;
        keep_largest(&mut deadest, n, Listed { key, seg, freed });
    }
    // (the deadest n hold at least what the youngest n hold: the gate is shut
    // exactly when no n qualifying segments give a segment back)
    let moved = if held(&youngest) >= GIVES_A_SEGMENT_BACK {
        &youngest
    } else if held(&deadest) >= GIVES_A_SEGMENT_BACK {
        &deadest
    } else {
        return Ok(false);
    };
    let before = stats.segments;
    for listed in moved {
        if thread.stopping() || alloc.compactor_pause_requested() {
            return Ok(stats.segments != before);
        }
        compact_segment_locked(alloc, ses, listed.seg, Some(thread), stats)?;
    }
    Ok(stats.segments != before)
}

/// `compact_deadest_segments`: on a store that cannot grow, space is what is
/// short, not write volume, and the thresholds do not apply. The deadest
/// segments are taken, whatever they are, as long as moving them gives back at
/// least one whole segment: the 64 deadest must hold a segment's worth of dead
/// space between them ([`GIVES_A_SEGMENT_BACK`]: what one segment holds, so
/// one with nothing live in it is enough).
fn compact_deadest_segments(
    alloc: &Allocator,
    ses: &mut AllocatorSession<'_>,
    thread: &ThreadControl,
    stats: &mut CompactStats,
) -> Result<()> {
    const MOST: usize = 64;
    // (`qualifies` decides here too: the clause for a store that cannot grow)
    let thresholds = CompactThresholds::for_deadest_pass();
    let now_ms = crate::allocator::now_msec();
    let mut dead: Vec<(u32, u32)> = (0..alloc.segment_count() as u32)
        .map(|seg| (alloc.segment_freed_space(seg), seg))
        .filter(|&(freed, seg)| {
            let flags = alloc
                .meta_flags(seg)
                .load(core::sync::atomic::Ordering::Acquire);
            // (this clause does not wait since sealing: no footer is read)
            qualifies(seg, freed, flags, SEALED_NOT_KNOWN, now_ms, &thresholds)
        })
        .collect();
    dead.sort_unstable_by_key(|d| core::cmp::Reverse(d.0));
    dead.truncate(MOST);
    if dead.iter().map(|&(freed, _)| freed as u64).sum::<u64>() < GIVES_A_SEGMENT_BACK {
        return Ok(());
    }
    // (asked last: it asks the filesystem how full it is; `_grow_refused` in C++)
    if alloc.segments_free_and_room().1 != 0 {
        return Ok(());
    }
    for (_, seg) in dead {
        if thread.stopping() || alloc.compactor_pause_requested() {
            return Ok(());
        }
        compact_segment_locked(alloc, ses, seg, Some(thread), stats)?;
        // each emptied source comes back before the next destination is needed
        alloc.recycle_segments()?;
    }
    Ok(())
}

/// `compact_segment`: moves what is live in segment `seg` into the session's own
/// segments and queues `seg` for reuse.
///
/// An error (no room for a copy: the store filled after the room was promised)
/// leaves the segment as it is: what was moved is moved, the rest stays, and the
/// segment is compactable in a later pass.
///
/// A stop of `thread` is seen before the first object is copied and not again
/// while the segment is walked: a segment that is begun is walked to its end.
/// (It is seen once more only where the emptied segment waits for room in a
/// full recycle queue.)
pub(crate) fn compact_segment(
    alloc: &Allocator,
    ses: &mut AllocatorSession<'_>,
    seg: u32,
    thread: Option<&ThreadControl>,
    stats: &mut CompactStats,
) -> Result<()> {
    // One compaction at a time in the process: the C++ has one compactor thread,
    // and the read-lock queue one producer. (`compact_now` on another thread is
    // serialized with the compactor thread here; whichever comes second finds
    // the segment no longer compactable.) `force_defrag` and the compactor's
    // loop hold the same lock around a whole run and call
    // `compact_segment_locked` directly.
    let _one = alloc.compaction_lock();
    compact_segment_locked(alloc, ses, seg, thread, stats)
}

/// One segment compaction with `compaction_lock` already held by the caller.
/// The session's read lock is released before returning (also on error), so
/// the segment just queued can be recycled before the next one is begun.
fn compact_segment_locked(
    alloc: &Allocator,
    ses: &mut AllocatorSession<'_>,
    seg: u32,
    thread: Option<&ThreadControl>,
    stats: &mut CompactStats,
) -> Result<()> {
    let r = compact_segment_body(alloc, ses, seg, thread, stats);
    ses.release_read_lock();
    r
}

/// The body of one segment compaction. The caller holds `compaction_lock` and
/// releases the session's read lock after this returns.
fn compact_segment_body(
    alloc: &Allocator,
    ses: &mut AllocatorSession<'_>,
    seg: u32,
    thread: Option<&ThreadControl>,
    stats: &mut CompactStats,
) -> Result<()> {
    let cfg = alloc.config_rw();
    // Only a segment its writer has frozen is walked, and only one the state word
    // gives to the compactor (the acquire load in `may_compact` is what makes the
    // writer's last stores to the segment visible here).
    if (seg as u64) >= alloc.segment_count() || !alloc.may_compact(seg) {
        return Ok(());
    }
    let s = alloc.segment(seg);
    if !s.is_read_only() {
        return Ok(());
    }
    let end = (s.alloc_pos_acquire() as u64).min(SEGMENT_END_POS) as usize;

    // Compaction needs room to make room. A segment with nothing live in it needs
    // none: it must come back even when the store has not one segment to promise.
    let live = SEGMENT_SIZE - (alloc.segment_freed_space(seg) as u64).min(SEGMENT_SIZE);
    let nothing_live = live <= SEGMENT_FOOTER_SIZE;
    if !nothing_live
        && !ses.try_ensure_background_space((live + MB).min(FRESH_ALLOCATION_CAPACITY as u64))?
    {
        std::thread::sleep(Duration::from_millis(1));
        return Ok(());
    }

    let segs = alloc.segs_region();
    let base = s.base();
    let ops = alloc.ops();
    // the read lock: the copies below read objects of this segment, and the
    // session must not be passed by a recycle of anything it reads
    let _ = ses.reader();
    let mut left_behind = false;
    let mut src_vage = s.age_average();
    let mut pos = 0usize;
    // A stop is obeyed before a segment is begun, not inside it. Begun, the
    // segment is walked to its end: the segment this session took for its
    // copies is then paid for by the one that comes back. Left in the middle,
    // the copies made so far held a segment and nothing had come back for it:
    // one free segment fewer for every stop that came just then, until a
    // later pass ran to its end, and on a store with one free segment and no
    // room there was no later pass (gofractally/psitri#69). So a stop waits
    // for what is left of one segment's copy, and for its sync. (Nothing has
    // been taken for this segment here: at most the promise of one, which the
    // end of the session gives back. An error in the middle still leaves the
    // segment partly copied, as it did.)
    if thread.is_some_and(|t| t.stopping()) {
        return Ok(());
    }
    while pos + AllocHeader::SIZE <= end {
        let header = segs.read::<AllocHeader>(base + pos);
        let size = header.size() as usize;
        if size < AllocHeader::SIZE || pos + size > SEGMENT_END_POS as usize {
            // not a chain of objects: nothing behind this point can be found
            left_behind = true;
            break;
        }
        if header.header_type() == HeaderType::SYNC_HEAD {
            if size >= 24 {
                src_vage = segs.read::<u64>(base + pos + 16) / 1000;
            }
        } else if !copy_node(alloc, ses, ops, &cfg, base + pos, &header, src_vage, stats)? {
            left_behind = true;
        }
        pos += size;
    }

    // Sync what was copied, with the sync headers' checksum as
    // `checksum_on_compact` says (independent of `checksum_on_commit`).
    let st = SyncType::from_raw(cfg.sync_mode).unwrap_or(SyncType::None);
    ses.sync_with(st, &[], cfg.checksum_on_compact != 0)?;

    // added_to_read_lock_queue: not chosen again until the provider has reused it
    alloc.meta_enter(
        seg,
        state::segment_meta::READ_ONLY | state::segment_meta::PENDING,
    );
    if left_behind {
        // The state keeps the compactor from choosing the segment again; not
        // queueing it keeps it from being reused. It stays, with the object
        // nothing could move, until a recovery rebuilds the segment states.
        stats.left_behind += 1;
        return Ok(());
    }
    let q = alloc.read_lock_queue();
    while !q.push_recycled_segment(seg) {
        // 1,024 emptied segments wait for readers: take back what can be taken
        alloc.recycle_segments()?;
        // (none comes back once a flush has failed: left pending, as below)
        alloc.check_flushes()?;
        if thread.is_some_and(|t| t.stopping()) {
            // left pending: the next open takes it back (repair, or recovery)
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    stats.segments += 1;
    Ok(())
}

/// Copies `obj` into the session's active segment and publishes the copy
/// with age `vage`: what a compaction and a promotion to the read cache both
/// do before they point the control block at it. `None`: the engine could
/// not copy the object, and nothing was claimed.
pub(crate) fn copy_out(
    alloc: &Allocator,
    ses: &mut AllocatorSession<'_>,
    ops: &dyn crate::ObjectTypeOps,
    cfg: &crate::RuntimeConfig,
    obj: crate::allocator::Object<'_>,
    header: &AllocHeader,
    vage: u64,
) -> Result<Option<(usize, u32)>> {
    let address = header.address();
    let size = obj.size() as u32;
    let mut compact_size = ops.compact_size(obj);
    if compact_size < AllocHeader::SIZE as u32
        || compact_size % CACHELINE_SIZE != 0
        || compact_size > size
    {
        compact_size = size; // (an engine that answers nonsense gets a plain copy)
    }
    // The copy is made behind the destination segment's allocation position
    // and published when it is whole: see `reserve_for_copy` for what a death
    // in between would otherwise leave.
    let dst_offset = ses.reserve_for_copy(compact_size)?;
    {
        // SAFETY: `[dst_offset, dst_offset + compact_size)` is unallocated space
        // of the session's own active segment (see `AllocatorSession::alloc`):
        // no control block points at it and no other thread walks that segment.
        // It does not overlap `obj` (another segment, or bytes below it in a
        // segment that is not read-only, which this one is).
        let dst = unsafe {
            alloc
                .segs_region()
                .slice_mut(dst_offset, compact_size as usize)
        };
        // alloc_header(compact_size, type, {address, sequence}): checksum 0
        let sequence = header.sequence();
        dst[0..2].copy_from_slice(&0u16.to_le_bytes());
        dst[2..6].copy_from_slice(&address.0.to_le_bytes());
        dst[6..10].copy_from_slice(&(sequence as u32).to_le_bytes());
        dst[10..12].copy_from_slice(&((sequence >> 32) as u16).to_le_bytes());
        dst[12..16].copy_from_slice(
            &AllocHeader::pack_size_type(compact_size, header.header_type().0).to_le_bytes(),
        );
        if !ops.compact_to(obj, dst) {
            return Ok(None); // nothing was claimed
        }
        // The copy may be a rebuilt object (a page without its dead bytes): the
        // source's checksum is not the copy's. The compactor writes one when the
        // configuration says so (a writer may leave checksums out for speed),
        // else the copy has none.
        dst[0] = 0;
        dst[1] = 0;
        if cfg.update_checksum_on_compact != 0 {
            let sum = alloc_header::calculate_checksum(dst);
            dst[..2].copy_from_slice(&sum.to_le_bytes());
        }
    }
    ses.publish_reserved(dst_offset, compact_size, vage);
    Ok(Some((dst_offset, compact_size)))
}

/// `try_copy_node`. False when the object is live and could not be moved.
#[allow(clippy::too_many_arguments)]
fn copy_node(
    alloc: &Allocator,
    ses: &mut AllocatorSession<'_>,
    ops: &dyn crate::ObjectTypeOps,
    cfg: &crate::RuntimeConfig,
    offset: usize,
    header: &AllocHeader,
    vage: u64,
    stats: &mut CompactStats,
) -> Result<bool> {
    let address = header.address();
    let Some(cb) = alloc.control_blocks().control_block(address) else {
        return Ok(true); // (bytes that are not an object's header any more)
    };
    let word = cb.load();
    if word.ref_count() == 0 {
        return Ok(true); // freed
    }
    // (A custom control block has a user value where the location is; the C++
    // compares it with the object's location all the same.)
    if word.is_custom() || word.loc().absolute_address() != offset as u64 {
        return Ok(true); // moved, or the address names something else now
    }
    let Ok(obj) = alloc.object_at(address, offset as u64) else {
        return Ok(false);
    };
    if cfg.validate_checksum_on_compact != 0 && !alloc_header::verify_checksum(obj.bytes()) {
        // corruption: halt writes rather than spread it; do not touch the object
        alloc.signal_corruption();
        return Ok(false);
    }
    let size = obj.size() as u32;
    let Some((dst_offset, compact_size)) = copy_out(alloc, ses, ops, cfg, obj, header, vage)?
    else {
        return Ok(false);
    };
    if cb.cas_move(
        word.loc(),
        Location::from_absolute_address(dst_offset as u64),
    ) {
        ses.record_freed_space(offset, size);
        stats.objects_moved += 1;
        stats.bytes_moved += compact_size as u64;
        alloc.add_compactor_bytes_copied(compact_size as u64);
    } else if !ses.unalloc(dst_offset, compact_size) {
        // released, or moved by its owner, meanwhile: the copy is dead space
        ses.record_freed_space(dst_offset, compact_size);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allocator::{DestroyContext, Object, ObjectTypeOps, OpenMode, RecoveryContext};
    use crate::config::RuntimeConfig;
    use core::sync::atomic::AtomicU32;
    use std::path::PathBuf;
    use std::sync::{Mutex, Weak};

    /// A scratch store directory removed when the test ends, also on panic.
    struct TempStore(PathBuf);
    impl TempStore {
        fn new(name: &str) -> TempStore {
            let dir = std::env::temp_dir().join(format!("sal-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            TempStore(dir)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TempStore {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// An object type whose `compact_to` looks at where it is asked to write.
    struct Probe {
        store: Arc<Mutex<Weak<Allocator>>>,
        copies: Arc<AtomicU32>,
    }
    impl ObjectTypeOps for Probe {
        fn destroy(&self, _: Object<'_>, _: &mut DestroyContext<'_>) -> Result<()> {
            Ok(())
        }
        fn registered_types(&self) -> u128 {
            1 << 5
        }
        fn compact_to(&self, obj: Object<'_>, dst: &mut [u8]) -> bool {
            let alloc = self.store.lock().unwrap().upgrade().expect("the store");
            let offset = dst.as_ptr() as usize - alloc.segs_region().ptr() as usize;
            let s = alloc.segment((offset / SEGMENT_SIZE as usize) as u32);
            // The copy is being made behind the allocation position: were the
            // process to die now, no scan of the segment would find a header
            // with this object's address and sequence in front of bytes that
            // are not its content.
            assert!(
                s.base() + s.alloc_pos() as usize <= offset,
                "the copy's bytes are inside the allocated range before the copy is whole"
            );
            // and the header it will be found by is there already
            let ours = AllocHeader::read(dst).expect("a header");
            let theirs = obj.header();
            assert_eq!(ours.address(), theirs.address());
            assert_eq!(ours.sequence(), theirs.sequence());
            assert_eq!(ours.size() as usize, dst.len());
            self.copies.fetch_add(1, Relaxed);
            dst[AllocHeader::SIZE..].copy_from_slice(&obj.bytes()[AllocHeader::SIZE..]);
            true
        }
        fn recovery_walk(&self, _: Object<'_>, _: &mut RecoveryContext<'_>) -> Result<()> {
            Ok(())
        }
    }

    /// gofractally/psitri#63: a pass reads its clock once, then scans. A
    /// segment sealed during the scan carries a time after the pass's clock;
    /// taken as it is, `qualifies` would call it sealed before the machine's
    /// last start, long ago, and the pass would take it without its wait.
    #[test]
    fn a_segment_sealed_after_the_pass_read_its_clock_is_not_one_sealed_long_ago() {
        let wait = CompactThresholds {
            unpinned_bytes: 1,
            pinned_bytes: 1,
            cannot_grow_bytes: 0,
            min_sealed_ms: 30_000,
        };
        let read_only = state::segment_meta::READ_ONLY;
        let now = 1_000_000;
        let never = || -> u64 { panic!("the clock is read only for a time after now") };
        // not after the pass's clock: as it is, the clock is not asked again
        assert_eq!(sealed_as_of(now, now, never), now);
        assert_eq!(sealed_as_of(now - 1, now, never), now - 1);
        assert_eq!(sealed_as_of(SEALED_NOT_KNOWN, now, never), SEALED_NOT_KNOWN);
        // sealed 5 ms after the pass read its clock; the clock is 7 ms on
        // (or exactly there): sealed this moment, it waits
        for clock in [now + 7, now + 5] {
            let sealed = sealed_as_of(now + 5, now, || clock);
            assert_eq!(sealed, now);
            assert!(!qualifies(1, 2, read_only, sealed, now, &wait));
        }
        // (taken as it is it would not wait: what this is for)
        assert!(qualifies(1, 2, read_only, now + 5, now, &wait));
        // after the clock as it is now, too: from before the last start,
        // long ago, it waits for nothing
        let sealed = sealed_as_of(now + 5, now, || now + 4);
        assert_eq!(sealed, now + 5);
        assert!(qualifies(1, 2, read_only, sealed, now, &wait));
        assert_eq!(sealed_as_of(u64::MAX, now, || now + 4), u64::MAX);
    }

    /// The same through [`sealed_ms_for`], which a pass and a health sample
    /// call: the close time in a footer, held against the clock of this
    /// machine. Two segments of zeroes stand for the segment file; the one
    /// asked about is the second (the first carries another time).
    #[test]
    fn the_sealing_time_read_from_a_footer_after_the_callers_clock() {
        const SEG: u32 = 1;
        let mut file = vec![0u64; 2 * SEGMENT_SIZE as usize / 8];
        // SAFETY: the vector outlives the region, and nothing else touches it.
        let segs = unsafe { MemRegion::new(file.as_mut_ptr().cast(), 2 * SEGMENT_SIZE as usize) };
        Segment::new(segs, 0).set_close_time(3);
        let read_only = state::segment_meta::READ_ONLY;
        let wait = CompactThresholds {
            unpinned_bytes: 16 << 20,
            pinned_bytes: 16 << 20,
            cannot_grow_bytes: 0,
            min_sealed_ms: 30_000,
        };
        let over = 16 << 20;
        let clock = crate::allocator::now_msec();
        assert!(clock > 5, "the machine started a moment ago");
        let sealed = |close_ms: u64, freed: u32, flags: u32, now_ms: u64, t: &CompactThresholds| {
            Segment::new(segs, SEG).set_close_time(close_ms);
            sealed_ms_for(segs, SEG, freed, flags, now_ms, t)
        };
        // Sealed now, by a caller whose clock reading is 5 ms old: the time
        // in the footer lies after that reading and not after the clock. It
        // is given the caller's now, and waits.
        let now_ms = clock - 5;
        let at = sealed(clock, over, read_only, now_ms, &wait);
        assert_eq!(at, now_ms);
        assert!(!qualifies(0, over, read_only, at, now_ms, &wait));
        // sealed before the caller's reading: as it is
        assert_eq!(
            sealed(now_ms - 1, over, read_only, now_ms, &wait),
            now_ms - 1
        );
        assert_eq!(sealed(now_ms, over, read_only, now_ms, &wait), now_ms);
        // a time this machine's clock will not reach during the test (from
        // before its last start): as it is, long ago
        let far = clock + 1_000_000_000;
        let at = sealed(far, over, read_only, now_ms, &wait);
        assert_eq!(at, far);
        assert!(qualifies(0, over, read_only, at, now_ms, &wait));
        // a pinned segment, by the threshold of its kind
        let pinned = read_only | state::segment_meta::PINNED;
        let kinds = CompactThresholds {
            pinned_bytes: 4 << 20,
            ..wait
        };
        assert_eq!(sealed(clock, 4 << 20, pinned, now_ms, &kinds), now_ms);
        assert_eq!(
            sealed(clock, (4 << 20) - 1, pinned, now_ms, &kinds),
            SEALED_NOT_KNOWN
        );
        assert_eq!(
            sealed(clock, 4 << 20, read_only, now_ms, &kinds),
            SEALED_NOT_KNOWN
        );
        // The footer is read only where the answer can depend on it: not
        // with no wait set, not under the threshold, not in another state,
        // and not for the clause of a store that cannot grow.
        let none = CompactThresholds {
            min_sealed_ms: 0,
            ..wait
        };
        assert_eq!(
            sealed(clock, over, read_only, now_ms, &none),
            SEALED_NOT_KNOWN
        );
        assert_eq!(
            sealed(clock, over - 1, read_only, now_ms, &wait),
            SEALED_NOT_KNOWN
        );
        let active = state::segment_meta::ACTIVE;
        assert_eq!(sealed(clock, over, active, now_ms, &wait), SEALED_NOT_KNOWN);
        let full = CompactThresholds {
            cannot_grow_bytes: DEADEST_MIN_FREED_BYTES,
            ..wait
        };
        assert_eq!(
            sealed(clock, over - 1, read_only, now_ms, &full),
            SEALED_NOT_KNOWN
        );
        drop(file);
    }

    #[test]
    fn a_copy_is_made_outside_the_allocated_range_and_published_whole() {
        let temp = TempStore::new("compactor-probe");
        let dir = temp.path().to_path_buf();
        let store = Arc::new(Mutex::new(Weak::new()));
        let copies = Arc::new(AtomicU32::new(0));
        let probe = Probe {
            store: store.clone(),
            copies: copies.clone(),
        };
        let alloc = Arc::new(
            Allocator::open_read_write(
                &dir,
                RuntimeConfig::default(),
                OpenMode::CreateNew,
                Box::new(probe),
            )
            .unwrap(),
        );
        *store.lock().unwrap() = Arc::downgrade(&alloc);
        let mut addresses = Vec::new();
        {
            let mut ses = AllocatorSession::new(&alloc).unwrap();
            for i in 0..100u32 {
                let address = ses
                    .alloc(HeaderType(5), 256, &[], |bytes, _| {
                        bytes[AllocHeader::SIZE..].fill(i as u8)
                    })
                    .unwrap();
                addresses.push(address);
            }
            ses.sync(SyncType::None, &[]).unwrap();
            ses.finish().unwrap();
        }
        let stats = alloc.compact_now(0).unwrap();
        assert_eq!(stats.objects_moved, 100, "{stats:?}");
        assert_eq!(copies.load(Relaxed), 100);
        // every object is where its control block says, whole
        {
            let ses = AllocatorSession::new(&alloc).unwrap();
            for (i, address) in addresses.iter().enumerate() {
                let obj = ses.resolve(*address).unwrap();
                assert!(obj.bytes()[AllocHeader::SIZE..]
                    .iter()
                    .all(|b| *b == i as u8));
            }
        }
        *store.lock().unwrap() = Weak::new();
        Arc::try_unwrap(alloc)
            .ok()
            .expect("the only owner")
            .close()
            .unwrap();
    }

    /// The sessions' `allocated_bytes` (gofractally/psitri#63) is the advance
    /// of the segments' allocation positions: in a store none of whose
    /// segments has been given out a second time, exactly their sum. And the
    /// compactor's copies are a background session's.
    #[test]
    fn allocated_bytes_are_the_advance_of_the_allocation_positions() {
        let temp = TempStore::new("allocated");
        let dir = temp.path().to_path_buf();
        let store = Arc::new(Mutex::new(Weak::new()));
        let probe = Probe {
            store: store.clone(),
            copies: Arc::new(AtomicU32::new(0)),
        };
        let alloc = Arc::new(
            Allocator::open_read_write(
                &dir,
                RuntimeConfig::default(),
                OpenMode::CreateNew,
                Box::new(probe),
            )
            .unwrap(),
        );
        *store.lock().unwrap() = Arc::downgrade(&alloc);
        let positions = |alloc: &Allocator| -> u64 {
            (0..alloc.segment_count() as u32)
                .map(|seg| alloc.segment(seg).alloc_pos() as u64)
                .sum()
        };
        let allocated = |alloc: &Allocator| alloc.health().io.allocated_bytes;
        assert_eq!((allocated(&alloc), positions(&alloc)), (0, 0));

        let mut ses = AllocatorSession::new(&alloc).unwrap();
        let mut addresses = Vec::new();
        for i in 0..100u32 {
            let address = ses
                .alloc(HeaderType(5), 256, &[], |bytes, _| {
                    bytes[AllocHeader::SIZE..].fill(i as u8)
                })
                .unwrap();
            addresses.push(address);
        }
        // objects, before any sync
        assert!(allocated(&alloc) >= 100 * 256);
        assert_eq!(allocated(&alloc), positions(&alloc));
        // a sync header
        ses.sync(SyncType::None, &[]).unwrap();
        let synced = allocated(&alloc);
        assert!(synced > 100 * 256);
        assert_eq!(synced, positions(&alloc));
        // a synced object is copied to be changed
        for address in &addresses[..10] {
            ses.modify(*address, |bytes, _| bytes[AllocHeader::SIZE] ^= 0xff)
                .unwrap();
        }
        assert!(allocated(&alloc) >= synced + 10 * 256);
        assert_eq!(allocated(&alloc), positions(&alloc));
        // a commit that wrote nothing new but has root information: a marker
        ses.sync(SyncType::None, &[]).unwrap();
        ses.sync(SyncType::None, b"root information").unwrap();
        assert_eq!(allocated(&alloc), positions(&alloc));
        // the end of the session closes its segment
        ses.finish().unwrap();
        let by_users = allocated(&alloc);
        assert_eq!(by_users, positions(&alloc));
        assert_eq!(alloc.health().io.background_allocated_bytes, 0);
        assert_eq!(
            alloc.health().io.user_write_bytes,
            0,
            "an engine's to count"
        );

        // the compactor's copies (and the headers of its syncs)
        let stats = alloc.compact_now(0).unwrap();
        assert_eq!(stats.objects_moved, 100, "{stats:?}");
        let io = alloc.health().io;
        assert!(
            io.background_allocated_bytes >= stats.bytes_moved,
            "{io:?} {stats:?}"
        );
        assert_eq!(io.allocated_bytes - io.background_allocated_bytes, by_users);
        // a row is a session number's: the user's and the compactor's may
        // have had the same one, and are still told apart
        let mut rows = [crate::SessionIoRow::default(); 64];
        assert_eq!(alloc.session_io_rows(&mut rows), 64);
        let by_rows: u64 = rows.iter().map(|row| row.counts.allocated_bytes).sum();
        assert_eq!(by_rows, io.allocated_bytes);

        *store.lock().unwrap() = Weak::new();
        Arc::try_unwrap(alloc)
            .ok()
            .expect("the only owner")
            .close()
            .unwrap();
    }

    fn hybrid_state(now_ms: u64) -> SegmentPolicyState {
        SegmentPolicyState {
            initialized: true,
            last_freed: 0,
            last_sample_ms: now_ms,
            first_seen_ms: now_ms,
            last_change_ms: now_ms,
            rate_bytes_per_sec: 0.0,
            age_ms: 0,
            defer_since_ms: 0,
        }
    }

    #[test]
    fn hybrid_threshold_decays_from_idle_age_toward_its_floor() {
        let cfg = HybridCompactionConfig {
            enabled: true,
            cache_bytes: 0,
            decay_start_ms: 10_000,
            decay_half_life_ms: 10_000,
            floor_fraction_ppm: 125_000,
            ..HybridCompactionConfig::default()
        };
        let policy = HybridPolicy::new(cfg);
        let base = 16 * MB;
        let floor =
            ((WHOLLY_FREED_BYTES as u128 * cfg.floor_fraction_ppm as u128) / 1_000_000) as u64;
        let mut state = hybrid_state(0);
        state.last_change_ms = 0;
        // idle but before decay_start: unchanged
        let before = policy.effective_threshold(base, &state, 9_999, false);
        assert_eq!(before, base);
        // exactly one half-life after decay starts: halfway to the floor
        let after = policy.effective_threshold(base, &state, 20_000, false);
        let expected = floor as f64 + (base as f64 - floor as f64) * 0.5;
        assert!(
            (after as f64 - expected).abs() <= 2.0,
            "{after} vs {expected}"
        );
        // long idle: approaches the floor, never below it
        let long = policy.effective_threshold(base, &state, 20_000_000, false);
        assert_eq!(long, floor);
        // a store that cannot grow never decays
        assert_eq!(
            policy.effective_threshold(base, &state, 20_000_000, true),
            base
        );
        // disabled policy keeps the base threshold
        let disabled = HybridPolicy::new(HybridCompactionConfig {
            enabled: false,
            ..cfg
        });
        assert_eq!(
            disabled.effective_threshold(base, &state, 20_000_000, false),
            base
        );
    }

    #[test]
    fn hybrid_cold_residency_raises_the_threshold_but_not_above_a_whole_segment() {
        let cfg = HybridCompactionConfig {
            enabled: true,
            cache_bytes: 8 * 1024 * 1024 * 1024,
            cold_boost_ppm: 250_000,
            ..HybridCompactionConfig::default()
        };
        let mut policy = HybridPolicy::new(cfg);
        policy.churn_bytes_per_sec = 1024.0 * 1024.0 * 1024.0; // 1 GiB/s => 8 s cache
        let mut state = hybrid_state(0);
        state.last_change_ms = 1_000_000_000; // no idle decay
        state.age_ms = 8_000; // one cache lifetime => p = e^-1
        let base = 16 * MB;
        let got = policy.effective_threshold(base, &state, 1_000_000_000, false);
        let p = (-1.0f64).exp();
        let expected = base as f64 * (1.0 + (1.0 - p) * 0.25);
        assert!((got as f64 - expected).abs() <= 2.0, "{got} vs {expected}");
        // with no churn the proxy says resident: no boost
        policy.churn_bytes_per_sec = 0.0;
        assert_eq!(
            policy.effective_threshold(base, &state, 1_000_000_000, false),
            base
        );
    }

    #[test]
    fn hybrid_eta_deferral_waits_for_observed_progress_and_respects_its_cap() {
        let cfg = HybridCompactionConfig {
            enabled: true,
            defer_horizon_ms: 30_000,
            min_observation_ms: 1_000,
            max_defer_ms: 10_000,
            min_free_rate_bytes_per_sec: 1_000,
            ..HybridCompactionConfig::default()
        };
        let mut policy = HybridPolicy::new(cfg);
        policy.segments.resize(1, SegmentPolicyState::default());
        let now = 2_000_000;
        let freed = (SEGMENT_SIZE / 2) as u32; // half freed: 16 MiB live
        policy.segments[0] = SegmentPolicyState {
            initialized: true,
            last_freed: freed,
            last_sample_ms: now,
            first_seen_ms: now - 2_000,
            last_change_ms: now,
            // 1 MiB/s: 12 MiB above target live => 12 s <= 30 s horizon
            rate_bytes_per_sec: 1024.0 * 1024.0,
            age_ms: 0,
            defer_since_ms: 0,
        };
        // Too little observation yet: no deferral.
        policy.segments[0].first_seen_ms = now - 500;
        assert!(!policy.should_defer(0, freed, now, false));
        policy.segments[0].first_seen_ms = now - 2_000;
        assert!(policy.should_defer(0, freed, now, false));
        // After max_defer the cap expires even though ETA still looks good.
        assert!(!policy.should_defer(0, freed, now + 10_000, false));
        // A slow free rate is not progress.
        policy.segments[0].defer_since_ms = 0;
        policy.segments[0].rate_bytes_per_sec = 100.0;
        assert!(!policy.should_defer(0, freed, now, false));
        // A store that cannot grow ignores deferral entirely.
        policy.segments[0].rate_bytes_per_sec = 1024.0 * 1024.0;
        assert!(!policy.should_defer(0, freed, now, true));
    }

    #[test]
    fn hybrid_observe_tracks_free_rate_and_resets_recycled_segments() {
        let mut policy = HybridPolicy::new(HybridCompactionConfig {
            enabled: true,
            ..HybridCompactionConfig::default()
        });
        let read_only = state::segment_meta::READ_ONLY;
        let active = state::segment_meta::ACTIVE;
        let dt = 1_000u64;
        policy.observe(0, 1_000, read_only, 0, dt);
        policy.observe(0, 1_000 + 2 * 1024 * 1024, read_only, 0, 2 * dt);
        let s = policy.segments[0];
        assert!(s.initialized);
        assert!(
            s.rate_bytes_per_sec > 1_000_000.0,
            "{}",
            s.rate_bytes_per_sec
        );
        assert_eq!(s.last_freed, 1_000 + 2 * 1024 * 1024);
        // Leaving read_only forgets the state; a new use starts fresh.
        policy.observe(0, 0, active, 0, 3 * dt);
        assert!(!policy.segments[0].initialized);
        policy.observe(0, 10, read_only, 0, 4 * dt);
        let s = policy.segments[0];
        assert!(s.initialized);
        assert_eq!(s.last_freed, 10);
        assert_eq!(s.rate_bytes_per_sec, 0.0);
    }

    #[test]
    fn hybrid_config_is_process_memory_and_never_changes_the_store_format() {
        let temp = TempStore::new("hybrid-config");
        let dir = temp.path().to_path_buf();
        let defaults = HybridCompactionConfig::default();
        assert!(!defaults.enabled, "hybrid compaction is off by default");
        let store = Arc::new(Mutex::new(Weak::new()));
        let probe = Probe {
            store: store.clone(),
            copies: Arc::new(AtomicU32::new(0)),
        };
        let cfg = HybridCompactionConfig {
            enabled: true,
            defer_horizon_ms: 1234,
            decay_start_ms: 5678,
            decay_half_life_ms: 9012,
            floor_fraction_ppm: 250_000,
            cold_boost_ppm: 125_000,
            cache_bytes: 64 * MB,
            ..defaults
        };
        {
            let alloc = Arc::new(
                Allocator::open_read_write(
                    &dir,
                    RuntimeConfig::default(),
                    OpenMode::CreateNew,
                    Box::new(probe),
                )
                .unwrap(),
            );
            *store.lock().unwrap() = Arc::downgrade(&alloc);
            assert_eq!(alloc.hybrid_compaction_config(), defaults);
            alloc.set_hybrid_compaction_config(cfg).unwrap();
            assert_eq!(alloc.hybrid_compaction_config(), cfg);
            // The on-disk/visible threshold fields are unchanged.
            assert_eq!(alloc.compact_thresholds(), (16, 4));
            let h = alloc.health();
            assert_eq!(h.compact_unpinned_threshold_bytes, 16 * MB);
            assert_eq!(h.compact_pinned_threshold_bytes, 4 * MB);
            assert_eq!(h.compact_min_sealed_ms, 0);
            *store.lock().unwrap() = Weak::new();
            Arc::try_unwrap(alloc).ok().expect("owner").close().unwrap();
        }
        // A reopen gets the defaults again: nothing was written to the store.
        let probe = Probe {
            store: store.clone(),
            copies: Arc::new(AtomicU32::new(0)),
        };
        let alloc = Arc::new(
            Allocator::open_read_write(
                &dir,
                RuntimeConfig::default(),
                OpenMode::OpenExisting,
                Box::new(probe),
            )
            .unwrap(),
        );
        assert_eq!(alloc.hybrid_compaction_config(), defaults);
        *store.lock().unwrap() = Weak::new();
        Arc::try_unwrap(alloc).ok().expect("owner").close().unwrap();
    }

    #[test]
    fn force_defrag_packs_live_objects_into_the_head_and_truncates_the_tail() {
        let temp = TempStore::new("defrag");
        let dir = temp.path().to_path_buf();
        let store = Arc::new(Mutex::new(Weak::new()));
        let probe = Probe {
            store: store.clone(),
            copies: Arc::new(AtomicU32::new(0)),
        };
        let alloc = Arc::new(
            Allocator::open_read_write(
                &dir,
                RuntimeConfig::default(),
                OpenMode::CreateNew,
                Box::new(probe),
            )
            .unwrap(),
        );
        *store.lock().unwrap() = Arc::downgrade(&alloc);
        let obj = (4 * MB) as usize;
        let mut addrs = Vec::new();
        {
            let mut ses = AllocatorSession::new(&alloc).unwrap();
            for i in 0..10u8 {
                let address = ses
                    .alloc(HeaderType(5), obj, &[], |bytes, _| {
                        bytes[AllocHeader::SIZE..].fill(i)
                    })
                    .unwrap();
                addrs.push(address);
            }
            // Leave 4 objects (16 MiB) across two segments.
            for address in &addrs[..6] {
                ses.release(*address).unwrap();
            }
            ses.sync(SyncType::None, &[]).unwrap();
            ses.finish().unwrap();
        }
        let before = alloc.health().segment_count;
        assert!(before >= 2, "{before}");
        let stats = alloc.force_defrag().unwrap();
        assert_eq!(stats.segments_before, before as u64);
        assert_eq!(stats.segments_after, 1, "{stats:?}");
        assert!(stats.segments_moved >= 2, "{stats:?}");
        // The temporary destination's batch is copied once more, not every
        // source (16 MiB live would otherwise move 32 MiB).
        assert!(
            stats.bytes_moved < 2 * 16 * MB,
            "defrag rewrote clean sources: {stats:?}"
        );
        assert!(stats.padding_bytes <= SEGMENT_SIZE, "{stats:?}");
        assert_eq!(alloc.health().store_bytes, SEGMENT_SIZE);
        assert_eq!(alloc.health().segment_count, 1);
        // Live objects survived with their contents and no high-index segment remains.
        {
            let ses = AllocatorSession::new(&alloc).unwrap();
            for (i, address) in addrs[6..].iter().enumerate() {
                let resolved = ses.resolve(*address).unwrap();
                assert!(resolved.bytes()[AllocHeader::SIZE..]
                    .iter()
                    .all(|b| *b == (i + 6) as u8));
            }
        }
        // A second defrag is a no-op: nothing is copied.
        let again = alloc.force_defrag().unwrap();
        assert_eq!(again.segments_after, 1, "{again:?}");
        assert_eq!(again.bytes_moved, 0, "{again:?}");
        assert_eq!(again.objects_moved, 0, "{again:?}");
        assert_eq!(again.segments_moved, 0, "{again:?}");
        *store.lock().unwrap() = Weak::new();
        Arc::try_unwrap(alloc).ok().expect("owner").close().unwrap();
    }

    #[test]
    fn force_defrag_keeps_a_packed_store_with_unused_room() {
        let temp = TempStore::new("defrag-room");
        let dir = temp.path().to_path_buf();
        let store = Arc::new(Mutex::new(Weak::new()));
        let probe = Probe {
            store: store.clone(),
            copies: Arc::new(AtomicU32::new(0)),
        };
        let alloc = Arc::new(
            Allocator::open_read_write(
                &dir,
                RuntimeConfig::default(),
                OpenMode::CreateNew,
                Box::new(probe),
            )
            .unwrap(),
        );
        *store.lock().unwrap() = Arc::downgrade(&alloc);
        // 16 MiB objects: two do not fit in one segment, so each of the three
        // live segments has much more unused room than segment slack allows if
        // a second segment would have to be packed from scratch.
        let obj = (16 * MB) as usize;
        let mut addrs = Vec::new();
        {
            let mut ses = AllocatorSession::new(&alloc).unwrap();
            for i in 0..3u8 {
                let address = ses
                    .alloc(HeaderType(5), obj, &[], |bytes, _| {
                        bytes[AllocHeader::SIZE..].fill(i)
                    })
                    .unwrap();
                addrs.push(address);
            }
            ses.sync(SyncType::None, &[]).unwrap();
            ses.finish().unwrap();
        }
        assert_eq!(alloc.health().segment_count, 3);
        let stats = alloc.force_defrag().unwrap();
        assert_eq!(stats.segments_after, 3, "{stats:?}");
        assert_eq!(stats.bytes_moved, 0, "{stats:?}");
        assert_eq!(stats.objects_moved, 0, "{stats:?}");
        assert_eq!(stats.segments_moved, 0, "{stats:?}");
        let again = alloc.force_defrag().unwrap();
        assert_eq!(again.bytes_moved, 0, "{again:?}");
        {
            let ses = AllocatorSession::new(&alloc).unwrap();
            for (i, address) in addrs.iter().enumerate() {
                let resolved = ses.resolve(*address).unwrap();
                assert!(resolved.bytes()[AllocHeader::SIZE..]
                    .iter()
                    .all(|b| *b == i as u8));
            }
        }
        *store.lock().unwrap() = Weak::new();
        Arc::try_unwrap(alloc).ok().expect("owner").close().unwrap();
    }

    #[test]
    fn force_defrag_refuses_while_a_read_or_write_session_is_open() {
        let temp = TempStore::new("defrag-busy");
        let dir = temp.path().to_path_buf();
        let store = Arc::new(Mutex::new(Weak::new()));
        let probe = Probe {
            store: store.clone(),
            copies: Arc::new(AtomicU32::new(0)),
        };
        let alloc = Arc::new(
            Allocator::open_read_write(
                &dir,
                RuntimeConfig::default(),
                OpenMode::CreateNew,
                Box::new(probe),
            )
            .unwrap(),
        );
        *store.lock().unwrap() = Arc::downgrade(&alloc);
        let ses = AllocatorSession::new(&alloc).unwrap();
        match alloc.force_defrag() {
            Err(Error::InvalidArgument(_)) => {}
            other => panic!("expected refusal while a session is open: {other:?}"),
        }
        drop(ses);
        *store.lock().unwrap() = Weak::new();
        Arc::try_unwrap(alloc).ok().expect("owner").close().unwrap();
    }
}
