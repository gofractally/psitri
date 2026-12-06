//! `src/allocator.cpp`, recovery: what an open does to a store its last
//! read-write owner did not close. `reset_reference_counts` (an application
//! crash), `recover_from_power_loss`, `recover` (full verification), and what
//! they share: the walk from the roots (`recursive_retain_all`),
//! `control_block_alloc::release_unreachable` and `rebuild_segment_metadata`.
//!
//! All of it runs with the allocator held exclusively (`&mut Allocator`): no
//! session exists and no thread runs.
//!
//! # What a dead writer leaves
//!
//! * **The process died, the system went on** (`reset_reference_counts`). The
//!   mapped files hold what the process had stored: the control blocks are
//!   right about where every object is. Reference counts may be too high
//!   (references held by the dead process's transactions and snapshots) and
//!   objects may exist that nothing reaches (an uncommitted transaction's).
//!   Counts above 1 are set to 1, every root is walked and each reference it
//!   reaches counted, and what the walk did not reach is freed.
//! * **The machine stopped** (`recover_from_power_loss`). The control blocks
//!   are never flushed by a commit and cannot be trusted; they are rebuilt from
//!   the segments. In a store that syncs its commits, a segment is trusted only
//!   up to the last sync header that chains back to its start
//!   (`truncate_unsynced_tails`); roots come from the newest commit known, in
//!   the roots file or in a sync header.
//! * **Full verification** (`recover`): control blocks rebuilt from the
//!   segments as they are, and every reachable object that carries a checksum
//!   checked against it. One that does not match fails the recovery before
//!   anything is freed.

use crate::alloc_header::{self, AllocHeader, HeaderType, SYNC_HEADER_USER_DATA_CAPACITY};
use crate::allocator::{root_object_check, Allocator, RecoveryContext, ROOT_COUNT};
use crate::config::{CACHELINE_SIZE, SEGMENT_SIZE};
use crate::control_block::ControlBlockData;
use crate::error::{Error, Result};
use crate::location::Location;
use crate::mapped_memory::allocator_state as state;
use crate::mapped_memory::segment::SEGMENT_END_POS;
use crate::numbers::{PtrAddress, TreeId, NULL_PTR_ADDRESS};
use core::sync::atomic::Ordering::Relaxed;

/// `allocator::recovery_hooks`, without the walk (which is the engine's
/// [`crate::ObjectTypeOps::recovery_walk`]) and without `restart_threads` (the
/// owner starts the threads after recovery).
#[derive(Clone, Copy, Debug, Default)]
pub struct RecoveryHooks {
    /// Recount every segment's live data after recovery: segments left active
    /// by dead sessions become compactable, and segments with no live object
    /// become free.
    pub rebuild_segment_metadata: bool,
    /// Fail, before anything is freed, if a root or a reachable reference has no
    /// object behind it.
    pub fail_on_unresolved: bool,
    /// `recover_from_power_loss`: keep only what a commit flushed. In each
    /// segment, everything after the last sync header that chains back to the
    /// segment's start was written but never flushed. Requires that every commit
    /// syncs: only for stores opened with `sync_mode` fsync or stronger.
    pub truncate_unsynced_tails: bool,
}

/// What a recovery walk found (the C++ logs it).
#[derive(Clone, Copy, Debug, Default)]
pub struct RecoveryStats {
    /// Objects reached from the roots.
    pub reachable: u64,
    /// Reachable references with no object behind them.
    pub unresolved: u64,
    /// Reachable objects that matched their checksum (`recover` only).
    pub verified: u64,
    /// Reachable objects that carry no checksum and could not be checked.
    pub unchecked: u64,
    /// Reachable objects whose bytes do not match their checksum.
    pub corrupt: u64,
    /// Control blocks freed because nothing reaches them.
    pub freed: u64,
    /// Segments that hold live data after recovery, and segments that are free.
    pub segments_with_data: u64,
    pub segments_free: u64,
    /// Roots taken from a sync header (power loss).
    pub roots_from_sync_headers: u64,
    /// Copies of objects the rebuild from the segments did not take because
    /// they were not whole (a checksum that does not match, or a header with
    /// nothing behind it), where another copy of the same sequence was there to
    /// take: what a process leaves that dies while it copies a live object, if
    /// it advanced the allocation position first.
    pub passed_over: u64,
}

/// `recovery_location_index`: which copy of an address the segment scan keeps.
struct LocationIndex {
    seen: Vec<u64>,
    /// the copy held was asked about and is whole
    whole: Vec<u64>,
    sequence: Vec<u64>,
    location: Vec<u64>,
    newest_sequence: u64,
    any_sequence: bool,
    passed_over: u64,
}
impl LocationIndex {
    fn new() -> Self {
        LocationIndex {
            seen: Vec::new(),
            whole: Vec::new(),
            sequence: Vec::new(),
            location: Vec::new(),
            newest_sequence: 0,
            any_sequence: false,
            passed_over: 0,
        }
    }
    fn sequence_newer(candidate: u64, current: u64) -> bool {
        // the field holds the 32-bit allocation sequence, which wraps: compared
        // in a signed window
        candidate != current && (candidate as u32).wrapping_sub(current as u32) as i32 > 0
    }
    /// Whether the copy at `new_loc` (cachelines) with `sequence` is the one to
    /// keep for `addr`. Segments are offered newest first, and the objects of a
    /// segment in the order they were written.
    ///
    /// A newer sequence wins: the address was freed and allocated again. Copies
    /// of ONE sequence are the same object at different times (a writer's
    /// copy-on-write, the compactor's move), and the one written last wins: the
    /// one in the newer segment, or further on in the same segment.
    ///
    /// Except when it is not whole. A copy's header is written before its
    /// content, and a process that died in between left, where the allocation
    /// position had already been advanced over it (the C++ compactor and
    /// `copy_on_write` did that, and this port's compactor), a header with the
    /// object's address and sequence in front of bytes that are not the
    /// object. So where two copies of one sequence compete, the later one is
    /// taken only if `whole(location)` accepts it, and the earlier one is taken
    /// instead when it does not. A copy with no rival is not asked about: there
    /// is nothing to fall back to, and the walk's verification says what it has
    /// to say about it.
    fn should_store(
        &mut self,
        addr: PtrAddress,
        sequence: u64,
        new_loc: Location,
        whole: &mut dyn FnMut(Location) -> bool,
    ) -> bool {
        if !self.any_sequence || Self::sequence_newer(sequence, self.newest_sequence) {
            self.any_sequence = true;
            self.newest_sequence = sequence;
        }
        let index = addr.0 as usize;
        if index >= self.sequence.len() {
            let n = (index + 1).next_multiple_of(1 << 16);
            self.sequence.resize(n, 0);
            self.location.resize(n, 0);
            self.seen.resize(n / 64, 0);
            self.whole.resize(n / 64, 0);
        }
        let (word, mask) = (index / 64, 1u64 << (index % 64));
        if self.seen[word] & mask == 0 {
            self.seen[word] |= mask;
            self.sequence[index] = sequence;
            self.location[index] = new_loc.cacheline();
            return true;
        }
        let current = self.sequence[index];
        if Self::sequence_newer(sequence, current) {
            self.sequence[index] = sequence;
            self.location[index] = new_loc.cacheline();
            self.whole[word] &= !mask; // (what was known was about another copy)
            return true;
        }
        if sequence != current {
            return false;
        }
        let current_loc = Location::from_cacheline(self.location[index]);
        if new_loc.segment() == current_loc.segment() {
            // Written after the one held, in the same segment: it replaces it
            // if it is whole.
            if new_loc.segment_offset() <= current_loc.segment_offset() {
                return false;
            }
            if !whole(new_loc) {
                self.passed_over += 1;
                return false;
            }
            self.location[index] = new_loc.cacheline();
            self.whole[word] |= mask;
            return true;
        }
        // An older segment's copy: the one held was written after it, and stays
        // unless it is not whole and this one is.
        if self.whole[word] & mask != 0 {
            return false;
        }
        if whole(current_loc) {
            self.whole[word] |= mask;
            return false;
        }
        if !whole(new_loc) {
            return false;
        }
        self.location[index] = new_loc.cacheline();
        self.whole[word] |= mask;
        self.passed_over += 1;
        true
    }
    fn next_sequence(&self) -> u32 {
        if self.any_sequence {
            (self.newest_sequence as u32).wrapping_add(1)
        } else {
            0
        }
    }
}

/// One sync header of a segment, as far as recovery reads it.
struct SyncInfo {
    size: u32,
    timestamp: u64,
    prev_aheader_pos: u32,
    start_checksum_pos: u32,
    sync_checksum: u64,
    /// `get_root_info()`: (root index, root address, root version).
    root_info: Option<(u32, u32, u64)>,
}

