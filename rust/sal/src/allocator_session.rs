//! `sal/allocator_session.hpp`, `allocator_session_impl.hpp` and
//! `src/allocator_session.cpp`: the writer's handle on a store. A session owns
//! the segment it allocates into, allocates objects and control blocks, counts
//! references, admits writes against the store's limits, and syncs.
//!
//! # One session, one thread
//!
//! The C++ runs up to 64 sessions on as many threads. This step of the port has
//! one: the session holds the [`Allocator`] mutably for as long as it lives. That
//! is what makes handing out object bytes sound without a reader lock:
//!
//! * a read ([`AllocatorSession::resolve`]) borrows the session shared, so every
//!   slice it gave is gone before the next write;
//! * a write hands its closure the bytes of exactly one object, mutably, and a
//!   reader (`&Allocator`) for every other object. That reader refuses the
//!   object being changed.
//!
//! The words other threads and the compactor will later share are atomics all the
//! same, at the addresses and with the bit layouts of the C++: control blocks,
//! segment metadata, the footers' `_alloc_pos` and `_first_writable_page`, the
//! session's read-lock word (taken around a release cascade, as in C++).
//!
//! # What may be modified in place
//!
//! `can_modify`: an object in a segment this session owns, at or after the
//! segment's `_first_writable_page`. A commit syncs, and a sync moves that page
//! past everything written; so after a commit a unique object is no longer
//! modifiable where it is, and [`AllocatorSession::modify`] first moves it to the
//! active segment under the same address (`copy_on_write`).

use crate::alloc_header::{AllocHeader, HeaderType, SyncRootInfo};
use crate::allocator::{
    destroy_context, now_msec, now_usec, Allocator, Object, COMPACTOR_RESERVE_SEGMENTS,
    METADATA_SLOTS_PER_WRITE, RESERVE_SEGMENTS, ROOT_COUNT,
};
use crate::config::{SyncType, CACHELINE_SIZE, SEGMENT_SIZE};
use crate::control_block::{ControlBlock, ControlBlockData, RefError};
use crate::error::{Error, Result};
use crate::location::Location;
use crate::mapped_memory::segment::{os_page_size, SEGMENT_END_POS, SEGMENT_FOOTER_SIZE};
use crate::numbers::{PtrAddress, TreeId, NULL_PTR_ADDRESS};
use core::sync::atomic::Ordering::{Relaxed, Release};

const SEG: u32 = SEGMENT_SIZE as u32;
const GRAIN: u32 = CACHELINE_SIZE;

/// `allocator_session::fresh_allocation_capacity`: what an empty segment can hold
/// (less its footer and the terminal marker's grain). Also the largest object.
pub const FRESH_ALLOCATION_CAPACITY: u32 =
    (SEG - SEGMENT_FOOTER_SIZE as u32 - GRAIN) / GRAIN * GRAIN;
const _: () = assert!(FRESH_ALLOCATION_CAPACITY as u64 == crate::config::MAX_OBJECT_SIZE);

fn ref_error(address: PtrAddress, e: RefError) -> Error {
    match e {
        RefError::Limit => Error::ReferenceLimit,
        RefError::RetainOfDead => Error::corrupt(format!(
            "a reference was taken to address {}, which had already been released",
            address.0
        )),
        RefError::ReleaseOfDead => Error::corrupt(format!(
            "a reference to address {} was released twice",
            address.0
        )),
    }
}

/// `sal::allocator_session`.
pub struct AllocatorSession<'a> {
    sega: &'a mut Allocator,
    session_num: u32,
    /// `_alloc_seg_num`: the segment allocations go into.
    alloc_seg: Option<u32>,
    /// `_dirty_segments`: segments finalized since the last sync.
    dirty: Vec<u32>,
    /// The active segment was opened for a remove out of the reserve.
    segment_of_reserve: bool,
    /// The next segment this session opens comes out of the reserve.
    next_of_reserve: bool,
    /// `_reserve_ok`: live [`AllocatorSession::use_reserve`] scopes.
    reserve_ok: u32,
    /// The release cascade's work list, kept between calls.
    pending: Vec<PtrAddress>,
    ended: bool,
}

