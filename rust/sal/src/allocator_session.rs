//! `sal/allocator_session.hpp`, `allocator_session_impl.hpp` and
//! `src/allocator_session.cpp`: a thread's handle on a store. A session has a
//! number (one of 64), and with it a read lock and its slots in the mapped state.
//! It reads objects, counts references, and, if it writes, owns the segment it
//! allocates into, allocates objects and control blocks, admits writes against
//! the store's limits, and syncs.
//!
//! # Sessions and threads
//!
//! A session is used by one thread at a time: it is `Send` (it may move to
//! another thread, as the C++ allows "serialized cross-thread use") and not
//! `Sync` (its read-lock state is a `Cell`). Any number of sessions share the
//! [`Allocator`]; see its documentation for what they share.
//!
//! # The read lock, and who may hold object bytes
//!
//! Before a session dereferences an address it holds its read lock
//! ([`crate::mapped_memory`]'s read-lock queue): the compactor does not hand a
//! segment it emptied back for reuse while a session that could still be reading
//! the old copies holds its lock. The C++ takes the lock per operation
//! (`auto lock = ses->lock()`); here the borrow checker carries it:
//!
//! * [`AllocatorSession::reader`] (and `resolve`, which is `reader().resolve`)
//!   takes the lock if it is not held. Every slice read through the reader
//!   borrows the session shared.
//! * The lock is given back only by methods that take the session mutably
//!   ([`AllocatorSession::release_read_lock`],
//!   [`AllocatorSession::refresh_read_lock`], the end of the session): no slice
//!   can be alive then.
//!
//! So a value or key handed to a caller is valid for as long as the borrow it
//! came with, during which the lock is held: callers hold the lock, they do not
//! get copies. A session that sits on its lock keeps the compactor's emptied
//! segments from being reused (not from being emptied): a long-lived reader
//! should call `refresh_read_lock` between reads, as the engine does at every
//! operation.
//!
//! A write hands its closure the bytes of exactly one object, mutably, and a
//! reader for every other object, which refuses the object being changed.
//!
//! # What may be modified in place
//!
//! `can_modify`: an object in a segment this session owns, at or after the
//! segment's `_first_write_pos` (a byte position). A commit syncs, and a sync moves it
//! past everything written; so after a commit a unique object is no longer
//! modifiable where it is, and [`AllocatorSession::modify`] first moves it to the
//! active segment under the same address (`copy_on_write`).
//!
//! In place or moved, only an object nothing else can reach may be modified: the
//! caller holds its single reference, and reached it from a root only it holds
//! (the engine's "unique path" rule). That is what lets other sessions hold
//! slices of every object they can reach.

use crate::alloc_header::{AllocHeader, HeaderType, SyncRootInfo};
use crate::allocator::{
    destroy_context, now_msec, now_usec, Allocator, Object, Reader, RootWriteAttempt,
    COMPACTOR_RESERVE_SEGMENTS, METADATA_SLOTS_PER_WRITE, RESERVE_SEGMENTS, ROOT_COUNT,
};
use crate::config::{SyncType, CACHELINE_SIZE, SEGMENT_SIZE};
use crate::control_block::{ControlBlock, ControlBlockData, RefError};
use crate::error::{Error, Result};
use crate::location::Location;
use crate::mapped_memory::read_lock_queue as rlq;
use crate::mapped_memory::segment::{os_page_size, SEGMENT_END_POS, SEGMENT_FOOTER_SIZE};
use crate::numbers::{PtrAddress, TreeId, NULL_PTR_ADDRESS};
use core::cell::Cell;
use core::sync::atomic::AtomicU64;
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

/// The one writer of a root between `start_transaction` and its commit or abort:
/// the holder of `allocator::_write_mutex[root]`. Dropping it is
/// `transaction_abort` (the mutex is released; nothing else was changed).
///
/// It is not a lock guard: it may be kept in a structure that moves to another
/// thread and be committed or dropped there. The lock remembers the thread
/// that *started* the transaction (see [`AllocatorSession::start_transaction`]).
pub struct RootWriter<'a> {
    ro: u32,
    sega: &'a Allocator,
}
impl RootWriter<'_> {
    /// The root this writer may commit.
    pub fn root_index(&self) -> u32 {
        self.ro
    }
}
impl Drop for RootWriter<'_> {
    fn drop(&mut self) {
        self.sega.root_write_lock(self.ro).unlock();
    }
}
impl std::fmt::Debug for RootWriter<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RootWriter({})", self.ro)
    }
}

/// A commit that failed ([`AllocatorSession::transaction_commit_checked`]):
/// the error, and what the commit left of the root record.
#[derive(Debug)]
pub struct CommitFailed {
    pub error: Error,
    /// `None`: the record is as it was; the tree the commit gave is in no
    /// record, and its reference is still the caller's.
    ///
    /// `Some`: the record was exchanged and a flush behind it failed (the
    /// error is the store's [`Error::FlushFailed`]). The record names the
    /// tree the commit gave, readers of this process may reach it, and its
    /// reference is the record's now: it must not be given back. This is the
    /// root the record held before, and the commit's number. That root is
    /// left as it is too: what the device holds may still name it.
    pub exchanged: Option<(PtrAddress, u64)>,
}

fn root_held_by_caller(ro: u32) -> Error {
    Error::InvalidArgument(format!(
        "root {ro} is being written by a transaction this thread started: a second writer \
         waits for the first, and this thread would wait for itself"
    ))
}