impl Allocator {
    fn read_sync_header(&self, base: usize, pos: usize) -> SyncInfo {
        let segs = self.segs_region();
        let at = base + pos;
        let header = segs.read::<AllocHeader>(at);
        let user_len = segs.read::<u8>(at + 59) as usize;
        // sync_root_info: {root_index, root_address, version_address, root_version}
        let root_info = (user_len == 24 && user_len <= SYNC_HEADER_USER_DATA_CAPACITY).then(|| {
            (
                segs.read::<u32>(at + 32),
                segs.read::<u32>(at + 36),
                segs.read::<u64>(at + 48),
            )
        });
        SyncInfo {
            size: header.size(),
            timestamp: segs.read::<u64>(at + 16),
            prev_aheader_pos: segs.read::<u32>(at + 24),
            start_checksum_pos: segs.read::<u32>(at + 28),
            sync_checksum: segs.read::<u64>(at + 60),
            root_info,
        }
    }
    /// XXH3 of `[from, to)` of the segment at `base`.
    fn segment_hash(&self, base: usize, from: usize, to: usize) -> u64 {
        // SAFETY: inside one segment of the mapped file (the callers bound both
        // positions by the segment's object area); recovery holds the allocator
        // exclusively, so nothing writes while the slice is alive.
        let bytes = unsafe { self.segs_region().slice(base + from, to - from) };
        alloc_header::xxh3_64(bytes)
    }

    /// `scan_durable_prefix`: the flushed prefix of segment `seg`, found by
    /// walking forward from its start without trusting the footer (the
    /// allocation position and the last-header position live in the segment's
    /// final page, which a commit does not flush). A sync header is accepted
    /// only if it continues the chain: it names the previous accepted header, is
    /// not older than it, and its checksum (when one was written) matches.
    /// Returns (end of the prefix, position of its last sync header).
    fn scan_durable_prefix(&self, seg: u32, mut on_sync: impl FnMut(u32, &SyncInfo)) -> (u32, u32) {
        let base = seg as usize * SEGMENT_SIZE as usize;
        let segs = self.segs_region();
        let limit = SEGMENT_END_POS as usize;
        let (mut end, mut last_sync_pos, mut last_time) = (0u32, 0u32, 0u64);
        let mut pos = 0usize;
        while pos + 68 <= limit {
            let header = segs.read::<AllocHeader>(base + pos);
            let size = header.size() as usize;
            // Every object is a whole number of grains, except the sync header
            // that closes a finalized segment: it runs to the end of the usable
            // space, one footer short of a grain boundary.
            let whole_grains = size % CACHELINE_SIZE as usize == 0 || size == limit - pos;
            if size == 0 || !whole_grains || size > limit - pos {
                break;
            }
            if header.header_type() == HeaderType::SYNC_HEAD {
                let sh = self.read_sync_header(base, pos);
                if sh.prev_aheader_pos != last_sync_pos
                    || sh.timestamp < last_time
                    || sh.start_checksum_pos as usize > pos
                {
                    break;
                }
                if sh.sync_checksum != 0
                    && self.segment_hash(base, sh.start_checksum_pos as usize, pos + 60)
                        != sh.sync_checksum
                {
                    break;
                }
                on_sync(pos as u32, &sh);
                end = (pos + size) as u32;
                last_sync_pos = pos as u32;
                last_time = sh.timestamp;
            }
            pos += size;
        }
        (end, last_sync_pos)
    }

    /// `find_last_valid_sync`: the last sync header of the footer's chain whose
    /// checksum (if it has one) matches; 0 if none.
    fn find_last_valid_sync(&self, seg: u32) -> u32 {
        let base = seg as usize * SEGMENT_SIZE as usize;
        let segs = self.segs_region();
        let mut pos = self.segment(seg).last_aheader_pos() as usize;
        let mut steps = 0;
        while pos > 0 && pos + 68 <= SEGMENT_END_POS as usize && steps < 1 << 20 {
            steps += 1;
            if segs.read::<AllocHeader>(base + pos).header_type() != HeaderType::SYNC_HEAD {
                break;
            }
            let sh = self.read_sync_header(base, pos);
            if sh.sync_checksum == 0 {
                return pos as u32; // no checksum was written: trusted
            }
            if sh.start_checksum_pos as usize <= pos
                && self.segment_hash(base, sh.start_checksum_pos as usize, pos + 60)
                    == sh.sync_checksum
            {
                return pos as u32;
            }
            if sh.prev_aheader_pos as usize >= pos {
                break;
            }
            pos = sh.prev_aheader_pos as usize;
        }
        0
    }

    /// The segments, newest first by `_provider_sequence`.
    fn segments_newest_first(&self) -> Vec<u32> {
        let mut index: Vec<u32> = (0..self.segment_count() as u32).collect();
        index.sort_by_key(|&s| core::cmp::Reverse(self.segment(s).provider_sequence()));
        index
    }

    /// Phase "scan" of `recover` and `recover_from_power_loss`: every object
    /// header below `valid_end` of segment `seg` gives its address a control
    /// block (reference count 1) at the newest copy seen.
    fn scan_segment_objects(
        &self,
        seg: u32,
        valid_end: u32,
        index: &mut LocationIndex,
    ) -> Result<()> {
        let base = seg as usize * SEGMENT_SIZE as usize;
        let segs = self.segs_region();
        let end = (valid_end as u64).min(SEGMENT_END_POS) as usize;
        let mut pos = 0usize;
        while pos + AllocHeader::SIZE <= end {
            let header = segs.read::<AllocHeader>(base + pos);
            let size = header.size() as usize;
            if header.address().is_null() || size == 0 {
                break;
            }
            if size < AllocHeader::SIZE || pos + size > SEGMENT_END_POS as usize {
                break; // (not a chain of objects from here on)
            }
            if header.header_type() != HeaderType::SYNC_HEAD {
                let addr = header.address();
                let loc = Location::from_absolute_address((base + pos) as u64);
                // (asked only of one of two copies of a sequence: see `should_store`)
                let mut whole = |at: Location| self.recovery_copy_is_whole(addr, at);
                if self.control_blocks().recovery_get_or_alloc(addr)?
                    && index.should_store(addr, header.sequence(), loc, &mut whole)
                {
                    if let Some(cb) = self.control_blocks().control_block(addr) {
                        cb.store(ControlBlockData::from_fields(
                            1,
                            0,
                            loc.cacheline(),
                            false,
                            false,
                        ));
                    }
                }
            }
            pos += size;
        }
        Ok(())
    }

    /// `allocator::recovery_copy_is_whole`: can the bytes at `loc` be the object
    /// `addr`? Not when the header's size does not fit what its segment holds,
    /// and not when the engine says so ([`crate::ObjectTypeOps::could_be_whole`]:
    /// a checksum that does not match, or a header with nothing but zeros
    /// behind it).
    fn recovery_copy_is_whole(&self, addr: PtrAddress, loc: Location) -> bool {
        let Ok(obj) = self.object_at(addr, loc.absolute_address()) else {
            return false;
        };
        let end = (self.segment(loc.segment()).alloc_pos() as u64).min(SEGMENT_END_POS);
        if loc.segment_offset() as u64 + obj.size() as u64 > end {
            return false;
        }
        self.ops().could_be_whole(obj)
    }

    /// `allocator::resolve`: whether `addr` names an object the control blocks
    /// and the segments agree on.
    fn recovery_resolves(&self, addr: PtrAddress) -> bool {
        let Some(word) = self.control_block(addr) else {
            return false;
        };
        word.ref_count() != 0
            && (word.is_custom() || self.object_at(addr, word.loc().absolute_address()).is_ok())
    }