impl<'a> AllocatorSession<'a> {
    /// `allocator::create_session`.
    pub fn new(sega: &'a mut Allocator) -> Result<Self> {
        let cfg = sega.config_rw();
        if cfg.checksum_on_commit != 0 || cfg.update_checksum_on_upsert != 0 {
            return Err(Error::Unsupported(
                "checksum_on_commit / update_checksum_on_upsert: this port writes no checksums \
                 (the default configuration)"
                    .into(),
            ));
        }
        let session_num = sega.begin_session()?;
        Ok(AllocatorSession {
            sega,
            session_num,
            alloc_seg: None,
            dirty: Vec::new(),
            segment_of_reserve: false,
            next_of_reserve: false,
            reserve_ok: 0,
            pending: Vec::new(),
            ended: false,
        })
    }

    /// The store, for reading.
    #[inline(always)]
    pub fn allocator(&self) -> &Allocator {
        self.sega
    }
    pub fn session_num(&self) -> u32 {
        self.session_num
    }
    /// `get_ref`: the object `address` names (see [`Allocator::resolve`]).
    #[inline(always)]
    pub fn resolve(&self, address: PtrAddress) -> Result<Object<'_>> {
        self.sega.resolve(address)
    }
    fn cb(&self, address: PtrAddress) -> Result<&ControlBlock> {
        self.sega
            .control_blocks()
            .control_block(address)
            .ok_or_else(|| Error::corrupt(format!("address {} has no control block", address.0)))
    }
    /// The reference count of `address` (0 for an address that names nothing).
    pub fn ref_count(&self, address: PtrAddress) -> u32 {
        self.sega
            .control_block(address)
            .map_or(0, |cb| cb.ref_count())
    }
    /// `get_total_allocated_objects()`.
    pub fn total_allocated_objects(&self) -> u64 {
        self.sega.control_blocks().total_allocations()
    }

    /// `allocator::can_modify(session, loc)`.
    fn can_modify_loc(&self, loc: Location) -> bool {
        if loc.absolute_address() + AllocHeader::SIZE as u64 > self.sega.segs_region().len() as u64
        {
            return false;
        }
        let seg = self.sega.segment(loc.segment());
        seg.session_id() == self.session_num && seg.first_write_pos() <= loc.segment_offset()
    }
    /// Whether the object at `address` may be changed where it is: it lies in a
    /// segment of this session, on pages no sync has covered.
    pub fn can_modify(&self, address: PtrAddress) -> bool {
        self.sega
            .control_block(address)
            .is_some_and(|cb| self.can_modify_loc(cb.loc()))
    }

    /// `current_allocation_capacity()`: bytes the active segment can still take
    /// (a fresh segment's worth when there is none).
    pub fn current_allocation_capacity(&self) -> u32 {
        let Some(seg) = self.alloc_seg else {
            return FRESH_ALLOCATION_CAPACITY;
        };
        let s = self.sega.segment(seg);
        if s.is_finalized() {
            return 0;
        }
        FRESH_ALLOCATION_CAPACITY.saturating_sub(s.alloc_pos())
    }
    /// `next_allocation_segment()`: gives up the rest of the active segment.
    pub fn next_allocation_segment(&mut self) {
        self.finalize_active_segment();
    }

    fn segments_for(bytes: u64) -> u64 {
        if bytes <= FRESH_ALLOCATION_CAPACITY as u64 {
            1
        } else {
            bytes / FRESH_ALLOCATION_CAPACITY as u64 + 2
        }
    }

    /// `use_reserve()`: while a scope is open, [`ensure_write_space`] admits as a
    /// remove does (it may use the part of the reserve that is kept for removes).
    /// Call with `true` to open a scope and `false` to close it.
    ///
    /// [`ensure_write_space`]: AllocatorSession::ensure_write_space
    pub fn use_reserve(&mut self, on: bool) {
        if on {
            self.reserve_ok += 1;
        } else {
            self.reserve_ok = self.reserve_ok.saturating_sub(1);
        }
    }

    /// `ensure_write_space(bytes)`: called before an operation changes anything.
    /// Makes sure the store can give `bytes` of segment space and the control
    /// blocks of one write, or returns [`Error::StorageFull`] while nothing has
    /// been changed. Afterwards the operation's allocations do not fail for lack
    /// of room while they stay within `bytes`.
    ///
    /// The rule is the C++'s (`allocator::claim_segments`): what exists and is
    /// free, plus what the store could still grow by, less what this operation
    /// may take, must not fall below the reserve its role has to leave: four
    /// segments for an ordinary write, two (the compactor's) for a remove. The
    /// C++ promises the segments and has its provider thread add them; here they
    /// are added to the file on the spot.
    pub fn ensure_write_space(&mut self, bytes: u64) -> Result<()> {
        // control blocks for one write (allocator::grant_metadata)
        if self.sega.control_blocks().free_slots() < METADATA_SLOTS_PER_WRITE
            && !self.sega.ptrs_mut().try_add_zone()?
            && self.sega.control_blocks().free_slots() < METADATA_SLOTS_PER_WRITE
        {
            return Err(Error::StorageFull {
                what: format!(
                    "fewer than {METADATA_SLOTS_PER_WRITE} control blocks are free and their \
                     files cannot grow"
                ),
            });
        }
        let want = Self::segments_for(bytes);
        let freeing = self.reserve_ok != 0;
        // the common case: the session's segment has the room
        if self.alloc_seg.is_some()
            && (!self.segment_of_reserve || freeing)
            && self.current_allocation_capacity() as u64 >= bytes
        {
            return Ok(());
        }
        let usage = self.sega.storage();
        let have = usage.free_segments + usage.growable_segments;
        let refuse = |role: &str| Error::StorageFull {
            what: format!(
                "{} cannot give {role} the {want} segment(s) it may need: the segment file is \
                 {} MiB of at most {} MiB, {} segment(s) are free and {} can be added",
                self.sega.dir().display(),
                usage.size_bytes >> 20,
                usage.configured_bytes >> 20,
                usage.free_segments,
                usage.growable_segments
            ),
        };
        if self.alloc_seg.is_some() && self.current_allocation_capacity() as u64 >= bytes {
            if !self.segment_of_reserve || freeing {
                return Ok(());
            }
            // An ordinary write and a segment that was opened for a remove out of
            // the reserve. When the store can give ordinary writes a segment again
            // the segment is one like any other; while it cannot, the write is
            // refused, or the reserve would drain into ordinary writes one remove
            // at a time.
            if have >= want + RESERVE_SEGMENTS {
                self.segment_of_reserve = false;
                return Ok(());
            }
            return Err(refuse("a write"));
        }
        let floor = if freeing {
            COMPACTOR_RESERVE_SEGMENTS
        } else {
            RESERVE_SEGMENTS
        };
        if have < want + floor {
            return Err(refuse(if freeing { "a remove" } else { "a write" }));
        }
        self.make_segments_exist(want)?;
        self.next_of_reserve = freeing && have < want + RESERVE_SEGMENTS;
        Ok(())
    }
    fn make_segments_exist(&mut self, want: u64) -> Result<()> {
        while self.sega.free_segment_count() < want {
            if !self.sega.grow_one_segment()? {
                return Err(Error::StorageFull {
                    what: format!(
                        "the filesystem refused to grow the segment file of {}",
                        self.sega.dir().display()
                    ),
                });
            }
        }
        Ok(())
    }

    /// `init_active_segment()`.
    fn init_active_segment(&mut self) -> Result<()> {
        let seg = match self.sega.take_segment()? {
            Some(seg) => seg,
            None => {
                // not announced (or a write that outgrew what it announced)
                if !self.sega.grow_one_segment()? {
                    return Err(Error::StorageFull {
                        what: format!(
                            "{} has no free segment and cannot grow",
                            self.sega.dir().display()
                        ),
                    });
                }
                self.sega
                    .take_segment()?
                    .ok_or_else(|| Error::corrupt("a segment added to the file is not free"))?
            }
        };
        let s = self.sega.segment(seg);
        s.set_session_id(self.session_num);
        s.set_seg_sequence(self.sega.next_session_segment_seq(self.session_num));
        s.set_open_time(now_msec());
        s.set_close_time(0);
        self.alloc_seg = Some(seg);
        self.segment_of_reserve = self.next_of_reserve;
        self.next_of_reserve = false;
        Ok(())
    }
    /// `finalize_active_segment()`.
    fn finalize_active_segment(&mut self) {
        if let Some(seg) = self.alloc_seg.take() {
            let s = self.sega.segment(seg);
            if !s.is_finalized() {
                s.set_close_time(now_msec().max(1));
            }
            self.dirty.push(seg);
        }
    }
    /// `replace_active_segment()`: a new segment first, and only then the old one
    /// retired; a refusal leaves the session with its old segment.
    fn replace_active_segment(&mut self) -> Result<()> {
        let old = self.alloc_seg.take();
        if let Err(e) = self.init_active_segment() {
            self.alloc_seg = old;
            return Err(e);
        }
        let new = self.alloc_seg.take();
        self.alloc_seg = old;
        self.finalize_active_segment();
        self.alloc_seg = new;
        Ok(())
    }
    /// `reserve_data_space(size)`: makes the active segment one that can take
    /// `size` bytes; returns its number. The only step of an allocation that can
    /// find the store full, before anything is claimed.
    fn reserve_data_space(&mut self, size: u32) -> Result<u32> {
        debug_assert!(size % GRAIN == 0 && size <= FRESH_ALLOCATION_CAPACITY);
        match self.alloc_seg {
            None => self.init_active_segment()?,
            Some(seg) => {
                let s = self.sega.segment(seg);
                // segment::can_alloc: room for the object and the terminal marker
                if s.is_finalized()
                    || s.alloc_pos() as u64 + size as u64 > SEGMENT_END_POS - GRAIN as u64
                {
                    self.replace_active_segment()?;
                }
            }
        }
        Ok(self.alloc_seg.expect("an active segment was just made"))
    }

    fn check_size(size: usize) -> Result<u32> {
        let rounded = size.next_multiple_of(GRAIN as usize);
        if size < AllocHeader::SIZE || rounded > FRESH_ALLOCATION_CAPACITY as usize {
            return Err(Error::InvalidArgument(format!(
                "an object of {size} bytes cannot be allocated"
            )));
        }
        Ok(rounded as u32)
    }

    /// `alloc<T>(size, hint, args...)`: a new object of `size` bytes (rounded up
    /// to the grain) and type `ty`, with one reference, at an address near one of
    /// `hint`'s where a control block is free there.
    ///
    /// `init` is given the whole object, its `alloc_header` already written, and a
    /// reader for every other object; it constructs what follows the header. The
    /// bytes are as the segment left them (not zeroed), as in C++.
    pub fn alloc(
        &mut self,
        ty: HeaderType,
        size: usize,
        hint: &[PtrAddress],
        init: impl FnOnce(&mut [u8], &Allocator),
    ) -> Result<PtrAddress> {
        let size = Self::check_size(size)?;
        // whatever can refuse for lack of room comes first
        let seg = self.reserve_data_space(size)?;
        let (address, sequence) = self.sega.ptrs_mut().alloc(hint)?;
        let s = self.sega.segment(seg);
        let pos = s.alloc_pos();
        let offset = s.base() + pos as usize;
        s.age_add(size, now_msec());
        let segs = self.sega.segs_region();
        // alloc_header(asize, type, {address, sequence}): checksum 0
        segs.write::<u16>(offset, 0);
        segs.write::<u32>(offset + 2, address.0);
        segs.write::<u32>(offset + 6, sequence);
        segs.write::<u16>(offset + 10, 0);
        segs.write::<u32>(offset + 12, AllocHeader::pack_size_type(size, ty.0));
        {
            // SAFETY: `[offset, offset + size)` lies in the active segment between
            // its allocation position and its end (reserve_data_space), inside the
            // mapped file. No reference to these bytes exists: no control block
            // points at them yet, and `&mut self` excludes every earlier borrow.
            let bytes = unsafe { segs.slice_mut(offset, size as usize) };
            init(bytes, self.sega);
        }
        s.set_alloc_pos(pos + size);
        let loc = Location::from_absolute_address(offset as u64);
        self.cb(address)?.store(ControlBlockData::from_fields(
            1,
            0,
            loc.cacheline(),
            false,
            false,
        ));
        Ok(address)
    }

    /// `smart_ref::modify()`: changes the object at `address`, which the caller
    /// owns alone (reference count 1).
    ///
    /// Where it can be changed in place (`can_modify`) it is; otherwise it is first
    /// copied, byte for byte, to the active segment and its control block pointed
    /// at the copy (`copy_on_write`: same address, same sequence, the old bytes
    /// counted as freed). `f` gets the object's bytes and a reader for every other
    /// object. The object's checksum, if it had one, is cleared.
    ///
    /// Can refuse for lack of room (only when a copy is needed); nothing has
    /// changed then.
    pub fn modify<R>(
        &mut self,
        address: PtrAddress,
        f: impl FnOnce(&mut [u8], &Allocator) -> R,
    ) -> Result<R> {
        let word = self.cb(address)?.load();
        if word.ref_count() == 0 || word.is_custom() {
            return Err(Error::corrupt(format!(
                "address {} names no object to modify",
                address.0
            )));
        }
        let obj = self
            .sega
            .object_at(address, word.loc().absolute_address())?;
        let size = obj.size() as u32;
        let mut offset = word.loc().absolute_address() as usize;
        if !self.can_modify_loc(word.loc()) {
            let seg = self.reserve_data_space(size)?;
            let s = self.sega.segment(seg);
            let pos = s.alloc_pos();
            let new_offset = s.base() + pos as usize;
            s.age_add(size, now_msec());
            let segs = self.sega.segs_region();
            // SAFETY: source and destination lie inside the mapped file; the
            // destination is unallocated space of the active segment (see `alloc`),
            // so the two do not overlap; no reference to either exists here.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    segs.ptr().add(offset),
                    segs.ptr().add(new_offset),
                    size as usize,
                );
            }
            s.set_alloc_pos(pos + size);
            let old = self
                .cb(address)?
                .move_to(Location::from_absolute_address(new_offset as u64));
            self.sega.add_freed_space(old.loc().segment(), size);
            offset = new_offset;
        }
        let segs = self.sega.segs_region();
        self.sega.set_writing(address);
        // SAFETY: the object's bytes, inside the mapped file (object_at checked the
        // range; a copy has the same size). `&mut self` excludes every earlier
        // borrow of them, and the reader given to `f` refuses this address until
        // `set_writing` is undone below.
        let bytes = unsafe { segs.slice_mut(offset, size as usize) };
        let r = f(bytes, self.sega);
        bytes[0] = 0; // clear_checksum: the object changed
        bytes[1] = 0;
        self.sega.set_writing(NULL_PTR_ADDRESS);
        Ok(r)
    }

    /// `retain(adr)`: one more reference.
    pub fn retain(&self, address: PtrAddress) -> Result<()> {
        self.cb(address)?
            .retain()
            .map(|_| ())
            .map_err(|e| ref_error(address, e))
    }

    /// `rr_count(a)`: how many node versions share the branch range a dense
    /// node's counter stands for.
    pub fn rr_count(&self, counter: PtrAddress) -> Result<u8> {
        self.sega.iref().count(counter)
    }
    /// Share counters in use (`implicit_ref_pool::used`).
    pub fn rr_used(&self) -> u64 {
        self.sega.iref().used()
    }

    fn rlock(&self, lock: bool) {
        // session_rlock::lock: low half := high half (the queue's end);
        // unlock: low half := all ones
        let word = self.sega.session_rlock(self.session_num);
        let mut cur = word.load(Relaxed);
        loop {
            let low = if lock { cur >> 32 } else { u32::MAX as u64 };
            match word.compare_exchange_weak(cur, (cur & !0xFFFF_FFFF) | low, Release, Relaxed) {
                Ok(_) => return,
                Err(now) => cur = now,
            }
        }
    }

    /// `release(adr)`: gives up one reference. The last one destroys the object:
    /// the engine's [`crate::ObjectTypeOps::destroy`] gives up what the object
    /// owned (which may destroy more), its bytes are counted as freed in its
    /// segment, and its control block is returned.
    ///
    /// The C++ unwinds the cascade by recursion with a budget and hands what is
    /// over the budget to its release thread; here it is a loop over a work list,
    /// finished before this returns.
    pub fn release(&mut self, address: PtrAddress) -> Result<()> {
        let mut pending = core::mem::take(&mut self.pending);
        pending.clear();
        pending.push(address);
        self.rlock(true);
        let r = self.release_cascade(&mut pending);
        self.rlock(false);
        self.pending = pending;
        r
    }
    fn release_cascade(&mut self, pending: &mut Vec<PtrAddress>) -> Result<()> {
        while let Some(address) = pending.pop() {
            let cb = self.cb(address)?;
            // others still own it: one decrement and done
            if cb.release_if_shared().map_err(|e| ref_error(address, e))? {
                continue;
            }
            let pre = cb.load();
            let (_, word) = cb.release().map_err(|e| ref_error(address, e))?;
            if pre.is_custom() {
                // a custom control block: no object behind it
                self.sega.control_blocks().free(address)?;
                continue;
            }
            // The count is zero: nothing can resolve the address any more, and the
            // bytes are this cascade's until the control block is freed.
            let loc = word.loc();
            let obj = self.sega.object_at(address, loc.absolute_address())?;
            let size = obj.size() as u32;
            self.destroy_object(address, loc, pending)?;
            self.sega.add_freed_space(loc.segment(), size);
            self.sega.control_blocks().free(address)?;
        }
        Ok(())
    }
    fn destroy_object(
        &mut self,
        address: PtrAddress,
        loc: Location,
        pending: &mut Vec<PtrAddress>,
    ) -> Result<()> {
        let sega: &Allocator = self.sega;
        let obj = sega.object_at(address, loc.absolute_address())?;
        let (ops, iref) = sega.ops_and_iref();
        let mut ctx = destroy_context(pending, iref);
        ops.destroy(obj, &mut ctx)
    }

    /// `get_root(ro)`: the address of root `ro`'s tree with a reference taken for
    /// the caller (to be given back with [`AllocatorSession::release`]); null for
    /// an empty root.
    pub fn get_root(&self, ro: u32) -> Result<PtrAddress> {
        let root = self.sega.get_root(ro)?;
        if !root.is_null() {
            if root.is_reserved() {
                return Err(Error::corrupt("a root record holds a reserved address"));
            }
            self.retain(root)?;
        }
        Ok(root)
    }

    /// `transaction_commit(ro, desired, st)`: publishes `desired` (whose reference
    /// the caller gives) as root `ro`: syncs what this session wrote, with the
    /// commit's `sync_root_info` in the sync header, then exchanges the root
    /// record (version, check word, tree, in that order) and flushes it as `st`
    /// says. Returns the root it replaced, whose reference is now the caller's
    /// to release.
    pub fn transaction_commit(
        &mut self,
        ro: u32,
        desired: PtrAddress,
        st: SyncType,
    ) -> Result<PtrAddress> {
        if ro >= ROOT_COUNT {
            return Err(Error::InvalidArgument(format!(
                "root index {ro} out of range"
            )));
        }
        let roots = self.sega.roots_region();
        let at = ro as usize * 24;
        // make_sync_root_info: one more than the number in the root's record
        let root_version = roots.atomic_u64(at + 8).load(Relaxed).wrapping_add(1);
        let info = SyncRootInfo {
            root_index: ro,
            root_address: desired.0,
            version_address: NULL_PTR_ADDRESS.0,
            root_version,
        };
        let mut user = [0u8; 24];
        user[0..4].copy_from_slice(&info.root_index.to_le_bytes());
        user[4..8].copy_from_slice(&info.root_address.to_le_bytes());
        user[8..12].copy_from_slice(&info.version_address.to_le_bytes());
        user[16..24].copy_from_slice(&info.root_version.to_le_bytes());
        self.sync(st, &user)?;
        // root_object_record::exchange
        let packed = TreeId { root: desired }.pack();
        roots.atomic_u64(at + 8).store(root_version, Relaxed);
        roots.atomic_u64(at + 16).store(
            crate::allocator::root_object_check(packed, root_version),
            Relaxed,
        );
        let old = roots.atomic_u64(at).swap(packed, Release);
        self.sega.sync_roots_and_data(st)?;
        Ok(TreeId::unpack(old).root)
    }

    /// `sync(st, cfg, user_data)`: everything this session allocated or modified
    /// since its last sync becomes read-only, and durable as `st` says. The active
    /// segment gets a sync header up to the next page boundary (carrying
    /// `user_data`, a commit's root information); every segment finalized since
    /// the last sync gets its terminal header and is handed to the compactor.
    pub fn sync(&mut self, st: SyncType, user_data: &[u8]) -> Result<()> {
        if let Some(seg) = self.alloc_seg {
            let s = self.sega.segment(seg);
            if !s.is_finalized()
                && (s.alloc_pos() as u64 > s.first_write_pos() || !user_data.is_empty())
            {
                let pos_before = s.alloc_pos();
                let written = self.segment_sync(seg, st, user_data)?;
                self.sega.add_bytes_written(self.session_num, written);
                // the sync header's padding is reclaimable
                self.sega.add_freed_space(seg, s.alloc_pos() - pos_before);
            }
        }
        self.drain_dirty_segments(st, user_data)?;
        self.sega.sync_roots_and_data(st)
    }

    /// `drain_dirty_segments`.
    fn drain_dirty_segments(&mut self, st: SyncType, user_data: &[u8]) -> Result<()> {
        while let Some(seg) = self.dirty.pop() {
            let s = self.sega.segment(seg);
            let pos_before = s.alloc_pos();
            let was_partial_finalized = s.is_finalized() && !s.is_read_only();
            let written = match self.segment_sync(seg, st, user_data) {
                Ok(n) => n,
                Err(e) => {
                    self.dirty.push(seg);
                    return Err(e);
                }
            };
            self.sega.add_bytes_written(self.session_num, written);
            if written > 0 {
                // the sync header this pass wrote
                let last = s.last_aheader_pos() as usize;
                let header = self.sega.segs_region().read::<AllocHeader>(s.base() + last);
                self.sega.add_freed_space(seg, header.size());
                // a small terminal header (the partial-segment case): the unused
                // tail behind it is reclaimable too, counted once
                let wrote_fall_through_terminal = was_partial_finalized
                    && s.is_read_only()
                    && s.alloc_pos() == pos_before + GRAIN
                    && header.size() == GRAIN;
                if wrote_fall_through_terminal {
                    let tail_start = pos_before + GRAIN;
                    if (tail_start as u64 + SEGMENT_FOOTER_SIZE) < SEGMENT_SIZE {
                        self.sega
                            .add_freed_space(seg, SEG - SEGMENT_FOOTER_SIZE as u32 - tail_start);
                    }
                }
            }
            if s.is_read_only() {
                self.sega.prepare_for_compaction(seg, s.age_average());
            }
        }
        Ok(())
    }

    /// Writes a `sync_header` of `size` bytes at `pos` of segment `seg` and links
    /// it into the segment's chain of sync headers.
    fn write_sync_header(&self, seg: u32, pos: u32, size: u32, user_data: &[u8]) {
        let s = self.sega.segment(seg);
        let segs = self.sega.segs_region();
        let at = s.base() + pos as usize;
        let last = s.last_aheader_pos();
        // start_checksum_pos: behind the previous sync header, if there is one
        let lah = segs.read::<AllocHeader>(s.base() + last as usize);
        let start_checksum_pos = if lah.header_type() == HeaderType::SYNC_HEAD {
            last + lah.size()
        } else {
            0
        };
        debug_assert!(user_data.len() <= crate::alloc_header::SYNC_HEADER_USER_DATA_CAPACITY);
        // sync_header(asize): alloc_header(asize, sync_head, {}) and zeroed fields
        segs.fill(at, 68, 0);
        segs.write::<u32>(
            at + 12,
            AllocHeader::pack_size_type(size, HeaderType::SYNC_HEAD.0),
        );
        segs.write::<u64>(at + 16, now_usec());
        segs.write::<u32>(at + 24, last);
        segs.write::<u32>(at + 28, start_checksum_pos);
        segs.copy_in(at + 32, user_data);
        segs.write::<u8>(at + 59, user_data.len() as u8);
        // _sync_checksum stays 0: checksum_on_commit is off (refused at session start)
        s.set_last_aheader_pos(pos);
    }

    fn protect_and_flush(&mut self, seg: u32, from: u32, len: u64, st: SyncType) -> Result<()> {
        if st == SyncType::None || len == 0 {
            return Ok(());
        }
        let offset = seg as usize * SEGMENT_SIZE as usize + from as usize;
        let parts = self.sega.rw_parts();
        parts.segs.protect(offset, len as usize, false)?;
        *parts.protected = true;
        if st >= SyncType::MsyncAsync {
            parts.segs.msync(offset, len as usize)?;
        }
        Ok(())
    }

    /// `mapped_memory::segment::sync`. Returns the bytes made read-only (or the
    /// size of a marker header that made none).
    fn segment_sync(&mut self, seg: u32, st: SyncType, user_data: &[u8]) -> Result<u64> {
        let s = self.sega.segment(seg);
        let page = os_page_size() as u32;
        let pages_per_segment = SEG / page;
        let alloc_pos = s.alloc_pos();
        let cur_fwp_pos = s.first_write_pos() as u32; // SEG for a wholly read-only segment
        let wholly_read_only = s.is_read_only();
        if wholly_read_only || alloc_pos <= cur_fwp_pos {
            if !user_data.is_empty() && !s.is_finalized() && !wholly_read_only {
                // nothing new to protect, but the commit's root information must
                // be in the segment: a marker header of one grain
                self.write_sync_header(seg, alloc_pos, GRAIN, user_data);
                s.set_alloc_pos(alloc_pos + GRAIN);
                if st >= SyncType::MsyncAsync {
                    let page_pos = alloc_pos & !(page - 1);
                    let parts = self.sega.rw_parts();
                    parts.segs.msync(
                        seg as usize * SEGMENT_SIZE as usize + page_pos as usize,
                        page as usize,
                    )?;
                }
                return Ok(GRAIN as u64);
            }
            if !s.is_finalized() || wholly_read_only {
                return Ok(0);
            }
            // finalized with nothing unsynced: the terminal header of one grain
            self.write_sync_header(seg, alloc_pos, GRAIN, user_data);
            s.set_alloc_pos(alloc_pos + GRAIN);
            s.set_first_writable_page(pages_per_segment as u16);
            let protect = SEGMENT_SIZE - cur_fwp_pos as u64;
            self.protect_and_flush(seg, cur_fwp_pos, protect, st)?;
            return Ok(protect);
        }
        let mut next_page_pos = (alloc_pos + 64).next_multiple_of(page);
        if s.is_finalized() {
            next_page_pos = SEG;
        } else if next_page_pos as u64 >= SEGMENT_END_POS {
            s.set_close_time(now_msec().max(1)); // finalize()
        }
        let new_alloc_pos = next_page_pos.min(SEGMENT_END_POS as u32);
        self.write_sync_header(seg, alloc_pos, new_alloc_pos - alloc_pos, user_data);
        s.set_first_writable_page((next_page_pos / page) as u16);
        s.set_alloc_pos(new_alloc_pos);
        let protect = (next_page_pos - cur_fwp_pos) as u64;
        self.protect_and_flush(seg, cur_fwp_pos, protect, st)?;
        Ok(protect)
    }

    /// Ends the session as `~allocator_session` does: the active segment is
    /// finalized, and it and every other segment finalized since the last sync is
    /// synced at the store's configured level and handed to the compactor, so that
    /// no segment stays flagged active. Called by `Drop` too; call it to see the
    /// error.
    pub fn finish(mut self) -> Result<()> {
        self.finish_impl()
    }
    /// [`AllocatorSession::finish`] for an owner that keeps the value until it is
    /// dropped. Nothing may be done with the session afterwards.
    pub fn finish_in_place(&mut self) -> Result<()> {
        self.finish_impl()
    }
    fn finish_impl(&mut self) -> Result<()> {
        if self.ended {
            return Ok(());
        }
        self.ended = true;
        self.finalize_active_segment();
        let st = SyncType::from_raw(self.sega.config_rw().sync_mode).unwrap_or(SyncType::None);
        let r = self.drain_dirty_segments(st, &[]);
        self.sega.end_session(self.session_num);
        r
    }
}

impl Drop for AllocatorSession<'_> {
    fn drop(&mut self) {
        let _ = self.finish_impl();
    }
}