/// `sal::allocator_session`.
pub struct AllocatorSession<'a> {
    sega: &'a Allocator,
    session_num: u32,
    /// This session's `session_rlock` in the mapped state.
    rlock: &'a AtomicU64,
    /// This session's row of `session_ops.bin`.
    op_row: &'a [AtomicU64; crate::health::SESSION_OPERATION_COUNT],
    /// `syncs` and `sync_padding_bytes` of the same row.
    sync_row: &'a [AtomicU64; 2],
    /// Whether the read lock is held. Taken by the first read after it was given
    /// back (`&self`), given back only through `&mut self`: see the module
    /// documentation. The `Cell` also makes the session `!Sync`.
    locked: Cell<bool>,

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
    /// Whether the sync headers being written carry a checksum (set per sync).
    sync_checksum: bool,
    /// `_seg_promises`: free segments the allocator promised this session.
    seg_promises: u64,
    /// The time allocations are aged by (`get_current_time_msec`, which in C++
    /// is a counter a thread advances once a millisecond): read from the clock
    /// once in 64 allocations, and at every sync.
    clock_ms: u64,
    clock_uses: u32,
    /// This session's part in the read cache: its generator and its queue;
    /// and its I/O counters ([`crate::session_io`]).
    cache: crate::read_cache::SessionCache<'a>,
    /// The word of those counters this session adds what it allocates to
    /// (by its kind).
    allocated: &'a core::sync::atomic::AtomicU64,
    /// `_background`: the compactor's session. Its reads are not a user's
    /// and are not sampled for the read cache.
    background: bool,
    /// `_defer_destroy`: every last reference this session gives up goes to
    /// the release thread (a reader's session: dropping a snapshot must not
    /// run the dead lineage's teardown on the reader's thread).
    defer_destroy: bool,
    ended: bool,
}

/// `sync_header::checksum_offset()`.
const SYNC_CHECKSUM_OFFSET: usize = 60;
const _: () = assert!(SYNC_CHECKSUM_OFFSET == core::mem::size_of::<crate::SyncHeader>() - 8);

impl<'a> AllocatorSession<'a> {
    /// `allocator::create_session`: a writer's session
    /// ([`crate::SessionKind::Write`]).
    pub fn new(sega: &'a Allocator) -> Result<Self> {
        Self::new_of_kind(sega, crate::SessionKind::Write)
    }
    /// A session that is for `kind`: what [`crate::StoreHealth`] counts it as
    /// (`read_sessions`, `write_sessions`, `background_sessions`) for as long
    /// as it has its number (a sampler can see the number in use for an
    /// instant before the kind is there, and for one after it is cleared when
    /// the session ends; never with another kind), and whose
    /// allocations are a background session's or a user's
    /// ([`crate::session_io`]). Nothing else goes by it: any session can read
    /// and write.
    pub fn new_of_kind(sega: &'a Allocator, kind: crate::SessionKind) -> Result<Self> {
        let session_num = sega.begin_session(kind)?;
        let rlock = sega.session_rlock(session_num);
        // a session number's lock is unlocked between owners; make sure of it
        rlq::unlock(rlock);
        Ok(AllocatorSession {
            sega,
            session_num,
            rlock,
            op_row: sega.session_op_row(session_num),
            sync_row: sega.session_sync_row(session_num),
            locked: Cell::new(false),
            alloc_seg: None,
            dirty: Vec::new(),
            segment_of_reserve: false,
            next_of_reserve: false,
            reserve_ok: 0,
            pending: Vec::new(),
            sync_checksum: false,
            seg_promises: 0,
            clock_ms: now_msec(),
            clock_uses: 0,
            cache: crate::read_cache::SessionCache::new(session_num, sega.session_io(session_num)),
            allocated: sega.session_io(session_num).allocated_word(kind),
            background: false,
            defer_destroy: false,
            ended: false,
        })
    }