    /// `begin_recovery_walk`, the walk of every root (`recursive_retain_all`,
    /// as a loop over a work list) and `finish_recovery_walk`.
    ///
    /// Every reference reached adds one to its target's count (each target
    /// starts at 1: its "exists" count, which `release_unreachable` takes away
    /// again). An object is entered once, the first time it is reached.
    fn recovery_walk(
        &self,
        hooks: &RecoveryHooks,
        verify_checksums: bool,
        stats: &mut RecoveryStats,
    ) -> Result<()> {
        // The engine installs a walk: the share counters are tallied afresh.
        self.iref().clear_all();
        let (ops, iref) = self.ops_and_iref();
        let capacity = self.control_blocks().capacity() as usize;
        let mut visited = vec![0u64; capacity.div_ceil(64)];
        let mut todo: Vec<PtrAddress> = Vec::new();
        let mut children: Vec<PtrAddress> = Vec::new();
        for ro in 0..ROOT_COUNT {
            let root = self.get_root(ro)?;
            if !root.is_null() {
                todo.push(root);
            }
        }
        while let Some(addr) = todo.pop() {
            if addr.is_null() {
                continue;
            }
            let Some(cb) = self
                .control_blocks()
                .control_block(addr)
                .filter(|cb| cb.load().ref_count() != 0)
            else {
                stats.unresolved += 1;
                continue;
            };
            let prev = match cb.retain() {
                Ok(prev) => prev,
                Err(_) => {
                    return Err(Error::Recovery(format!(
                        "object {} has more references than a control block can count",
                        addr.0
                    )))
                }
            };
            let (word, mask) = (addr.0 as usize / 64, 1u64 << (addr.0 % 64));
            if visited[word] & mask != 0 {
                continue;
            }
            visited[word] |= mask;
            // a custom control block is retained, not dereferenced
            if prev.is_custom() {
                continue;
            }
            let Ok(obj) = self.object_at(addr, prev.loc().absolute_address()) else {
                stats.unresolved += 1;
                continue;
            };
            stats.reachable += 1;
            if verify_checksums {
                if obj.header().checksum() == 0 {
                    stats.unchecked += 1;
                } else if alloc_header::verify_checksum(obj.bytes()) {
                    stats.verified += 1;
                } else {
                    // its bytes are not the ones that were written: the
                    // references it holds are not followed
                    stats.corrupt += 1;
                    continue;
                }
            }
            children.clear();
            let mut ctx = RecoveryContext {
                children: &mut children,
                iref,
            };
            if ops.recovery_walk(obj, &mut ctx).is_err() {
                // an object the engine cannot read owns references nobody can
                // count: the store cannot be trusted
                stats.unresolved += 1;
                continue;
            }
            todo.extend(children.iter().copied().filter(|c| !c.is_null()));
        }
        // finish_recovery_walk
        if stats.corrupt != 0 {
            return Err(Error::Recovery(format!(
                "recovery found {} reachable object(s) whose bytes do not match their checksum; \
                 nothing was freed",
                stats.corrupt
            )));
        }
        if hooks.fail_on_unresolved && stats.unresolved != 0 {
            return Err(Error::Recovery(format!(
                "recovery found {} reachable reference(s) with no object behind them; nothing \
                 was freed",
                stats.unresolved
            )));
        }
        Ok(())
    }

    /// `rebuild_segment_metadata`: recounts every segment's live data. A segment
    /// with no live object becomes free (and its footer says so); one with live
    /// objects becomes read-only and compactable, with what is not live counted
    /// as freed. The provider's maps and queues and the read-lock queue are
    /// emptied.
    fn rebuild_segment_metadata(&mut self, stats: &mut RecoveryStats) {
        use state::provider as p;
        use state::segment_meta as m;
        let h = self.header_region();
        h.fill(p::MLOCK_SEGMENTS, p::BITMAP_SIZE, 0);
        h.fill(p::FREE_SEGMENTS, p::BITMAP_SIZE, 0);
        self.forget_pinned();
        for q in [p::READY_PINNED, p::READY_UNPINNED] {
            h.atomic_u64(q + p::POLY_CONSUMER).store(0, Relaxed);
            h.atomic_u64(q + p::POLY_PRODUCER).store(0, Relaxed);
            h.atomic_u64(q + p::POLY_BITMAP).store(0, Relaxed);
        }
        let q = self.read_lock_queue();
        q.reset_recycled_segments();
        q.reset_all_session_locks();

        let segs = self.segs_region();
        for seg in 0..self.segment_count() as u32 {
            let s = self.segment(seg);
            let base = s.base();
            let end = (s.alloc_pos() as u64).min(SEGMENT_END_POS) as usize;
            let mut live = 0u64;
            let mut pos = 0usize;
            while pos + AllocHeader::SIZE <= end {
                let header = segs.read::<AllocHeader>(base + pos);
                let size = header.size() as usize;
                if size < AllocHeader::SIZE || pos + size > SEGMENT_END_POS as usize {
                    break;
                }
                if header.header_type() != HeaderType::SYNC_HEAD {
                    if let Some(word) = self.control_block(header.address()) {
                        if word.ref_count() != 0
                            && !word.is_custom()
                            && word.loc().absolute_address() == (base + pos) as u64
                        {
                            live += size as u64;
                        }
                    }
                }
                pos += size;
            }
            if live == 0 {
                // Nothing references this segment: a footer later scans read as
                // unused. (The C++ also gives its blocks back: `punch_hole`.)
                // Stored only where it changes something: a free segment's last
                // page is not made dirty for nothing.
                if s.alloc_pos() != 0 {
                    s.set_alloc_pos(0);
                }
                if s.first_write_pos() != 0 {
                    s.set_first_write_pos(0);
                }
                if s.provider_sequence() != 0 {
                    s.set_provider_sequence(0);
                }
                if s.last_aheader_pos() != 0 {
                    s.set_last_aheader_pos(0);
                }
                self.meta_vage(seg).store(0, Relaxed);
                self.meta_freed(seg).store(0, Relaxed);
                self.meta_flags(seg)
                    .store(m::FREE, core::sync::atomic::Ordering::Release);
                stats.segments_free += 1;
                continue;
            }
            // A dead session may have left this segment open: frozen, so that the
            // compactor may walk it, with its unused tail counted as reclaimable.
            if !s.is_finalized() {
                s.set_close_time(crate::allocator::now_msec().max(1));
            }
            if s.first_write_pos() != SEGMENT_SIZE {
                s.set_first_write_pos(SEGMENT_SIZE as u32);
            }
            self.meta_vage(seg).store(s.age_average(), Relaxed);
            self.meta_freed(seg).store(
                (SEGMENT_END_POS - live.min(SEGMENT_END_POS)) as u32,
                Relaxed,
            );
            self.meta_flags(seg)
                .store(m::READ_ONLY, core::sync::atomic::Ordering::Release);
            stats.segments_with_data += 1;
        }
    }

    /// What every recovery ends with: the provider's sequence counter above
    /// every segment's, and the free set made again from the segment states.
    fn finish_recovery(&mut self, max_provider_seq: Option<u32>) {
        if let Some(max) = max_provider_seq {
            self.header_region()
                .atomic_u32(state::provider::NEXT_ALLOC_SEQ)
                .store(max.wrapping_add(1), Relaxed);
        }
        self.header_region()
            .atomic_u8(state::OFFSET_CLEAN_EXIT_FLAG)
            .store(0, Relaxed);
        self.read_lock_queue().reset_all_session_locks();
        self.repair_provider_state();
    }

    /// `reset_reference_counts()`: `recovery_mode::app_crash`. Reference counts
    /// above 1 are reset to 1, every root is walked and what it reaches counted,
    /// and what no root reaches is freed. The control blocks' locations are
    /// kept: they are what the dead process had published.
    ///
    /// Fails with [`Error::Recovery`], before anything is freed, when a
    /// reachable reference has no object behind it (the control blocks do not
    /// describe the roots: the caller falls back to
    /// [`Allocator::recover_from_power_loss`]).
    pub fn reset_reference_counts(&mut self, hooks: &RecoveryHooks) -> Result<RecoveryStats> {
        self.require_recoverable()?;
        let mut stats = RecoveryStats::default();
        self.settle_interrupted_root_exchanges()?;
        self.control_blocks().recovery_reset_all_refs();
        self.recovery_walk(hooks, false, &mut stats)?;
        stats.freed = self.control_blocks().recovery_release_unreachable();
        if hooks.rebuild_segment_metadata {
            self.rebuild_segment_metadata(&mut stats);
        }
        self.finish_recovery(None);
        Ok(stats)
    }

    /// `recover()`: `recovery_mode::full_verify`. Control blocks are cleared and
    /// rebuilt from the segments (newest copy of each address), the roots are
    /// walked, and every reachable object that carries a checksum is checked
    /// against it: one that does not match fails the recovery before anything is
    /// freed. An object without a checksum cannot be checked; they are counted.
    pub fn recover(&mut self, hooks: &RecoveryHooks) -> Result<RecoveryStats> {
        self.require_recoverable()?;
        let mut stats = RecoveryStats::default();
        self.control_blocks().recovery_clear_all();
        let mut index = LocationIndex::new();
        let mut max_provider_seq = 0u32;
        for seg in self.segments_newest_first() {
            let s = self.segment(seg);
            if s.provider_sequence() == 0 && s.alloc_pos() == 0 {
                continue; // never used, or free
            }
            max_provider_seq = max_provider_seq.max(s.provider_sequence());
            self.scan_segment_objects(seg, s.alloc_pos(), &mut index)?;
        }
        self.control_blocks()
            .recovery_set_next_alloc_sequence(index.next_sequence());
        stats.passed_over = index.passed_over;
        self.recovery_walk(hooks, true, &mut stats)?;
        stats.freed = self.control_blocks().recovery_release_unreachable();
        if hooks.rebuild_segment_metadata {
            self.rebuild_segment_metadata(&mut stats);
        }
        self.finish_recovery(Some(max_provider_seq));
        Ok(stats)
    }

