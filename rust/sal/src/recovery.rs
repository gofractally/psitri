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
use crate::mapped_memory::segment::{os_page_size, SEGMENT_END_POS};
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
}

/// `recovery_location_index`: which copy of an address the segment scan keeps.
struct LocationIndex {
    seen: Vec<u64>,
    sequence: Vec<u64>,
    location: Vec<u64>,
    newest_sequence: u64,
    any_sequence: bool,
}
impl LocationIndex {
    fn new() -> Self {
        LocationIndex {
            seen: Vec::new(),
            sequence: Vec::new(),
            location: Vec::new(),
            newest_sequence: 0,
            any_sequence: false,
        }
    }
    fn sequence_newer(candidate: u64, current: u64) -> bool {
        // the field holds the 32-bit allocation sequence, which wraps: compared
        // in a signed window
        candidate != current && (candidate as u32).wrapping_sub(current as u32) as i32 > 0
    }
    /// Whether the copy at `new_loc` (cachelines) with `sequence` is the one to
    /// keep for `addr`: the newest sequence wins; among copies of one sequence,
    /// the first segment scanned (segments are scanned newest first), and within
    /// a segment the later one.
    fn should_store(&mut self, addr: PtrAddress, sequence: u64, new_loc: Location) -> bool {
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
            return true;
        }
        if sequence != current {
            return false;
        }
        let current_loc = Location::from_cacheline(self.location[index]);
        if new_loc.segment() != current_loc.segment()
            || new_loc.segment_offset() <= current_loc.segment_offset()
        {
            return false;
        }
        self.location[index] = new_loc.cacheline();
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
                if self.control_blocks().recovery_get_or_alloc(addr)?
                    && index.should_store(addr, header.sequence(), loc)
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
        for q in [p::READY_PINNED, p::READY_UNPINNED] {
            h.atomic_u64(q + p::POLY_CONSUMER).store(0, Relaxed);
            h.atomic_u64(q + p::POLY_PRODUCER).store(0, Relaxed);
            h.atomic_u64(q + p::POLY_BITMAP).store(0, Relaxed);
        }
        let q = self.read_lock_queue();
        q.reset_recycled_segments();
        q.reset_all_session_locks();

        let segs = self.segs_region();
        let pages_per_segment = (SEGMENT_SIZE as usize / os_page_size()) as u16;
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
                if s.first_writable_page() != 0 {
                    s.set_first_writable_page(0);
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
            if s.first_writable_page() != pages_per_segment {
                s.set_first_writable_page(pages_per_segment);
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
        let mut ix = LocationIndex::new();
        // segments are scanned newest first: the first copy seen is kept ...
        assert!(ix.should_store(a, 5, seg(9, 1024)));
        // ... against a copy of the same allocation in an older segment,
        assert!(!ix.should_store(a, 5, seg(3, 4096)));
        // and against an earlier copy in the same segment,
        assert!(!ix.should_store(a, 5, seg(9, 512)));
        // but not against a later one in the same segment (a move within it)
        assert!(ix.should_store(a, 5, seg(9, 2048)));
        // an older allocation of the address (a dead object) loses, wherever it is
        assert!(!ix.should_store(a, 4, seg(12, 0)));
        // a newer allocation wins, also from an older segment
        assert!(ix.should_store(a, 6, seg(1, 0)));
        assert_eq!(ix.next_sequence(), 7);
        // the sequence wraps at 2^32: just past the wrap is newer
        let mut ix = LocationIndex::new();
        let b = PtrAddress(1);
        assert!(ix.should_store(b, u32::MAX as u64, seg(2, 0)));
        assert!(ix.should_store(b, 0, seg(1, 0)));
        assert!(!ix.should_store(b, u32::MAX as u64 - 1, seg(5, 0)));
        assert_eq!(ix.next_sequence(), 1);
        assert_eq!(LocationIndex::new().next_sequence(), 0);
    }
}
