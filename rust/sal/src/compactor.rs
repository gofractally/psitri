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
use core::sync::atomic::Ordering::Relaxed;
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
        // as the compactor's loop does between passes: emptied segments come
        // back, and pinned segments over the budget stop being pinned
        self.recycle_segments()?;
        let mut ses = AllocatorSession::new_of_kind(self, crate::SessionKind::Background)?;
        let result = crate::read_cache::promote_rcache_data(self, &mut ses, &mut stats);
        let finished = ses.finish();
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
}

/// `compactor_loop`.
fn compactor_loop(alloc: &Allocator, thread: &ThreadControl) {
    let Ok(mut ses) = AllocatorSession::new_of_kind(alloc, crate::SessionKind::Background) else {
        return; // all 64 session numbers are taken: nothing to compact with
    };
    let mut stats = CompactStats::default();
    let mut promoted = crate::read_cache::PromoteStats::default();
    while thread.yield_for(Duration::ZERO) {
        // A flush of the store has failed: nothing more of it is flushed, so
        // nothing this thread moved could be given back. It stops; the owner
        // ends the process ([`crate::Error::FlushFailed`]).
        if alloc.flush_failure().is_some() {
            break;
        }
        // The read cache, when it is on: what the sessions queued is moved
        // before and after a compaction, as in the C++ loop. Off: nothing of
        // it is done.
        // (an error: no room to copy into, or the file could not be extended:
        // the compactor waits, it does not stop)
        let cache = alloc.read_cache_on();
        let mut worked = false;
        let mut promote = |ses: &mut AllocatorSession<'_>| {
            cache
                && crate::read_cache::promote_rcache_data(alloc, ses, &mut promoted)
                    .unwrap_or(false)
        };
        worked |= promote(&mut ses);
        worked |=
            compact_threshold_pass(alloc, &mut ses, thread, &mut stats, true).unwrap_or(false);
        worked |= promote(&mut ses);
        worked |=
            compact_threshold_pass(alloc, &mut ses, thread, &mut stats, false).unwrap_or(false);
        let before = stats.segments;
        let _ = compact_deadest_segments(alloc, &mut ses, thread, &mut stats);
        worked |= stats.segments != before;
        let _ = alloc.recycle_segments();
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
/// C++ `sal::deadest_min_freed_bytes`: the least freed space from which a
/// segment of a store that cannot grow is worth moving (64 KiB).
pub const DEADEST_MIN_FREED_BYTES: u64 = 64 * 1024;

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
    pinned: bool,
) -> Result<bool> {
    let n: usize = if pinned { 16 } else { 8 };
    // The thresholds as they are now: loaded from the mapped configuration at
    // each pass, never kept between passes (`Allocator::set_compact_thresholds`).
    let thresholds = alloc.compact_thresholds_now().for_threshold_pass();
    let now_ms = crate::allocator::now_msec();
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
        // (not what the compactor's own copies left unused in it)
        let freed = alloc.segment_freed_to_gain(seg);
        let sealed_ms = sealed_ms_for(alloc.segs_region(), seg, freed, flags, now_ms, &thresholds);
        if !qualifies(seg, freed, flags, sealed_ms, now_ms, &thresholds) {
            continue;
        }
        let freed = freed as u64;
        let key = alloc.meta_vage(seg).load(Relaxed);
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
        if thread.stopping() {
            return Ok(false);
        }
        compact_segment(alloc, ses, listed.seg, Some(thread), stats)?;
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
    // (the deadest by what moving them gives back: a segment this compactor
    // filled is not dead by what its copying left unused in it, or the 64
    // deadest of a store of large objects would be 64 such segments at every
    // pass, for ever)
    let mut dead: Vec<(u32, u32)> = (0..alloc.segment_count() as u32)
        .map(|seg| (alloc.segment_freed_to_gain(seg), seg))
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
        if thread.stopping() {
            return Ok(());
        }
        compact_segment(alloc, ses, seg, Some(thread), stats)?;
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
    let r = compact_segment_locked(alloc, ses, seg, thread, stats);
    // Give the lock back before the next segment: the compactor's own position
    // must not hold back the segment it has just queued.
    ses.release_read_lock();
    r
}

fn compact_segment_locked(
    alloc: &Allocator,
    ses: &mut AllocatorSession<'_>,
    seg: u32,
    thread: Option<&ThreadControl>,
    stats: &mut CompactStats,
) -> Result<()> {
    let cfg = alloc.config_rw();
    // One compaction at a time in the process: the C++ has one compactor thread,
    // and the read-lock queue one producer. (`compact_now` on another thread is
    // serialized with the compactor thread here; whichever comes second finds
    // the segment no longer compactable.)
    let _one = alloc.compaction_lock();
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
    use std::sync::{Mutex, Weak};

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
        let dir = std::env::temp_dir().join(format!("sal-compactor-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The sessions' `allocated_bytes` (gofractally/psitri#63) is the advance
    /// of the segments' allocation positions: in a store none of whose
    /// segments has been given out a second time, exactly their sum. And the
    /// compactor's copies are a background session's.
    #[test]
    fn allocated_bytes_are_the_advance_of_the_allocation_positions() {
        let dir = std::env::temp_dir().join(format!("sal-allocated-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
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
        let _ = std::fs::remove_dir_all(&dir);
    }
}