    /// `recover_from_power_loss()`: `recovery_mode::power_loss`. Validates the
    /// sync header chain of each segment, cuts what was not flushed (when the
    /// store syncs its commits), rebuilds the roots from the newest commit known
    /// (the roots file's record or a sync header's `sync_root_info`), then the
    /// control blocks and the reference counts.
    pub fn recover_from_power_loss(&mut self, hooks: &RecoveryHooks) -> Result<RecoveryStats> {
        self.require_recoverable()?;
        let mut stats = RecoveryStats::default();
        self.control_blocks().recovery_clear_all();
        let mut index = LocationIndex::new();
        let mut max_provider_seq = 0u32;
        // (root version, root index, root address)
        let mut recovered_roots: Vec<(u64, u32, u32)> = Vec::new();
        let flushed_only = hooks.truncate_unsynced_tails;
        for seg in self.segments_newest_first() {
            let s = self.segment(seg);
            if flushed_only {
                let (end, last_sync_pos) = self.scan_durable_prefix(seg, |_, sh| {
                    if let Some((ro, root, version)) = sh.root_info {
                        recovered_roots.push((version, ro, root));
                    }
                });
                if s.alloc_pos() != end {
                    s.set_alloc_pos(end);
                }
                if s.last_aheader_pos() != last_sync_pos {
                    s.set_last_aheader_pos(last_sync_pos);
                }
            }
            if s.provider_sequence() == 0 && s.alloc_pos() == 0 {
                continue;
            }
            max_provider_seq = max_provider_seq.max(s.provider_sequence());
            if !flushed_only {
                // every sync header of the footer's chain, from the last valid one
                let base = s.base();
                let mut pos = self.find_last_valid_sync(seg) as usize;
                let mut steps = 0;
                while pos > 0 && pos + 68 <= SEGMENT_END_POS as usize && steps < 1 << 20 {
                    steps += 1;
                    let header = self.segs_region().read::<AllocHeader>(base + pos);
                    if header.header_type() != HeaderType::SYNC_HEAD {
                        break;
                    }
                    let sh = self.read_sync_header(base, pos);
                    let _ = sh.size;
                    if let Some((ro, root, version)) = sh.root_info {
                        recovered_roots.push((version, ro, root));
                    }
                    if sh.prev_aheader_pos as usize >= pos {
                        break;
                    }
                    pos = sh.prev_aheader_pos as usize;
                }
            }
            self.scan_segment_objects(seg, s.alloc_pos(), &mut index)?;
        }
        self.control_blocks()
            .recovery_set_next_alloc_sequence(index.next_sequence());
        stats.passed_over = index.passed_over;

        // Rebuild the roots. The commits of a root are numbered; a commit writes
        // its number to the root's record and into its sync headers. For each
        // root the newest commit known wins: the roots file's, or a sync
        // header's when the file's record is older (the commit's data was flushed
        // and the file was not) or does not check out. The file cannot simply be
        // overridden by headers: a header disappears when its segment is
        // compacted and recycled, so the newest header that survives may belong
        // to an older commit than the file records.
        recovered_roots.sort_by_key(|r| core::cmp::Reverse(r.0));
        let roots = self.roots_region();
        let store_root = |ro: u32, root: PtrAddress, version: u64| {
            let at = ro as usize * 24;
            let packed = TreeId { root }.pack();
            roots.atomic_u64(at + 8).store(version, Relaxed);
            roots
                .atomic_u64(at + 16)
                .store(root_object_check(packed, version), Relaxed);
            roots.atomic_u64(at).store(packed, Relaxed);
        };
        let mut root_set = vec![false; ROOT_COUNT as usize];
        for &(version, ro, root) in &recovered_roots {
            if ro >= ROOT_COUNT || root_set[ro as usize] {
                continue;
            }
            let file_commit = self.root_version(ro)?.unwrap_or(0);
            if version <= file_commit {
                continue;
            }
            let root = PtrAddress(root);
            // The newest commit of this root may have cleared it. That is its
            // value: an older commit must not bring the root back.
            if root.is_null() {
                store_root(ro, NULL_PTR_ADDRESS, version);
                root_set[ro as usize] = true;
            } else if self.recovery_resolves(root) {
                store_root(ro, root, version);
                root_set[ro as usize] = true;
                stats.roots_from_sync_headers += 1;
            }
        }
        // Roots no surviving sync header names keep what the roots file says, if
        // that still names an object the segment scan found.
        for ro in 0..ROOT_COUNT {
            if root_set[ro as usize] {
                continue;
            }
            let root = self.get_root(ro)?;
            if root.is_null() || self.recovery_resolves(root) {
                continue;
            }
            if hooks.fail_on_unresolved {
                return Err(Error::Recovery(format!(
                    "root {ro} names an object that is not in any segment; nothing was freed"
                )));
            }
            store_root(ro, NULL_PTR_ADDRESS, 0);
        }

        self.recovery_walk(hooks, false, &mut stats)?;
        stats.freed = self.control_blocks().recovery_release_unreachable();
        if hooks.rebuild_segment_metadata {
            self.rebuild_segment_metadata(&mut stats);
        }
        self.finish_recovery(Some(max_provider_seq));
        Ok(stats)
    }

    /// A commit stores a root record's number, then its check word, then the
    /// tree (`root_object_record::exchange`). A writer that died between the
    /// first store and the last left a record whose check word does not match
    /// its tree and number: the tree is still the one of the commit before. The
    /// record is made whole again with that commit's number, so that the number
    /// a reader is told ([`crate::AllocatorSession::get_root_versioned`]) is the
    /// number of the commit that published the tree it gets, and the next
    /// commit's number follows it.
    ///
    /// (The C++ leaves the record as it is: its recoveries read a record that
    /// does not check out as "commit 0", and its next commit takes the number
    /// after the one stored, skipping one.)
    fn settle_interrupted_root_exchanges(&self) -> Result<()> {
        let roots = self.roots_region();
        for ro in 0..ROOT_COUNT {
            let r = self.root_record(ro)?;
            if root_object_check(r.tree, r.version) == r.check || r.version == 0 {
                continue;
            }
            let version = r.version - 1;
            let at = ro as usize * 24;
            roots.atomic_u64(at + 8).store(version, Relaxed);
            roots
                .atomic_u64(at + 16)
                .store(root_object_check(r.tree, version), Relaxed);
        }
        Ok(())
    }