    /// The store (roots, limits, statistics). Objects are read through
    /// [`AllocatorSession::reader`].
    #[inline(always)]
    pub fn allocator(&self) -> &'a Allocator {
        self.sega
    }
    pub fn session_num(&self) -> u32 {
        self.session_num
    }
    /// C++ `allocator_session::count_operation`: counts `count` public
    /// operations of an engine in this session's own row of `session_ops.bin`.
    /// A load and a store, not a locked add: the session is used by one thread
    /// at a time (it is not `Sync`), so its row has one writer, and no other
    /// session writes the row's cache lines. The health sampler loads the
    /// counters meanwhile and sees either count.
    #[inline(always)]
    pub fn count_operation(&self, op: crate::health::SessionOperation, count: u64) {
        let counter = &self.op_row[op as usize];
        counter.store(counter.load(Relaxed).wrapping_add(count), Relaxed);
    }
    /// The engine handed `bytes` of keys and values to its caller. Added to
    /// this session's own block of [`crate::session_io`] with a load and a
    /// store, as `count_operation` adds to its row. (Compiled out without
    /// the feature `user-read-bytes`, which is on by default: the count then
    /// stays 0.)
    #[inline(always)]
    pub fn count_user_read(&self, bytes: u64) {
        #[cfg(feature = "user-read-bytes")]
        self.cache.io().user_read(bytes);
        #[cfg(not(feature = "user-read-bytes"))]
        let _ = bytes;
    }
    /// The engine's caller gave `bytes` of keys and values in a write that
    /// succeeded (a removal: its key).
    #[inline(always)]
    pub fn count_user_write(&self, bytes: u64) {
        self.cache.io().user_write(bytes);
    }
    /// This session moved the allocation position of its segment by `bytes`
    /// ([`crate::session_io`]: a load and a store on the session's own block).
    /// Called where the position is stored (a sync that fails after it has
    /// moved the position has still moved it).
    #[inline(always)]
    fn count_allocated(&self, bytes: u32) {
        crate::session_io::allocated(self.allocated, bytes as u64);
    }
    /// C++ `allocator_session::count_sync`: a `segment_sync` of this session
    /// has returned. It writes a sync header exactly when it moves the
    /// allocation position (nothing else in it does), and the header's region
    /// is what it moved it by: counted in the session's own row
    /// (`StoreHealth::syncs`, `sync_padding_bytes`). Measurement only.
    fn count_sync(&self, pos_before: u32, pos_after: u32) {
        if pos_after != pos_before {
            let region = (pos_after - pos_before) as u64;
            let [syncs, padding] = self.sync_row;
            syncs.store(syncs.load(Relaxed).wrapping_add(1), Relaxed);
            padding.store(
                padding
                    .load(Relaxed)
                    .wrapping_add(region.saturating_sub(crate::health::SYNC_HEADER_OWN_BYTES)),
                Relaxed,
            );
        }
    }
    /// The millisecond clock, as fresh as an object's age needs it.
    #[inline(always)]
    fn age_now(&mut self) -> u64 {
        self.clock_uses = self.clock_uses.wrapping_add(1);
        if self.clock_uses % 64 == 0 {
            self.clock_ms = now_msec();
        }
        self.clock_ms
    }
    #[inline(always)]
    fn ensure_locked(&self) {
        if !self.locked.get() {
            rlq::lock(self.rlock);
            self.locked.set(true);
        }
    }
    /// `lock()`: a reader of the store's objects, with this session's read lock
    /// held (taken now if it was not). The lock stays until the session is next
    /// told to give it back, which takes `&mut self`: every slice read through the
    /// reader has ended by then.
    #[inline(always)]
    pub fn reader(&self) -> Reader<'_> {
        self.ensure_locked();
        let reader = Reader::new(self.sega, NULL_PTR_ADDRESS);
        if self.background {
            reader
        } else {
            reader.sampling(&self.cache)
        }
    }
    /// A number of the session's read-cache generator (the promoter's draw
    /// for an object that is already hot).
    pub(crate) fn cache_random(&self) -> u64 {
        self.cache.draw()
    }
    /// `release_read_lock()`: gives the read lock back. Segments the compactor
    /// emptied while it was held become reusable.
    pub fn release_read_lock(&mut self) {
        if self.locked.replace(false) {
            rlq::unlock(self.rlock);
        }
    }
    /// Moves a held read lock up to the queue's present end (what unlocking and
    /// locking again does): the session holds no pointer from before this call,
    /// so nothing queued before it needs to wait for this session. One load when
    /// the queue has not moved.
    #[inline]
    pub fn refresh_read_lock(&mut self) {
        if self.locked.get() {
            let word = self.rlock.load(Relaxed);
            if (word >> 32) as u32 != word as u32 {
                rlq::lock(self.rlock);
            }
        }
    }
    /// Whether the read lock is held.
    pub fn holds_read_lock(&self) -> bool {
        self.locked.get()
    }
    /// `get_ref`: the object `address` names (see [`Reader::resolve`]).
    #[inline(always)]
    pub fn resolve(&self, address: PtrAddress) -> Result<Object<'_>> {
        self.reader().resolve(address)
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
        if loc.absolute_address() + AllocHeader::SIZE as u64 > self.sega.segs_len() as u64 {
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
            && !self.sega.control_blocks().try_add_zone()?
            && self.sega.control_blocks().free_slots() < METADATA_SLOTS_PER_WRITE
        {
            return Err(Error::full(format!(
                "fewer than {METADATA_SLOTS_PER_WRITE} control blocks are free and their files \
                 cannot grow"
            )));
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
        // The session was promised the segments already (by an earlier write that
        // did not use them, as an ordinary write or as what this one is): nothing
        // to ask. (`_seg_promises >= want` in the C++. Without this, every write
        // made while the active segment has less than the budget left, the last
        // quarter of each segment, asked the filesystem how full it is.)
        if self.seg_promises >= want && (!self.next_of_reserve || freeing) {
            return Ok(());
        }
        let (free, room) = self.sega.segments_free_and_room();
        let have = free + self.seg_promises + room;
        // throw_storage_full
        let refuse = |role: &str| {
            self.sega
                .storage_full(&format!("{role} the {want} segment(s) it may need"))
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
    /// The promise of `want` segments (`claim_segments`): they exist, and no
    /// other session takes them.
    fn make_segments_exist(&mut self, want: u64) -> Result<()> {
        if !self.sega.claim_segments(self.seg_promises, want)? {
            return Err(self.sega.storage_full("a write the segments it announced"));
        }
        self.seg_promises = self.seg_promises.max(want);
        Ok(())
    }

    /// `init_active_segment()`.
    fn init_active_segment(&mut self) -> Result<()> {
        let promised = self.seg_promises != 0;
        if promised {
            self.seg_promises -= 1;
        }
        let seg = match self.sega.take_segment(promised)? {
            Some(seg) => seg,
            // not announced (or a write that outgrew what it announced), and
            // nothing is free beyond what others were promised
            None => self
                .sega
                .grow_and_take_segment()?
                .ok_or_else(|| self.sega.storage_full("a session a segment"))?,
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
        init: impl FnOnce(&mut [u8], Reader<'_>),
    ) -> Result<PtrAddress> {
        let size = Self::check_size(size)?;
        // whatever can refuse for lack of room comes first
        let seg = self.reserve_data_space(size)?;
        let (address, sequence) = self.sega.control_blocks().alloc(hint)?;
        self.ensure_locked(); // `init` reads other objects
        let s = self.sega.segment(seg);
        let pos = s.alloc_pos();
        let offset = s.base() + pos as usize;
        let now = self.age_now();
        s.age_add(size, now);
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
            // mapped file. No reference to these bytes exists: the segment is this
            // session's alone until it is finalized and synced (the compactor
            // walks only read-only segments, and only up to their allocation
            // position), no control block points at the bytes yet, so no reader of
            // any session can resolve to them, and `&mut self` excludes every
            // earlier borrow from this session.
            let bytes = unsafe { segs.slice_mut(offset, size as usize) };
            init(bytes, Reader::new(self.sega, NULL_PTR_ADDRESS));
        }
        s.set_alloc_pos(pos + size);
        self.count_allocated(size);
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
        f: impl FnOnce(&mut [u8], Reader<'_>) -> R,
    ) -> Result<R> {
        // The old copy is read (to be moved), and `f` reads other objects.
        self.ensure_locked();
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
            let now = self.age_now();
            s.age_add(size, now);
            let segs = self.sega.segs_region();
            // SAFETY: source and destination lie inside the mapped file; the
            // destination is unallocated space of the active segment (see `alloc`),
            // so the two do not overlap; no `&mut` to the source exists (it is
            // synced, or another session's: immutable), and the read lock keeps
            // its segment from being recycled if the compactor moves the object
            // away meanwhile (the copy is then of the same bytes).
            unsafe {
                core::ptr::copy_nonoverlapping(
                    segs.ptr().add(offset),
                    segs.ptr().add(new_offset),
                    size as usize,
                );
            }
            s.set_alloc_pos(pos + size);
            self.count_allocated(size);
            let old = self
                .cb(address)?
                .move_to(Location::from_absolute_address(new_offset as u64));
            // The copy that is dead now is the one the control block pointed at a
            // moment ago: the compactor may have moved the object since `word`
            // was read, and its copy can be smaller than the one copied here
            // (`record_freed_space(get(old.loc()))`: the header there has the size).
            let old_at = old.loc().absolute_address() as usize;
            let dead = if old_at == offset {
                size
            } else {
                segs.read::<AllocHeader>(old_at).size()
            };
            self.sega.add_freed_space(old.loc().segment(), dead);
            offset = new_offset;
        }
        let segs = self.sega.segs_region();
        // SAFETY: the object's bytes, inside the mapped file (object_at checked the
        // range; a copy has the same size), in a segment of this session at or
        // after its first writable page: the compactor does not walk it. `&mut
        // self` excludes every earlier borrow of them from this session, the
        // reader given to `f` refuses this address, and no other session can
        // reach the object (the caller's contract: it holds the only reference,
        // on a path only it holds; see the module documentation).
        let bytes = unsafe { segs.slice_mut(offset, size as usize) };
        let r = f(bytes, Reader::new(self.sega, address));
        bytes[0] = 0; // clear_checksum: the object changed
        bytes[1] = 0;
        Ok(r)
    }

    /// `control_block::set_type`: the 6 bits of a control block SAL does not
    /// interpret (the engine's dispatch hint for the object at `address`).
    pub fn set_cb_type(&self, address: PtrAddress, t: u8) -> Result<()> {
        self.cb(address)?.set_type(t);
        Ok(())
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

    /// `set_defer_destroy(true)`: see the field.
    pub fn set_defer_destroy(&mut self, defer: bool) {
        self.defer_destroy = defer;
    }
    /// A session of a background thread (the compactor's, the release
    /// thread's): its reads are not sampled for the read cache.
    pub(crate) fn set_background(&mut self) {
        self.background = true;
    }

    /// `release(adr)`: gives up one reference. The last one destroys the object:
    /// the engine's [`crate::ObjectTypeOps::destroy`] gives up what the object
    /// owned (which may destroy more), its bytes are counted as freed in its
    /// segment, and its control block is returned.
    ///
    /// As in C++ (see [`crate::release`] for the rules): a shared reference is
    /// one decrement; the count reaches zero only with the read lock held;
    /// this thread destroys at most [`crate::release::INLINE_DESTROY_BUDGET`]
    /// objects and queues the roots of what is left for the release thread;
    /// a session marked [`AllocatorSession::set_defer_destroy`] queues even
    /// the first. With no release thread running, or a full queue, the
    /// object is destroyed here.
    pub fn release(&mut self, address: PtrAddress) -> Result<()> {
        // Others still own it: one decrement and done.
        let cb = self.cb(address)?;
        if cb.release_if_shared().map_err(|e| ref_error(address, e))? {
            return Ok(());
        }
        // This thread holds the ONLY reference: nobody else can take one, and
        // the count stays 1 until this thread changes it.
        let spill = self.sega.release_state().running.load(Relaxed);
        if self.defer_destroy && spill && !cb.load().is_custom() {
            // handed on as it is: the queue entry owns the reference
            if self.sega.release_queue(self.session_num).try_push(address) {
                self.sega.release_state().note_queued();
                return Ok(());
            }
            self.sega.release_state().note_queue_full();
        }
        let was_locked = self.locked.get();
        self.ensure_locked();
        let mut pending = core::mem::take(&mut self.pending);
        pending.clear();
        pending.push(address);
        // (what a background thread's session destroys is counted as the
        // background's: the release thread applying a posted reference)
        let background = self.background;
        let r = self.release_cascade(&mut pending, spill, background);
        self.pending = pending;
        if !was_locked {
            self.release_read_lock();
        }
        r
    }
    /// `final_release(adr)`: the consumer's side of a queue entry, which owns
    /// one reference to `address`. Takes the read lock (the caller gives it
    /// back after each entry). Errors are counted, not returned: there is no
    /// caller to tell, and what is left unreleased is found by a recovery.
    pub(crate) fn final_release(&mut self, address: PtrAddress) {
        self.ensure_locked();
        let stats = self.sega.release_state();
        let Ok(cb) = self.cb(address) else {
            stats.note_error();
            return;
        };
        let pre = cb.load();
        let (last, word) = match cb.release() {
            Ok(r) => r,
            Err(_) => {
                // the count was already zero: released twice
                stats.note_error();
                return;
            }
        };
        if !last {
            // (not expected: a queued reference was the only one)
            stats.note_still_shared();
            return;
        }
        if pre.is_custom() {
            let _ = self.sega.control_blocks().free(address);
            return;
        }
        let loc = word.loc();
        let mut pending = core::mem::take(&mut self.pending);
        pending.clear();
        let destroyed = (|| -> Result<()> {
            let obj = self.sega.object_at(address, loc.absolute_address())?;
            let size = obj.size() as u32;
            self.destroy_object(address, loc, &mut pending)?;
            self.sega.add_freed_space(loc.segment(), size);
            self.sega.control_blocks().free(address)
        })();
        match destroyed {
            Ok(()) => stats.note_destroyed(1, true),
            Err(_) => stats.note_error(),
        }
        // its children: a budget of their own, the rest to this session's queue
        let spill = stats.running.load(Relaxed);
        if self.release_cascade(&mut pending, spill, true).is_err() {
            stats.note_error();
        }
        self.pending = pending;
    }
    /// Gives up the references in `pending` (and what their objects owned,
    /// and so on) with the read lock held: at most
    /// [`crate::release::INLINE_DESTROY_BUDGET`] objects are destroyed here
    /// when `spill` (a release thread runs); the root of each dead subtree
    /// past that is queued with its reference, unless the queue is full.
    fn release_cascade(
        &mut self,
        pending: &mut Vec<PtrAddress>,
        spill: bool,
        background: bool,
    ) -> Result<()> {
        let mut budget = crate::release::INLINE_DESTROY_BUDGET;
        let mut destroyed = 0u64;
        let result = (|| -> Result<()> {
            while let Some(address) = pending.pop() {
                let cb = self.cb(address)?;
                // others still own it: one decrement and done
                if cb.release_if_shared().map_err(|e| ref_error(address, e))? {
                    continue;
                }
                let pre = cb.load();
                if pre.is_custom() {
                    // a custom control block: no object behind it
                    cb.release().map_err(|e| ref_error(address, e))?;
                    self.sega.control_blocks().free(address)?;
                    continue;
                }
                if spill && budget == 0 {
                    // out of budget: the reference is handed on untouched
                    if self.sega.release_queue(self.session_num).try_push(address) {
                        self.sega.release_state().note_queued();
                        continue;
                    }
                    // (full: destroyed here, on the work list, whatever its size)
                    self.sega.release_state().note_queue_full();
                }
                budget = budget.saturating_sub(1);
                // The read lock is held: the bytes cannot be recycled from now
                // on. The word returned carries the object's CURRENT location,
                // wherever the compactor moved it while it was referenced.
                let (_, word) = cb.release().map_err(|e| ref_error(address, e))?;
                let loc = word.loc();
                let obj = self.sega.object_at(address, loc.absolute_address())?;
                let size = obj.size() as u32;
                self.destroy_object(address, loc, pending)?;
                self.sega.add_freed_space(loc.segment(), size);
                self.sega.control_blocks().free(address)?;
                destroyed += 1;
            }
            Ok(())
        })();
        self.sega
            .release_state()
            .note_destroyed(destroyed, background);
        result
    }
    fn destroy_object(
        &mut self,
        address: PtrAddress,
        loc: Location,
        pending: &mut Vec<PtrAddress>,
    ) -> Result<()> {
        let sega: &Allocator = self.sega;
        // The count is zero and the read lock is held: the compactor does not
        // move the object again, its segment is not recycled, and nothing else
        // can reach its bytes.
        let obj = sega.object_at(address, loc.absolute_address())?;
        let (ops, iref) = sega.ops_and_iref();
        let mut ctx = destroy_context(pending, iref);
        ops.destroy(obj, &mut ctx)
    }

    /// `get_root(ro)`: the address of root `ro`'s tree with a reference taken for
    /// the caller (to be given back with [`AllocatorSession::release`]); null for
    /// an empty root. The snapshot of a reader.
    ///
    /// The load and the retain are made under the root's lock, shared
    /// (`allocator::get`): a commit exchanges the record under the same lock,
    /// exclusive, so it cannot come between the two and have the old root
    /// released before this retains it.
    pub fn get_root(&self, ro: u32) -> Result<PtrAddress> {
        if ro >= ROOT_COUNT {
            return Err(Error::InvalidArgument(format!(
                "root index {ro} out of range"
            )));
        }
        let _shared = self
            .sega
            .root_lock(ro)
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let root = self.sega.get_root(ro)?;
        if !root.is_null() {
            if root.is_reserved() {
                return Err(Error::corrupt("a root record holds a reserved address"));
            }
            self.retain(root)?;
        }
        Ok(root)
    }
    /// As [`AllocatorSession::get_root`], and the number of the commit that
    /// published the root, read under the same lock (so that the two belong
    /// together).
    pub fn get_root_versioned(&self, ro: u32) -> Result<(PtrAddress, u64)> {
        if ro >= ROOT_COUNT {
            return Err(Error::InvalidArgument(format!(
                "root index {ro} out of range"
            )));
        }
        let _shared = self
            .sega
            .root_lock(ro)
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let record = self.sega.root_record(ro)?;
        let root = TreeId::unpack(record.tree).root;
        if !root.is_null() {
            if root.is_reserved() {
                return Err(Error::corrupt("a root record holds a reserved address"));
            }
            self.retain(root)?;
        }
        Ok((root, record.version))
    }

    /// `allocator::start_transaction(ro)`: becomes the one writer of root `ro`
    /// (its `_write_mutex`) and takes the root as [`AllocatorSession::get_root`]
    /// does. Refuses when the allocator has seen corruption (`check_corruption`).
    ///
    /// As in C++, this **waits** while another transaction is the root's writer,
    /// and starts from what that one published. One case is refused instead
    /// ([`Error::InvalidArgument`]): the root's writer was started by the
    /// calling thread, which would be waiting for itself (in C++: locking a
    /// `std::mutex` twice). The rule is by the thread that *started* the
    /// transaction: a transaction handed to another thread while its starter
    /// asks for the root again is not seen as "another thread's".
    pub fn start_transaction(&self, ro: u32) -> Result<(PtrAddress, RootWriter<'a>)> {
        self.check_root_writable(ro)?;
        match self.sega.root_write_lock(ro).lock() {
            RootWriteAttempt::Taken => self.root_for_writer(ro),
            _ => Err(root_held_by_caller(ro)),
        }
    }
    /// [`AllocatorSession::start_transaction`] without the wait: `Ok(None)`
    /// when another thread's transaction is the root's writer.
    pub fn try_start_transaction(&self, ro: u32) -> Result<Option<(PtrAddress, RootWriter<'a>)>> {
        self.check_root_writable(ro)?;
        match self.sega.root_write_lock(ro).try_lock() {
            RootWriteAttempt::Taken => self.root_for_writer(ro).map(Some),
            RootWriteAttempt::Busy => Ok(None),
            RootWriteAttempt::HeldByCaller => Err(root_held_by_caller(ro)),
        }
    }
    fn check_root_writable(&self, ro: u32) -> Result<()> {
        if ro >= ROOT_COUNT {
            return Err(Error::InvalidArgument(format!(
                "root index {ro} out of range"
            )));
        }
        if self.sega.corruption_detected() {
            return Err(Error::corrupt(
                "database corruption detected, writes halted",
            ));
        }
        Ok(())
    }
    /// The root, for the thread that has just taken the root's write lock.
    fn root_for_writer(&self, ro: u32) -> Result<(PtrAddress, RootWriter<'a>)> {
        let sega: &'a Allocator = self.sega;
        let writer = RootWriter { ro, sega }; // unlocks if the read fails
        let root = self.get_root(ro)?;
        Ok((root, writer))
    }

    /// `transaction_commit(ro, desired, st)`: publishes `desired` (whose reference
    /// the caller gives) as the writer's root: syncs what this session wrote, with
    /// the commit's `sync_root_info` in the sync header, then exchanges the root
    /// record (version, check word, tree, in that order) under the root's lock,
    /// exclusive, and flushes it as `st` says. Returns the root it replaced, whose
    /// reference is now the caller's to release, and the commit's number.
    ///
    /// An error does not say whether the record was exchanged: a flush behind
    /// the exchange can fail ([`Error::FlushFailed`]), and then the record
    /// names `desired`. A caller that gives `desired`'s reference back on an
    /// error needs [`AllocatorSession::transaction_commit_checked`].
    pub fn transaction_commit(
        &mut self,
        writer: RootWriter<'a>,
        desired: PtrAddress,
        st: SyncType,
    ) -> Result<(PtrAddress, u64)> {
        self.transaction_commit_checked(writer, desired, st)
            .map_err(|failed| failed.error)
    }
    /// [`AllocatorSession::transaction_commit`], whose error also says what
    /// the commit left: see [`CommitFailed`].
    pub fn transaction_commit_checked(
        &mut self,
        writer: RootWriter<'a>,
        desired: PtrAddress,
        st: SyncType,
    ) -> core::result::Result<(PtrAddress, u64), CommitFailed> {
        let ro = writer.ro;
        let roots = self.sega.roots_region();
        let at = ro as usize * 24;
        // make_sync_root_info: one more than the number in the root's record (this
        // session is the root's one writer: nothing else changes it meanwhile)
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
        // (the writer's lock is given up with `writer` on this return)
        self.sync(st, &user).map_err(|error| CommitFailed {
            error,
            exchanged: None,
        })?;
        let old = {
            let _exclusive = self
                .sega
                .root_lock(ro)
                .write()
                .unwrap_or_else(|e| e.into_inner());
            // root_object_record::exchange
            let packed = TreeId { root: desired }.pack();
            roots.atomic_u64(at + 8).store(root_version, Relaxed);
            roots.atomic_u64(at + 16).store(
                crate::allocator::root_object_check(packed, root_version),
                Relaxed,
            );
            roots.atomic_u64(at).swap(packed, Release)
        };
        let synced = self.sega.sync_roots_and_data(st);
        drop(writer); // _write_mutex[ro].unlock()
        let replaced = (TreeId::unpack(old).root, root_version);
        match synced {
            Ok(()) => Ok(replaced),
            Err(error) => Err(CommitFailed {
                error,
                exchanged: Some(replaced),
            }),
        }
    }

    /// `sync(st, cfg, user_data)`: everything this session allocated or modified
    /// since its last sync becomes read-only, and durable as `st` says. The active
    /// segment gets a sync header up to the next page boundary (carrying
    /// `user_data`, a commit's root information); every segment finalized since
    /// the last sync gets its terminal header and is handed to the compactor.
    pub fn sync(&mut self, st: SyncType, user_data: &[u8]) -> Result<()> {
        let checksum = self.sega.config_rw().checksum_on_commit != 0;
        self.sync_with(st, user_data, checksum)
    }
    /// [`AllocatorSession::sync`] with the choice of whether the sync headers
    /// carry the checksum of what they close (`checksum_on_commit` for a
    /// writer's sync, `checksum_on_compact` for the compactor's).
    pub(crate) fn sync_with(
        &mut self,
        st: SyncType,
        user_data: &[u8],
        checksum: bool,
    ) -> Result<()> {
        self.sync_checksum = checksum;
        if let Some(seg) = self.alloc_seg {
            let s = self.sega.segment(seg);
            if !s.is_finalized()
                && (s.alloc_pos() as u64 > s.first_write_pos() || !user_data.is_empty())
            {
                let pos_before = s.alloc_pos();
                let written = self.segment_sync(seg, st, user_data)?;
                self.count_sync(pos_before, s.alloc_pos());
                self.sega.add_bytes_written(self.session_num, written);
                // the sync header's padding is reclaimable
                self.count_unused(seg, s.alloc_pos() - pos_before);
            }
        }
        self.drain_dirty_segments(st, user_data)?;
        self.sega.sync_roots_and_data(st)
    }

    /// Counts `bytes` of segment `seg` as freed that hold no object: a sync
    /// header of this session with its padding, or the end of a segment this
    /// session has done with. In the compactor's session, while it runs, they
    /// are what its copying left unused, and are recorded as that: the header
    /// that ends a pass, and the end of a segment the next copy did not fit
    /// in. A copy of the segment would leave the like again
    /// (`Allocator::segment_freed_to_gain`). Not recorded, and so freed space
    /// like any other:
    ///
    /// * a writer's: its segment holds a sync header for every commit, and a
    ///   copy of it holds one;
    /// * what a session leaves that has ended (`finish`): the end of the
    ///   segment it was filling, where nothing was refused, and of any other
    ///   it had not synced yet. A copy of what such a segment holds into a
    ///   segment that is being filled gives the rest back;
    /// * an end of half a segment or more. An object of more than half a
    ///   segment was refused there, and what lies before the end is less than
    ///   the end: copied into the room another segment has, it gives the end
    ///   back (13 MiB of small objects, closed by one of 20 MiB, kept 19 MiB
    ///   for as long as one of them lived). The passes end all the same: it
    ///   takes an object of more than half a segment to leave such an end,
    ///   and that object is then in a segment whose own end is under half
    ///   and recorded, so nothing brings it past a second time.
    fn count_unused(&self, seg: u32, bytes: u32) {
        if self.background && !self.ended && bytes < SEG / 2 {
            self.sega.add_space_left_by_a_copy(seg, bytes);
        } else {
            self.sega.add_freed_space(seg, bytes);
        }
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
            self.count_sync(pos_before, s.alloc_pos());
            self.sega.add_bytes_written(self.session_num, written);
            if written > 0 {
                // the sync header this pass wrote
                let last = s.last_aheader_pos() as usize;
                let header = self.sega.segs_region().read::<AllocHeader>(s.base() + last);
                self.count_unused(seg, header.size());
                // a small terminal header (the partial-segment case): the unused
                // tail behind it is reclaimable too, counted once
                let wrote_fall_through_terminal = was_partial_finalized
                    && s.is_read_only()
                    && s.alloc_pos() == pos_before + GRAIN
                    && header.size() == GRAIN;
                if wrote_fall_through_terminal {
                    let tail_start = pos_before + GRAIN;
                    if (tail_start as u64 + SEGMENT_FOOTER_SIZE) < SEGMENT_SIZE {
                        self.count_unused(seg, SEG - SEGMENT_FOOTER_SIZE as u32 - tail_start);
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
        if self.sync_checksum {
            // XXH3 of everything from the previous sync header's end up to this
            // header's checksum field (`checksum_offset()`: its last 8 bytes)
            let from = s.base() + start_checksum_pos as usize;
            let to = at + SYNC_CHECKSUM_OFFSET;
            // SAFETY: `[from, to)` lies in this session's own segment below its
            // allocation position plus the header just written; nothing else
            // writes there (objects before `pos` are complete, and those other
            // sessions can reach are immutable), and no `&mut` to it is alive
            // (`&self` here is reached from `&mut self` callers only).
            let bytes = unsafe { segs.slice(from, to - from) };
            segs.write::<u64>(to, crate::alloc_header::xxh3_64(bytes));
        }
        s.set_last_aheader_pos(pos);
    }

    /// `RuntimeConfig::write_protect_on_commit` of this open.
    fn write_protect(&self) -> bool {
        self.sega.config_rw().write_protect_on_commit != 0
    }
    /// C++ `segment::require_header_room`: before a sync header of `size`
    /// bytes is written at `alloc_pos`, the header (68 bytes, its checksum
    /// last) and its whole region lie before the footer. A real check: a header
    /// that ran into the footer overwrote the allocation position, and a store
    /// that died then lost the segment at the next recovery.
    fn require_header_room(alloc_pos: u32, size: u32) -> Result<()> {
        if size < 68 || alloc_pos as u64 + size as u64 > SEGMENT_END_POS {
            return Err(Error::corrupt(format!(
                "a sync header of {size} bytes at position {alloc_pos} does not fit before the \
                 segment's footer: the segment was written past the room it keeps for its \
                 closing header"
            )));
        }
        Ok(())
    }
    /// Whole pages, for the protection and for the flush alike: `from` is a
    /// page boundary, and the end is rounded up to one. (A sync that pads ends
    /// on a page boundary. One that flushes without padding would flush the
    /// page its header lies in as it is now, and the next sync would flush
    /// that page again with what was written to it since.)
    fn protect_and_flush(
        &mut self,
        seg: u32,
        from: u32,
        len: u64,
        st: SyncType,
        protects: bool,
    ) -> Result<()> {
        if !(protects || st.flushes_pages()) || len == 0 {
            return Ok(());
        }
        let page = os_page_size() as u64;
        debug_assert!(from as u64 % page == 0);
        let len =
            ((from as u64 + len).next_multiple_of(page).min(SEGMENT_SIZE) - from as u64) as usize;
        let offset = seg as usize * SEGMENT_SIZE as usize + from as usize;
        let segs = self.sega.segs_file();
        if protects {
            self.sega
                .flushed("mprotect of a sync", segs.protect(offset, len, false))?;
            self.sega.set_protected();
        }
        if st.flushes_pages() {
            self.sega
                .flushed("msync of a sync", segs.msync(offset, len))?;
        }
        Ok(())
    }

    /// `mapped_memory::segment::sync`. Returns the bytes made read-only (or the
    /// size of a marker header that made none).
    ///
    /// The positions are stored before the range is protected and flushed (a
    /// sync that closes the segment protects and flushes its footer, where
    /// they are kept). So a failed flush leaves a range that says it is
    /// synced and is not: that failure is the store's from then on
    /// ([`Allocator::flush_failure`]), and no sync is tried again, here or
    /// anywhere (gofractally/psitri#64: a second sync found nothing new and
    /// reported success).
    fn segment_sync(&mut self, seg: u32, st: SyncType, user_data: &[u8]) -> Result<u64> {
        self.sega.check_flushes()?;
        let s = self.sega.segment(seg);
        let page = os_page_size() as u32;
        let alloc_pos = s.alloc_pos();
        let cur_fwp_pos = s.first_write_pos() as u32; // SEG for a wholly read-only segment
        let wholly_read_only = s.is_read_only();
        // What this sync does, decided once (as in C++, where the switch can
        // change under a running sync): whether it pads and whether it
        // protects are one answer, used for both.
        let protects = st.protects_pages(self.write_protect());
        // A sync header is 68 bytes, its checksum last. A segment that is still
        // written keeps room for the header that will close it. Every header
        // written while the segment stays open must keep that: a marker (one
        // grain, for a commit that wrote nothing but has root information) is
        // written only where a whole grain is left behind it for the closing
        // header. Where it is not, this header is the closing one: the segment
        // is closed and the header written below, to the end of the usable
        // space. (A marker in the last grains left the next header 64 bytes: it
        // ran 4 bytes into the footer, over the allocation position.)
        let nothing_new = wholly_read_only || alloc_pos <= cur_fwp_pos;
        let wants_marker =
            nothing_new && !user_data.is_empty() && !s.is_finalized() && !wholly_read_only;
        let closes_instead = wants_marker && (alloc_pos + 2 * GRAIN) as u64 > SEGMENT_END_POS;
        if closes_instead {
            // (checked before the segment is closed: a refusal leaves it as it was)
            Self::require_header_room(alloc_pos, SEGMENT_END_POS as u32 - alloc_pos)?;
            s.set_close_time(now_msec().max(1)); // finalize()
        }
        if nothing_new && !closes_instead {
            if wants_marker {
                // nothing new to protect, but the commit's root information must
                // be in the segment: a marker header of one grain
                Self::require_header_room(alloc_pos, GRAIN)?;
                self.write_sync_header(seg, alloc_pos, GRAIN, user_data);
                s.set_alloc_pos(alloc_pos + GRAIN);
                self.count_allocated(GRAIN);
                if st.flushes_pages() {
                    let page_pos = alloc_pos & !(page - 1);
                    self.sega.flushed(
                        "msync of a sync",
                        self.sega.segs_file().msync(
                            seg as usize * SEGMENT_SIZE as usize + page_pos as usize,
                            page as usize,
                        ),
                    )?;
                }
                return Ok(GRAIN as u64);
            }
            if !s.is_finalized() || wholly_read_only {
                return Ok(0);
            }
            // finalized with nothing unsynced: the terminal header of one grain
            Self::require_header_room(alloc_pos, GRAIN)?;
            self.write_sync_header(seg, alloc_pos, GRAIN, user_data);
            s.set_alloc_pos(alloc_pos + GRAIN);
            self.count_allocated(GRAIN);
            s.set_first_write_pos(SEG);
            // (a boundary left mid-page by a sync without protection: the page
            // it is in holds only committed data below it, and is protected whole)
            let from = cur_fwp_pos & !(page - 1);
            self.protect_and_flush(seg, from, SEGMENT_SIZE - from as u64, st, protects)?;
            return Ok(SEGMENT_SIZE - cur_fwp_pos as u64);
        }
        // Where this sync ends. A sync that protects pages
        // (`write_protect_on_commit`, or the level `Mprotect`) ends at the next
        // page boundary at least 64 bytes on: only whole pages can be
        // protected, so what follows must start on a new one (positions are
        // whole grains, so that leaves the 68-byte header a grain or more). A
        // sync that protects nothing, whether it flushes or not, has no reason
        // to: its header takes one grain and allocation goes on right behind it.
        let mut next_pos = if protects {
            (alloc_pos + 64).next_multiple_of(page)
        } else {
            alloc_pos + GRAIN
        };
        // Nothing fits behind this header (a segment that is still written
        // keeps one grain for its last header): the segment is full. It is
        // closed, and wholly read-only from here on.
        let fills = !s.is_finalized() && (next_pos + GRAIN) as u64 > SEGMENT_END_POS;
        if s.is_finalized() || fills {
            next_pos = SEG;
        }
        let new_alloc_pos = next_pos.min(SEGMENT_END_POS as u32);
        // (before the segment is closed: a refusal leaves it as it was)
        Self::require_header_room(alloc_pos, new_alloc_pos.saturating_sub(alloc_pos))?;
        if fills {
            s.set_close_time(now_msec().max(1)); // finalize()
        }
        self.write_sync_header(seg, alloc_pos, new_alloc_pos - alloc_pos, user_data);
        s.set_first_write_pos(next_pos);
        s.set_alloc_pos(new_alloc_pos);
        self.count_allocated(new_alloc_pos - alloc_pos);
        // (rounded down to its page: see the terminal case above)
        let from = cur_fwp_pos & !(page - 1);
        self.protect_and_flush(seg, from, (next_pos - from) as u64, st, protects)?;
        Ok((next_pos - cur_fwp_pos) as u64) // what this sync closed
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
        self.release_read_lock();
        self.sega
            .return_claims(core::mem::take(&mut self.seg_promises));
        self.sega.end_session(self.session_num);
        r
    }

    // ── what the compactor's session does (allocator.cpp, compact_segment) ──────

    /// `try_ensure_background_space(bytes)`: whether the session can allocate
    /// `bytes` now, taking even the last segments of a store that cannot grow
    /// (the compactor's reserve). Never refuses a writer anything it had: the
    /// compactor gives back more than it takes.
    pub(crate) fn try_ensure_background_space(&mut self, bytes: u64) -> Result<bool> {
        self.background = true;
        if self.alloc_seg.is_some() && self.current_allocation_capacity() as u64 >= bytes {
            return Ok(true);
        }
        let want = Self::segments_for(bytes);
        if !self.sega.claim_segments(self.seg_promises, want)? {
            return Ok(false);
        }
        self.seg_promises = self.seg_promises.max(want);
        Ok(true)
    }
    /// The first half of `alloc_data_vage(size, vage, type, address_seq)`:
    /// where `size` bytes of the active segment would go, for a copy of an
    /// object that exists (a compactor's: the same address and sequence).
    /// Nothing is claimed and nothing is written: the bytes lie behind the
    /// segment's allocation position, where no scan and no reader looks, until
    /// [`AllocatorSession::publish_reserved`].
    ///
    /// (The C++ `allocator_session::reserve_copy` / `publish_copy`. Before it
    /// had them, the C++ wrote the header and advanced the position first and
    /// filled in the content afterwards, and so did this port.) A process that
    /// dies in between then leaves, inside
    /// the allocated range of the newest segment, a header that carries a live
    /// object's address and sequence in front of bytes that are not its
    /// content yet. An app-crash recovery does not look (the control block
    /// still points at the original); but a later rebuild of the control
    /// blocks from the segments (`full_verify`) tells two copies of one
    /// sequence apart by the age of their segments and takes that one. So here
    /// the copy is completed first and published whole.
    pub(crate) fn reserve_for_copy(&mut self, size: u32) -> Result<usize> {
        debug_assert!(size % GRAIN == 0);
        let seg = self.reserve_data_space(size)?;
        let s = self.sega.segment(seg);
        Ok(s.base() + s.alloc_pos() as usize)
    }
    /// The second half: the `size` bytes at `offset` (from
    /// [`AllocatorSession::reserve_for_copy`], now a complete object with its
    /// header) become part of the active segment.
    pub(crate) fn publish_reserved(&mut self, offset: usize, size: u32, vage: u64) {
        let seg = self.alloc_seg.expect("reserve_for_copy gave the offset");
        let s = self.sega.segment(seg);
        let pos = s.alloc_pos();
        debug_assert!(s.base() + pos as usize == offset);
        s.age_add(size, vage);
        s.set_alloc_pos(pos + size);
        self.count_allocated(size);
    }
    /// `unalloc(size)`: gives back the last allocation of the active segment
    /// (a copy the compactor made and could not publish). False when the session
    /// has no active segment or the allocation is not its last. (The bytes
    /// stay counted as allocated: [`crate::session_io`] says why.)
    pub(crate) fn unalloc(&mut self, offset: usize, size: u32) -> bool {
        let Some(seg) = self.alloc_seg else {
            return false;
        };
        let s = self.sega.segment(seg);
        let pos = s.alloc_pos();
        if pos < size || s.base() + (pos - size) as usize != offset || s.is_finalized() {
            return false;
        }
        s.set_alloc_pos(pos - size);
        true
    }
    /// `record_freed_space(obj)`.
    pub(crate) fn record_freed_space(&self, offset: usize, size: u32) {
        self.sega
            .add_freed_space((offset as u64 / SEGMENT_SIZE) as u32, size);
    }
}

impl Drop for AllocatorSession<'_> {
    fn drop(&mut self) {
        let _ = self.finish_impl();
    }
}