    fn require_recoverable(&self) -> Result<()> {
        if self.read_only() {
            return Err(Error::InvalidArgument(
                "recovery writes: it needs a store opened for writing".into(),
            ));
        }
        if self.session_count() != 0 {
            return Err(Error::InvalidArgument(
                "recovery runs before any session exists".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_copy_of_an_address_wins() {
        let a = PtrAddress(70_000); // (beyond the first block of the index)
        let seg = |s: u64, off: u64| Location::from_absolute_address(s * SEGMENT_SIZE + off);
        let mut yes = |_: Location| true;
        let mut ix = LocationIndex::new();
        // segments are scanned newest first: the first copy seen is kept ...
        assert!(ix.should_store(a, 5, seg(9, 1024), &mut yes));
        // ... against a copy of the same allocation in an older segment,
        assert!(!ix.should_store(a, 5, seg(3, 4096), &mut yes));
        // and against an earlier copy in the same segment,
        assert!(!ix.should_store(a, 5, seg(9, 512), &mut yes));
        // but not against a later one in the same segment (a move within it)
        assert!(ix.should_store(a, 5, seg(9, 2048), &mut yes));
        // an older allocation of the address (a dead object) loses, wherever it is
        assert!(!ix.should_store(a, 4, seg(12, 0), &mut yes));
        // a newer allocation wins, also from an older segment
        assert!(ix.should_store(a, 6, seg(1, 0), &mut yes));
        assert_eq!(ix.next_sequence(), 7);
        // the sequence wraps at 2^32: just past the wrap is newer
        let mut ix = LocationIndex::new();
        let b = PtrAddress(1);
        assert!(ix.should_store(b, u32::MAX as u64, seg(2, 0), &mut yes));
        assert!(ix.should_store(b, 0, seg(1, 0), &mut yes));
        assert!(!ix.should_store(b, u32::MAX as u64 - 1, seg(5, 0), &mut yes));
        assert_eq!(ix.next_sequence(), 1);
        assert_eq!(LocationIndex::new().next_sequence(), 0);
    }

    #[test]
    fn a_copy_that_is_not_whole_is_passed_over_for_the_one_before_it() {
        let a = PtrAddress(7);
        let seg = |s: u64, off: u64| Location::from_absolute_address(s * SEGMENT_SIZE + off);
        // the copy in segment 9 is not whole, every other one is
        let mut asked = Vec::new();
        let mut whole = |at: Location| {
            asked.push(at);
            at.segment() != 9
        };
        let mut ix = LocationIndex::new();
        // the only copy so far: taken, and not asked about
        assert!(ix.should_store(a, 5, seg(9, 1024), &mut whole));
        // a copy of the same sequence in an older segment: the one held is asked
        // about, is not whole, and gives way
        assert!(ix.should_store(a, 5, seg(3, 4096), &mut whole));
        assert_eq!(ix.passed_over, 1);
        // the next one, older still, finds a whole copy held: nothing changes,
        // and nothing is asked again
        assert!(!ix.should_store(a, 5, seg(2, 0), &mut whole));
        assert_eq!(ix.passed_over, 1);
        drop(whole);
        assert_eq!(asked, vec![seg(9, 1024), seg(3, 4096)]);

        // later in the same segment: taken only when whole
        let mut ix = LocationIndex::new();
        let mut no = |_: Location| false;
        let mut yes = |_: Location| true;
        assert!(ix.should_store(a, 5, seg(4, 0), &mut no));
        assert!(!ix.should_store(a, 5, seg(4, 512), &mut no));
        assert_eq!(ix.passed_over, 1);
        assert!(ix.should_store(a, 5, seg(4, 1024), &mut yes));
        // neither whole: the one held stays (there is nothing better)
        let mut ix = LocationIndex::new();
        assert!(ix.should_store(a, 5, seg(9, 0), &mut no));
        assert!(!ix.should_store(a, 5, seg(3, 0), &mut no));
        assert_eq!(ix.passed_over, 0);
        // a newer sequence is another object: it wins without being asked about,
        // and what was known about the old copy is forgotten
        let mut ix = LocationIndex::new();
        assert!(ix.should_store(a, 5, seg(9, 0), &mut yes));
        assert!(!ix.should_store(a, 5, seg(3, 0), &mut yes));
        assert!(ix.should_store(a, 6, seg(8, 0), &mut no));
        assert!(!ix.should_store(a, 6, seg(2, 0), &mut no));
        assert!(ix.should_store(a, 6, seg(1, 0), &mut |at: Location| at.segment() == 1));
    }

    use crate::allocator::{DestroyContext, Object, ObjectTypeOps, OpenMode};
    use crate::allocator_session::AllocatorSession;
    use crate::config::{RuntimeConfig, SyncType};

    struct Plain;
    impl ObjectTypeOps for Plain {
        fn destroy(&self, _: Object<'_>, _: &mut DestroyContext<'_>) -> Result<()> {
            Ok(())
        }
        fn registered_types(&self) -> u128 {
            1 << 5
        }
        fn recovery_walk(&self, _: Object<'_>, _: &mut RecoveryContext<'_>) -> Result<()> {
            Ok(())
        }
    }

    /// A store with one object (root 0, every byte after its header `0xAB`)
    /// and room for a copy of it later in its own segment and in a newer one.
    /// Returns the store, the object's address and the offsets of the object,
    /// of the room in its segment and of the room in the newer segment.
    fn store_with_room(name: &str) -> (std::path::PathBuf, Allocator, PtrAddress, [usize; 3]) {
        const SIZE: usize = 4096;
        let dir = std::env::temp_dir().join(format!("sal-torn-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let alloc = Allocator::open_read_write(
            &dir,
            RuntimeConfig::default(),
            OpenMode::CreateNew,
            Box::new(Plain),
        )
        .unwrap();
        let (live, offsets) = {
            let mut ses = AllocatorSession::new(&alloc).unwrap();
            let offset_of = |ses: &AllocatorSession, a: PtrAddress| {
                ses.resolve(a).unwrap().bytes().as_ptr() as usize - alloc.segs_region().ptr() as usize
            };
            let fill = |b: u8| move |bytes: &mut [u8], _: crate::allocator::Reader<'_>| {
                bytes[AllocHeader::SIZE..].fill(b)
            };
            let live = ses.alloc(HeaderType(5), SIZE, &[], fill(0xAB)).unwrap();
            let (_, writer) = ses.start_transaction(0).unwrap();
            ses.transaction_commit(writer, live, SyncType::None).unwrap();
            let same = ses.alloc(HeaderType(5), SIZE, &[], fill(0x77)).unwrap();
            let mut other = AllocatorSession::new(&alloc).unwrap();
            let newer = other.alloc(HeaderType(5), SIZE, &[], fill(0x77)).unwrap();
            let offsets = [
                offset_of(&ses, live),
                offset_of(&ses, same),
                offset_of(&other, newer),
            ];
            ses.sync(SyncType::None, &[]).unwrap();
            other.sync(SyncType::None, &[]).unwrap();
            ses.finish().unwrap();
            other.finish().unwrap();
            (live, offsets)
        };
        let seg_of = |o: usize| o / SEGMENT_SIZE as usize;
        assert_eq!(seg_of(offsets[0]), seg_of(offsets[1]));
        assert!(offsets[1] > offsets[0]);
        assert_ne!(seg_of(offsets[0]), seg_of(offsets[2]));
        assert!(
            alloc.segment(seg_of(offsets[2]) as u32).provider_sequence()
                > alloc.segment(seg_of(offsets[0]) as u32).provider_sequence(),
            "the second session's segment is the newer one"
        );
        (dir, alloc, live, offsets)
    }
    /// What a copy of the object at `src` looks like at `dst` when the process
    /// died after the header was written and the position advanced: the header
    /// (no checksum), and `body` behind it.
    fn plant(alloc: &Allocator, src: usize, dst: usize, body: impl FnOnce(&mut [u8], &[u8])) {
        const SIZE: usize = 4096;
        let segs = alloc.segs_region();
        // SAFETY: both ranges are objects of this test's store; nothing else
        // reads or writes the store (no session is open).
        let (from, to) = unsafe { (segs.slice(src, SIZE), segs.slice_mut(dst, SIZE)) };
        to[..AllocHeader::SIZE].copy_from_slice(&from[..AllocHeader::SIZE]);
        to[0] = 0;
        to[1] = 0;
        body(&mut to[AllocHeader::SIZE..], &from[AllocHeader::SIZE..]);
    }
    fn root_bytes_after_recover(alloc: &mut Allocator, power_loss: bool) -> (Vec<u8>, RecoveryStats) {
        let hooks = RecoveryHooks::default();
        let stats = if power_loss {
            alloc.recover_from_power_loss(&hooks).unwrap()
        } else {
            alloc.recover(&hooks).unwrap()
        };
        let ses = AllocatorSession::new(alloc).unwrap();
        let root = ses.get_root(0).unwrap();
        let bytes = ses.resolve(root).unwrap().bytes()[AllocHeader::SIZE..].to_vec();
        drop(ses);
        (bytes, stats)
    }

    /// A header with a live object's address and sequence in front of bytes
    /// that are not the object, where a rebuild from the segments prefers it
    /// (later in the object's segment, or in a newer one): what a compactor or
    /// a writer that advanced the allocation position before it copied leaves
    /// when it dies. Stores like that exist (the C++ before its fix); recovery
    /// takes the object.
    #[test]
    fn recovery_passes_over_a_planted_copy_that_is_not_whole() {
        for (case, power_loss) in [(1usize, false), (2, false), (2, true)] {
            let (dir, mut alloc, _, at) = store_with_room(&format!("blank-{case}-{power_loss}"));
            plant(&alloc, at[0], at[case], |body, _| body.fill(0));
            let (bytes, stats) = root_bytes_after_recover(&mut alloc, power_loss);
            assert!(bytes.iter().all(|b| *b == 0xAB), "case {case} {power_loss}");
            assert_eq!(stats.passed_over, 1, "case {case} {power_loss}");
            // a copy that IS whole there is the newer one, as it always was
            plant(&alloc, at[0], at[case], |body, _| body.fill(0xCD));
            let (bytes, stats) = root_bytes_after_recover(&mut alloc, power_loss);
            assert!(bytes.iter().all(|b| *b == 0xCD), "case {case} {power_loss}");
            assert_eq!(stats.passed_over, 0);
            alloc.close().unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn recovery_passes_over_a_copy_whose_checksum_does_not_match() {
        let (dir, mut alloc, _, at) = store_with_room("checksum");
        // a copy made by copying the whole object, header first, from a source
        // that carried a checksum, and cut short
        plant(&alloc, at[0], at[2], |body, src| body.copy_from_slice(src));
        {
            // SAFETY: as in `plant`
            let copy = unsafe { alloc.segs_region().slice_mut(at[2], 4096) };
            let sum = alloc_header::calculate_checksum(copy);
            copy[..2].copy_from_slice(&sum.to_le_bytes());
            assert_ne!(sum, 0);
        }
        let (bytes, stats) = root_bytes_after_recover(&mut alloc, false);
        assert!(bytes.iter().all(|b| *b == 0xAB));
        assert_eq!((stats.passed_over, stats.verified), (0, 1)); // whole, and checked
        {
            let copy = unsafe { alloc.segs_region().slice_mut(at[2], 4096) };
            copy[2048..].fill(0);
        }
        let (bytes, stats) = root_bytes_after_recover(&mut alloc, false);
        assert!(bytes.iter().all(|b| *b == 0xAB));
        assert_eq!(stats.passed_over, 1);
        alloc.close().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What recovery cannot tell from a whole object: no checksum, and bytes
    /// behind the header that are not all zero (part of the content, or what
    /// the place held before). It is taken, as before; the compactors and the
    /// writers of both implementations no longer leave one.
    #[test]
    fn a_torn_copy_with_no_checksum_and_other_bytes_is_not_detected() {
        let (dir, mut alloc, _, at) = store_with_room("stale");
        plant(&alloc, at[0], at[2], |body, src| {
            body.copy_from_slice(src);
            body[1000..].fill(0)
        });
        let (bytes, stats) = root_bytes_after_recover(&mut alloc, false);
        assert!(bytes[..1000].iter().all(|b| *b == 0xAB));
        assert!(bytes[1000..].iter().all(|b| *b == 0));
        assert_eq!(stats.passed_over, 0);
        alloc.close().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── sync headers at the end of a segment, and mid-page (gofractally/psitri#52) ──
    // The C++ has the same cases: libraries/sal/test/sync_end_tests.cpp.
    const SEG: u32 = SEGMENT_SIZE as u32;
    fn end_config() -> RuntimeConfig {
        end_config_with(false)
    }
    fn end_config_with(protect: bool) -> RuntimeConfig {
        RuntimeConfig {
            write_protect_on_commit: protect as u8,
            max_pinned_cache_size_mb: 0,
            enable_read_cache: 0,
            compact_pinned_unused_threshold_mb: 255,
            compact_unpinned_unused_threshold_mb: 255,
            checksum_on_commit: 1, // every header carries its checksum
            ..RuntimeConfig::default()
        }
    }
    fn end_store(name: &str) -> (std::path::PathBuf, Allocator) {
        end_store_with(name, false)
    }
    fn end_store_with(name: &str, protect: bool) -> (std::path::PathBuf, Allocator) {
        let dir = std::env::temp_dir().join(format!("sal-sync-end-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let alloc = Allocator::open_read_write(
            &dir,
            end_config_with(protect),
            OpenMode::CreateNew,
            Box::new(Plain),
        )
        .unwrap();
        (dir, alloc)
    }
    fn place(alloc: &Allocator, ses: &AllocatorSession, a: PtrAddress) -> (u32, u32) {
        let at = ses.resolve(a).unwrap().bytes().as_ptr() as usize - alloc.segs_region().ptr() as usize;
        ((at / SEGMENT_SIZE as usize) as u32, (at % SEGMENT_SIZE as usize) as u32)
    }
    fn filled(b: u8) -> impl FnOnce(&mut [u8], crate::allocator::Reader<'_>) {
        move |bytes, _| bytes[AllocHeader::SIZE..].fill(b)
    }
    fn whole(ses: &AllocatorSession, a: PtrAddress, b: u8) -> bool {
        ses.resolve(a).unwrap().bytes()[AllocHeader::SIZE..].iter().all(|x| *x == b)
    }

    /// The last 8 grain positions a writer can leave its segment at, for every
    /// pair of flush level and protection (and for protection that comes on at
    /// the tail: the writer's commit unprotected, the ones that follow of the
    /// protecting level `Mprotect`); then commits that write nothing (root
    /// information only), and a rollover. Whatever the
    /// position: no header reaches the footer, the chain of headers with their
    /// checksums is whole to the segment's end, and the freed count of the
    /// emptied segment is exactly what a segment with nothing live has.
    #[test]
    fn sync_headers_in_the_last_grains_of_a_segment_stay_out_of_its_footer() {
        for st in [SyncType::None, SyncType::MsyncSync, SyncType::Fsync] {
          // 0: protection off; 1: on; 2: on at the tail
          for protect in 0..3u32 {
            for back in 0..8u32 {
                for empty_commits in [true, false] {
                    let what = format!("flush {st:?}, protection {protect}, {} before the end, empty commits {empty_commits}", 256 + back * 128);
                    let (dir, alloc) =
                        end_store_with(&format!("{st:?}-{protect}-{back}-{empty_commits}"), protect == 1);
                    // (this port has no set_runtime_config: protection comes on
                    // at the tail through the level that protects by itself)
                    let tail = if protect == 2 { SyncType::Mprotect } else { st };
                    {
                        let mut ses = AllocatorSession::new(&alloc).unwrap();
                        // one object up to the position
                        let stop = SEG - 256 - back * 128;
                        let big = ses.alloc(HeaderType(5), stop as usize, &[], filled(0xB1)).unwrap();
                        let (seg, at) = place(&alloc, &ses, big);
                        assert_eq!(at, 0);
                        let (_, writer) = ses.start_transaction(0).unwrap();
                        ses.transaction_commit(writer, big, st).unwrap();
                        if empty_commits {
                            for _ in 0..3 {
                                // a commit that writes nothing: root information only
                                let (_, writer) = ses.start_transaction(0).unwrap();
                                ses.transaction_commit(writer, big, tail).unwrap();
                            }
                        }
                        let small = ses.alloc(HeaderType(5), 128, &[], filled(7)).unwrap();
                        ses.sync(tail, &[]).unwrap();
                        ses.next_allocation_segment();
                        let next = ses.alloc(HeaderType(5), 128, &[], filled(8)).unwrap();
                        assert_ne!(place(&alloc, &ses, next).0, seg, "{what}");
                        ses.sync(tail, &[]).unwrap();

                        // the footer is what the writer left
                        let s = alloc.segment(seg);
                        assert!(s.is_finalized(), "{what}");
                        assert!(s.is_read_only(), "{what}");
                        let pos = s.alloc_pos();
                        assert!(pos > stop && pos as u64 <= SEGMENT_END_POS, "{what}: {pos}");
                        // every header continues the chain and its checksum
                        // matches, to the segment's end
                        let mut headers = 0;
                        let (end, last) = alloc.scan_durable_prefix(seg, |_, _| headers += 1);
                        assert_eq!(end, pos, "{what}");
                        assert_eq!(last, s.last_aheader_pos(), "{what}");
                        assert!(headers >= 1, "{what}");
                        // the objects are whole
                        assert!(whole(&ses, big, 0xB1), "{what}");
                        assert!(whole(&ses, small, 7), "{what}");
                        // with nothing live the freed count is exactly SEG - 64
                        let small_there = place(&alloc, &ses, small).0 == seg;
                        let (_, writer) = ses.start_transaction(0).unwrap();
                        ses.transaction_commit(writer, NULL_PTR_ADDRESS, SyncType::None).unwrap();
                        // (every reference to it given back: the allocation's and
                        // what the commits of the same object left)
                        while ses.ref_count(big) > 0 {
                            ses.release(big).unwrap();
                        }
                        if small_there {
                            ses.release(small).unwrap();
                        }
                        assert_eq!(alloc.meta_freed(seg).load(Relaxed) as u64, SEGMENT_END_POS, "{what}");
                        ses.finish().unwrap();
                    }
                    alloc.close().unwrap();
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
          }
        }
    }

    /// Protection that comes on exactly where the segment closes: an
    /// unprotected sync leaves the position 256 bytes before the end, the
    /// segment open; then a commit that writes nothing, of the protecting
    /// level. Its header is the closing one (192 bytes, to the usable end), and
    /// the last page is protected from its start, with the committed data in it.
    #[test]
    fn a_protected_commit_that_writes_nothing_closes_a_segment_left_open_by_unprotected_ones() {
        let (dir, alloc) = end_store("tail-protect");
        {
            let mut ses = AllocatorSession::new(&alloc).unwrap();
            let big = ses.alloc(HeaderType(5), (SEG - 384) as usize, &[], filled(1)).unwrap();
            let seg = place(&alloc, &ses, big).0;
            let (_, writer) = ses.start_transaction(0).unwrap();
            ses.transaction_commit(writer, big, SyncType::None).unwrap();
            let s = alloc.segment(seg);
            assert_eq!(s.alloc_pos(), SEG - 256);
            assert!(!s.is_finalized());
            let (_, writer) = ses.start_transaction(0).unwrap();
            ses.transaction_commit(writer, big, SyncType::Mprotect).unwrap();
            assert_eq!(s.alloc_pos() as u64, SEGMENT_END_POS);
            assert!(s.is_finalized() && s.is_read_only());
            let mut headers = 0;
            let (end, _) = alloc.scan_durable_prefix(seg, |_, _| headers += 1);
            assert_eq!(end as u64, SEGMENT_END_POS);
            assert_eq!(headers, 2);
            assert!(whole(&ses, big, 1));
            // the writer goes on, in a new segment
            let next = ses.alloc(HeaderType(5), 128, &[], filled(2)).unwrap();
            assert_ne!(place(&alloc, &ses, next).0, seg);
            ses.sync(SyncType::None, &[]).unwrap();
            ses.finish().unwrap();
        }
        alloc.close().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A commit that writes nothing after its segment was closed writes no
    /// sync header (there is no segment to write it to until the next
    /// allocation): its root information is in the roots file alone.
    /// Power-loss recovery takes the roots file's record when no sync header
    /// is newer and the record's object is there, so the commit survives.
    #[test]
    fn a_commit_that_writes_nothing_after_its_segment_closed_is_recovered_from_the_roots_file() {
        let (dir, alloc) = end_store("closed-roots");
        let image = dir.with_extension("image");
        {
            let mut ses = AllocatorSession::new(&alloc).unwrap();
            let big = ses.alloc(HeaderType(5), (SEG - 384) as usize, &[], filled(0x77)).unwrap();
            let seg = place(&alloc, &ses, big).0;
            ses.retain(big).unwrap();
            ses.retain(big).unwrap();
            let (_, writer) = ses.start_transaction(0).unwrap();
            ses.transaction_commit(writer, big, SyncType::None).unwrap();
            assert_eq!(alloc.segment(seg).alloc_pos(), SEG - 256);
            // root 1: nothing new; this commit's header closes the segment
            let (_, writer) = ses.start_transaction(1).unwrap();
            ses.transaction_commit(writer, big, SyncType::None).unwrap();
            assert!(alloc.segment(seg).is_finalized());
            let syncs = alloc.health().syncs;
            // root 2: nothing new, and no open segment: no header is written
            let (_, writer) = ses.start_transaction(2).unwrap();
            ses.transaction_commit(writer, big, SyncType::None).unwrap();
            assert_eq!(alloc.health().syncs, syncs);
            ses.finish().unwrap();
        }
        copy_tree(&dir, &image);
        {
            let mut a =
                Allocator::open_read_write(&image, end_config(), OpenMode::OpenExisting, Box::new(Plain))
                    .unwrap();
            let hooks = RecoveryHooks {
                truncate_unsynced_tails: true,
                ..RecoveryHooks::default()
            };
            a.recover_from_power_loss(&hooks).unwrap();
            {
                let ses = AllocatorSession::new(&a).unwrap();
                for root in 0..3 {
                    let address = a.get_root(root).unwrap();
                    assert!(!address.is_null(), "root {root}");
                    assert!(whole(&ses, address, 0x77), "root {root}");
                }
            }
            a.close().unwrap();
        }
        alloc.close().unwrap();
        for p in [&dir, &image] {
            let _ = std::fs::remove_dir_all(p);
        }
    }

    /// The state the fault needed: under `SyncType::None` the writer stops 384
    /// bytes before the end, its commit's header takes the grain there and
    /// leaves the position 256 before the end with the segment open; then a
    /// commit that writes nothing.
    #[test]
    fn a_commit_that_writes_nothing_at_the_last_header_position_closes_the_segment() {
        let (dir, alloc) = end_store("closing");
        {
            let mut ses = AllocatorSession::new(&alloc).unwrap();
            let big = ses.alloc(HeaderType(5), (SEG - 384) as usize, &[], filled(1)).unwrap();
            let seg = place(&alloc, &ses, big).0;
            let (_, writer) = ses.start_transaction(0).unwrap();
            ses.transaction_commit(writer, big, SyncType::None).unwrap();
            let s = alloc.segment(seg);
            assert_eq!(s.alloc_pos(), SEG - 256);
            assert!(!s.is_finalized());
            assert!(!ses.can_modify(big));

            let syncs = alloc.health().syncs;
            let (_, writer) = ses.start_transaction(0).unwrap();
            ses.transaction_commit(writer, big, SyncType::None).unwrap();
            // not a marker of one grain (the header after it would have had 64
            // bytes): the closing header, to the end of the usable space
            assert_eq!(s.alloc_pos() as u64, SEGMENT_END_POS);
            assert!(s.is_finalized() && s.is_read_only());
            assert_eq!(alloc.health().syncs, syncs + 1);
            // further commits that write nothing find the segment closed
            let (_, writer) = ses.start_transaction(0).unwrap();
            ses.transaction_commit(writer, big, SyncType::None).unwrap();
            assert_eq!(s.alloc_pos() as u64, SEGMENT_END_POS);

            // one position earlier there is room for a marker and the header after it
            let other = ses.alloc(HeaderType(5), (SEG - 512) as usize, &[], filled(2)).unwrap();
            let seg2 = place(&alloc, &ses, other).0;
            assert_ne!(seg2, seg);
            let s2 = alloc.segment(seg2);
            ses.sync(SyncType::None, &[]).unwrap();
            assert_eq!(s2.alloc_pos(), SEG - 384);
            let (_, writer) = ses.start_transaction(0).unwrap();
            ses.transaction_commit(writer, big, SyncType::None).unwrap();
            assert_eq!(s2.alloc_pos(), SEG - 256); // the marker
            assert!(!s2.is_finalized());
            ses.sync(SyncType::None, &[]).unwrap(); // (the marker is new: the closing header)
            assert_eq!(s2.alloc_pos() as u64, SEGMENT_END_POS);
            assert!(s2.is_finalized());
            for seg in [seg, seg2] {
                let (end, _) = alloc.scan_durable_prefix(seg, |_, _| {});
                assert_eq!(end as u64, SEGMENT_END_POS);
            }
            assert!(whole(&ses, big, 1) && whole(&ses, other, 2));
            ses.finish().unwrap();
        }
        alloc.close().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                copy_tree(&entry.path(), &to.join(entry.file_name()));
            } else {
                std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
        }
    }
    /// Power-loss recovery over commits whose sync headers lie mid-page. It
    /// walks each segment forward from its start and accepts a header only if
    /// it continues the chain and, where the header carries a checksum, the
    /// checksum of what it covers matches. What follows the last header it
    /// accepts is not taken.
    #[test]
    fn power_loss_recovery_over_sync_headers_that_lie_mid_page() {
        // (commits that are not flushed, and commits that are flushed and not
        // protected: both leave their headers mid-page)
        for st in [SyncType::None, SyncType::MsyncSync] {
            power_loss_over_mid_page_headers(st);
        }
    }
    fn power_loss_over_mid_page_headers(st: SyncType) {
        const COMMITS: usize = 10;
        let (dir, alloc) = end_store(&format!("power-loss-{st:?}"));
        let image = dir.with_extension("image");
        let roots_after = |i: usize| dir.with_extension(format!("roots{i}"));
        let mut start_of = [0u32; COMMITS + 1];
        let mut seg = 0;
        {
            let mut ses = AllocatorSession::new(&alloc).unwrap();
            for i in 1..=COMMITS {
                let a = ses.alloc(HeaderType(5), 256, &[], filled(i as u8)).unwrap();
                (seg, start_of[i]) = place(&alloc, &ses, a);
                let (_, writer) = ses.start_transaction(0).unwrap();
                ses.transaction_commit(writer, a, st).unwrap();
                // (a commit's data is flushed before its root record: a store
                // that lost the tail of commit i + 1 has the roots file of
                // commit i or older)
                if i == 5 || i == COMMITS - 1 {
                    std::fs::copy(dir.join("roots"), roots_after(i)).unwrap();
                }
            }
            // the commits lie a few hundred bytes apart: mid-page
            assert!(start_of[COMMITS] - start_of[1] < 16 * 1024);
            assert!(start_of[2] - start_of[1] < 1024);
            ses.finish().unwrap();
        }
        // the store as a power loss right now leaves it; then damaged
        let make_image = |roots: Option<usize>, damage: &[(u32, usize, u8)]| {
            let _ = std::fs::remove_dir_all(&image);
            std::fs::create_dir_all(&image).unwrap();
            copy_tree(&dir, &image);
            if let Some(i) = roots {
                std::fs::copy(roots_after(i), image.join("roots")).unwrap();
            }
            use std::os::unix::fs::FileExt;
            let segs = std::fs::OpenOptions::new().write(true).open(image.join("segs")).unwrap();
            for &(pos, len, byte) in damage {
                segs.write_all_at(&vec![byte; len], seg as u64 * SEGMENT_SIZE + pos as u64)
                    .unwrap();
            }
        };
        // What root 0 holds after a power-loss recovery of the image: the byte
        // its object is filled with (0: no root), and whether the object is whole.
        let root_after = || -> (u8, bool) {
            let mut a =
                Allocator::open_read_write(&image, end_config(), OpenMode::OpenExisting, Box::new(Plain))
                    .unwrap();
            let hooks = RecoveryHooks {
                truncate_unsynced_tails: true, // only what the sync headers vouch for
                ..RecoveryHooks::default()
            };
            a.recover_from_power_loss(&hooks).unwrap();
            let root = a.get_root(0).unwrap();
            let out = if root.is_null() {
                (0, false)
            } else {
                let ses = AllocatorSession::new(&a).unwrap();
                let bytes = ses.resolve(root).unwrap().bytes()[AllocHeader::SIZE..].to_vec();
                (bytes[0], bytes.iter().all(|b| *b == bytes[0]))
            };
            a.close().unwrap();
            out
        };
        let last = start_of[COMMITS];
        // nothing torn: the newest commit
        make_image(None, &[]);
        assert_eq!(root_after(), (COMMITS as u8, true));
        // the last commit's sync header never reached the disk
        make_image(Some(COMMITS - 1), &[(last + 256, 128, 0)]);
        assert_eq!(root_after(), (COMMITS as u8 - 1, true));
        // the last commit's object is torn: its header's checksum does not match
        make_image(Some(COMMITS - 1), &[(last + 128, 128, 0)]);
        assert_eq!(root_after(), (COMMITS as u8 - 1, true));
        // a header in the middle is torn: nothing behind it is taken
        make_image(Some(5), &[(start_of[6] + 256 + 16, 8, 0xFF)]);
        assert_eq!(root_after(), (5, true));
        // a roots file that is ahead of what the segments hold: the root does
        // not come back as a torn object
        make_image(None, &[(last + 128, 128, 0)]);
        let (byte, intact) = root_after();
        assert_ne!(byte, COMMITS as u8);
        assert!(byte == 0 || intact);

        alloc.close().unwrap();
        for p in [&dir, &image] {
            let _ = std::fs::remove_dir_all(p);
        }
        let _ = std::fs::remove_file(roots_after(5));
        let _ = std::fs::remove_file(roots_after(COMMITS - 1));
    }

    /// A store that flushes its commits, with one root flushed and another
    /// only ever committed with `SyncType::None` (a node that flushes the
    /// commit of its chain and nothing else), after a power loss. The C++ twin
    /// is `sync_end_tests.cpp`, "power loss with one root flushed and another
    /// only ever committed with none".
    ///
    /// One session:
    ///
    /// ```text
    /// root 1 = 11, none
    /// root 0 = a1, fsync      (the roots file is copied here)
    /// root 1 = 12, none
    /// root 1 = 13, none
    /// ```
    ///
    /// then a copy of the store, recovered as after a power loss with only
    /// what the sync headers vouch for, as the engine does for a store opened
    /// with a flushing sync mode:
    ///
    /// * nothing lost: both roots at their newest commit;
    /// * the bytes from the object of `12` on lost, the roots file the copy
    ///   taken at the flushed commit: root 1 is at `11`;
    /// * the same bytes lost and the roots file as it is (it names `13`):
    ///   what the operating system leaves when it has written the roots page
    ///   back and not yet the data pages. Recovery that tolerates a root with
    ///   nothing behind it gives root 1 back EMPTY (not at `11`: an older
    ///   record does not override a newer one). Recovery that does not
    ///   tolerate it, which is the engine's setting, REFUSES THE STORE.
    ///
    /// The last line is recorded here as what happens, not as what should:
    /// the truncation was written for stores where every commit flushes.
    /// What should happen, and the rest of the power-loss work it belongs to
    /// (durable roots named at open, a compacted segment held until a flush),
    /// is gofractally/psibase#2432: deferred, not built.
    #[test]
    fn power_loss_with_one_root_flushed_and_another_only_ever_committed_with_none() {
        let (dir, alloc) = end_store("mixed-sync");
        let image = dir.with_extension("image");
        let roots_at_flush = dir.with_extension("roots-at-flush");
        let seg;
        let (start_12, start_13);
        {
            let mut ses = AllocatorSession::new(&alloc).unwrap();
            let mut commit = |root: u32, byte: u8, st: SyncType| -> (u32, u32) {
                let a = ses.alloc(HeaderType(5), 256, &[], filled(byte)).unwrap();
                let at = place(&alloc, &ses, a);
                let (_, writer) = ses.start_transaction(root).unwrap();
                ses.transaction_commit(writer, a, st).unwrap();
                at
            };
            let (s11, _) = commit(1, 0x11, SyncType::None);
            let (sa1, _) = commit(0, 0xA1, SyncType::Fsync);
            std::fs::copy(dir.join("roots"), &roots_at_flush).unwrap();
            let (s12, p12) = commit(1, 0x12, SyncType::None);
            let (s13, p13) = commit(1, 0x13, SyncType::None);
            assert!(s11 == sa1 && sa1 == s12 && s12 == s13, "one segment");
            assert!(p13 > p12);
            seg = s12;
            (start_12, start_13) = (p12, p13);
            ses.finish().unwrap();
        }
        let make_image = |roots_of_the_flush: bool, lose_the_tail: bool| {
            let _ = std::fs::remove_dir_all(&image);
            copy_tree(&dir, &image);
            if roots_of_the_flush {
                std::fs::copy(&roots_at_flush, image.join("roots")).unwrap();
            }
            if lose_the_tail {
                use std::os::unix::fs::FileExt;
                let segs = std::fs::OpenOptions::new().write(true).open(image.join("segs")).unwrap();
                // from the object of 12 to well past the header of 13's commit
                let len = (start_13 - start_12) as usize + 4096;
                segs.write_all_at(&vec![0; len], seg as u64 * SEGMENT_SIZE + start_12 as u64)
                    .unwrap();
            }
        };
        // What roots 0 and 1 hold after the recovery (the byte each object is
        // filled with; 0: no root), or the recovery's refusal.
        let roots_after = |strict: bool| -> std::result::Result<(u8, u8), String> {
            let mut a =
                Allocator::open_read_write(&image, end_config(), OpenMode::OpenExisting, Box::new(Plain))
                    .unwrap();
            let hooks = RecoveryHooks {
                truncate_unsynced_tails: true,
                fail_on_unresolved: strict,
                ..RecoveryHooks::default()
            };
            let out = match a.recover_from_power_loss(&hooks) {
                Err(e) => Err(e.to_string()),
                Ok(_) => {
                    let ses = AllocatorSession::new(&a).unwrap();
                    let byte = |root: u32| {
                        let at = ses.get_root(root).unwrap();
                        if at.is_null() {
                            return 0;
                        }
                        let bytes = &ses.resolve(at).unwrap().bytes()[AllocHeader::SIZE..];
                        assert!(bytes.iter().all(|b| *b == bytes[0]), "root {root} is whole");
                        bytes[0]
                    };
                    let out = (byte(0), byte(1));
                    drop(ses);
                    Ok(out)
                }
            };
            let _ = a.close();
            out
        };
        for strict in [false, true] {
            // nothing lost
            make_image(false, false);
            assert_eq!(roots_after(strict), Ok((0xA1, 0x13)), "nothing lost, strict {strict}");
            // the tail lost, the roots file of the flushed commit
            make_image(true, true);
            assert_eq!(roots_after(strict), Ok((0xA1, 0x11)), "older roots file, strict {strict}");
        }
        // the tail lost, the roots file ahead of it
        make_image(false, true);
        assert_eq!(roots_after(false), Ok((0xA1, 0)));
        make_image(false, true);
        let refused = roots_after(true).expect_err("KNOWN: the engine's setting refuses this store");
        assert!(refused.contains("root 1 names an object that is not in any segment"), "{refused}");

        alloc.close().unwrap();
        for p in [&dir, &image] {
            let _ = std::fs::remove_dir_all(p);
        }
        let _ = std::fs::remove_file(&roots_at_flush);
    }
}
