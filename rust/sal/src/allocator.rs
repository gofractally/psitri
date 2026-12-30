//! `sal/allocator.hpp` and `src/allocator.cpp`: a store's files, its roots, the
//! resolution of a `ptr_address` to an object, and, for a writer, the segments.
//!
//! # Threads
//!
//! An [`Allocator`] opened for writing is shared (`&Allocator`, it is `Sync`) by
//! the sessions of any number of threads: one [`crate::AllocatorSession`] per
//! thread that reads or writes, and the session of the compactor thread
//! ([`crate::compactor`]). What they share is, as in C++:
//!
//! * atomics in the mapped files (control blocks, free maps, segment metadata,
//!   the read locks and the queue of emptied segments, the root records);
//! * the bytes of objects, which are immutable once another session can reach
//!   them (see [`Reader::resolve`]);
//! * process-local locks: one reader-writer lock per root for the load-and-retain
//!   of [`crate::AllocatorSession::get_root`] against a commit's exchange
//!   (`_root_object_mutex`), one mutex per root for its one writer
//!   (`_write_mutex`), and one mutex for the segment provider's work.
//!
//! Of the C++ background threads there is the compactor. There is no segment
//! provider thread (a session that needs a segment takes a free one, or grows the
//! file, under the provider mutex; recycled segments are taken off the read-lock
//! queue at the same moment, and the segment handed out is pinned there while a
//! pinned cache is configured) and no release thread (the last reference to an
//! object destroys it at once, on the releasing thread). The read cache's sweep
//! runs when the read cache is on ([`crate::read_cache`]).
//!
//! Files of a store directory (C++ `allocator::allocator`):
//!
//! | file | what |
//! |---|---|
//! | `header` | `mapped_memory::allocator_state`: the layout stamp and the allocator's process-shared state |
//! | `roots` | 1,024 [`RootObjectRecord`]s |
//! | `segs` | the segments, 32 MiB each; an object is at `location.absolute_address()` |
//! | `ptrs/` | the control blocks ([`crate::control_block_alloc`]) |
//! | `iref/` | the Large Engine's per-range share counters (not read) |
//! | `shutdown` | the shutdown record ([`crate::shutdown_record`]) |
//! | `types.bin` | the object types the store was written with |
//! | `session_ops.bin` | operations by kind, a row per session ([`crate::health`]) |

use crate::alloc_header::{AllocHeader, HeaderType};
use crate::block_allocator::BlockAllocator;
use crate::config::{RuntimeConfig, SyncType, GB, MAX_DATABASE_SIZE, MB, SEGMENT_SIZE};
use crate::control_block::ControlBlockData;
use crate::control_block_alloc::ControlBlockAlloc;
use crate::error::{Error, Result, StorageBound};
use crate::health::{HealthLimitKind, HealthReader, HealthShared, SegmentHealth, StoreHealth};
use crate::implicit_ref_pool::ImplicitRefPool;
use crate::mapped_memory::allocator_state as state;
use crate::mapped_memory::read_lock_queue::ReadLockQueue;
use crate::mapped_memory::segment::{os_page_size, Segment, SEGMENT_END_POS};
use crate::mapping::{Mapping, MappingRw, MemRegion};
use crate::numbers::{PtrAddress, TreeId, NULL_PTR_ADDRESS};
use crate::pod;
use crate::shutdown_record::{self, ShutdownState};
use core::mem::{offset_of, size_of};
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};

/// `allocator::root_object_record`: one slot of the `roots` file. Atomics in C++.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct RootObjectRecord {
    /// `tree_id::pack()`: the root's address in the low 32 bits.
    pub tree: u64,
    /// The number of the last commit of this root.
    pub version: u64,
    /// `root_object_check(tree, version)`.
    pub check: u64,
}
// SAFETY: three u64, no padding.
unsafe impl pod::Pod for RootObjectRecord {}
const _: () = assert!(size_of::<RootObjectRecord>() == 24); // static_assert in allocator.hpp
const _: () = assert!(offset_of!(RootObjectRecord, version) == 8);

/// Number of roots: `root_object_array = std::array<root_object_record, 1024>`.
pub const ROOT_COUNT: u32 = 1024;
const ROOTS_BYTES: usize = ROOT_COUNT as usize * size_of::<RootObjectRecord>();

/// `allocator::root_object_check`.
pub const fn root_object_check(packed_tree: u64, root_version: u64) -> u64 {
    let mut x = packed_tree
        ^ (root_version
            .wrapping_add(0x9e37_79b9_7f4a_7c15)
            .wrapping_add(packed_tree << 6)
            .wrapping_add(packed_tree >> 2));
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    if x != 0 {
        x
    } else {
        1
    }
}

/// `types.bin`: "sal-type", then a 128-bit set of the header types the store's
/// writer had registered.
const TYPES_FILE_MAGIC: u64 = 0x7361_6c2d_7479_7065;

/// An object of the store: the bytes of one allocation, `alloc_header` first.
/// Its length is the header's `size()`, checked to lie inside one segment.
#[derive(Clone, Copy)]
pub struct Object<'a> {
    bytes: &'a [u8],
    header_type: HeaderType,
}
impl<'a> Object<'a> {
    /// All bytes of the allocation, header included.
    #[inline(always)]
    pub fn bytes(&self) -> &'a [u8] {
        self.bytes
    }
    #[inline(always)]
    pub fn header_type(&self) -> HeaderType {
        self.header_type
    }
    /// `alloc_header::size()`.
    #[inline(always)]
    pub fn size(&self) -> usize {
        self.bytes.len()
    }
    pub fn header(&self) -> AllocHeader {
        // An Object is only made from bytes that held a header.
        AllocHeader::read(self.bytes).expect("object shorter than its header")
    }
}

/// C++ `object_type_ops`: what the allocator needs to know about the engine's
/// objects. Registered once, when the store is opened for writing
/// (`register_type_ops`). Called from any session's thread, the compactor's
/// included.
pub trait ObjectTypeOps: Send + Sync {
    /// `destroy`: the last reference to `obj` is gone. Give up every reference the
    /// object owns through `ctx`. The object's bytes are still intact; its space is
    /// counted as freed and its control block released when this returns.
    fn destroy(&self, obj: Object<'_>, ctx: &mut DestroyContext<'_>) -> Result<()>;
    /// The header types this engine writes, bit `t` for type `t` (`types.bin`).
    fn registered_types(&self) -> u128;
    /// `compact_size`: the bytes the compactor's copy of `obj` needs: a multiple
    /// of the grain, at least a header, at most `obj.size()`.
    fn compact_size(&self, obj: Object<'_>) -> u32 {
        obj.size() as u32
    }
    /// `compact_to`: writes the content of `obj` into `dst`, whose length is
    /// [`ObjectTypeOps::compact_size`] and whose first 16 bytes already are its
    /// `alloc_header` (the same address, sequence and type, its own size, no
    /// checksum): they must be left as they are. No other object may be read
    /// (the C++ `passive_compact_to`: the compactor's copy is made from the
    /// object's bytes alone). False when the copy could not be made: the object
    /// then stays where it is and its segment is not recycled.
    fn compact_to(&self, obj: Object<'_>, dst: &mut [u8]) -> bool {
        if dst.len() != obj.size() {
            return false;
        }
        dst[AllocHeader::SIZE..].copy_from_slice(&obj.bytes()[AllocHeader::SIZE..]);
        true
    }
    /// The recovery walk (`recovery_hooks::walk`, else `visit_children`): calls
    /// `retain` once for every reference `obj` owns. A node whose branch sets are
    /// shared through the implicit reference pool takes its share of each set
    /// through `ctx` and retains the branches of a set only when it is the set's
    /// first owner, so that a shared set owns its branches once.
    fn recovery_walk(&self, obj: Object<'_>, ctx: &mut RecoveryContext<'_>) -> Result<()>;
    /// `could_be_whole`: recovery asks this of a copy only when the segments
    /// hold another copy of the same address and sequence (one of them is what
    /// a move or a copy-on-write left behind): false when these bytes cannot be
    /// an object of this engine as it was written. A copy that is not whole is
    /// passed over for the other one. The default is what can be said without
    /// knowing the type ([`crate::alloc_header::copy_could_be_whole`]); an
    /// engine that can check a type's structure cheaply adds that.
    fn could_be_whole(&self, obj: Object<'_>) -> bool {
        crate::alloc_header::copy_could_be_whole(obj.bytes())
    }
}

/// What [`ObjectTypeOps::recovery_walk`] reports through.
pub struct RecoveryContext<'a> {
    pub(crate) children: &'a mut Vec<PtrAddress>,
    pub(crate) iref: &'a ImplicitRefPool,
}
impl RecoveryContext<'_> {
    /// One reference `obj` owns.
    pub fn retain(&mut self, child: PtrAddress) {
        self.children.push(child);
    }
    /// `implicit_ref_pool::recovery_retain`: the walk reached one more owner of
    /// the branch set `counter` stands for. True for the first: the caller then
    /// retains the set's branches.
    pub fn rr_retain(&mut self, counter: PtrAddress) -> Result<bool> {
        self.iref.recovery_retain(counter)
    }
}

/// What [`ObjectTypeOps::destroy`] releases through.
pub struct DestroyContext<'a> {
    pending: &'a mut Vec<PtrAddress>,
    iref: &'a ImplicitRefPool,
}
impl DestroyContext<'_> {
    /// `session->release(child)`: the dying object's reference to `child`. Carried
    /// out when `destroy` has returned (the cascade is a loop, not a recursion).
    pub fn release(&mut self, child: PtrAddress) {
        self.pending.push(child);
    }
    /// `session->rr_release(counter)`: gives up one share of a dense node's
    /// per-range counter. True when it was the last: the caller then owns that
    /// range's branches and releases them.
    pub fn rr_release(&mut self, counter: PtrAddress) -> Result<bool> {
        self.iref.release(counter)
    }
}

/// The read cache's settings ([`Allocator::set_read_cache_settings`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ReadCacheSettings {
    /// `enable_read_cache`: reads are sampled and what they find hot is
    /// promoted.
    pub enabled: bool,
    /// `read_cache_window_sec`: not 0.
    pub window_sec: u64,
    /// `max_pinned_cache_size_mb`.
    pub pinned_cache_mb: u64,
}

/// How a store is opened for writing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OpenMode {
    /// Open the store, creating it if the directory holds none.
    CreateOrOpen,
    /// Create a store; an existing one is an error.
    CreateNew,
    /// Open a store that exists.
    OpenExisting,
}

/// The files of a store opened for writing, and what the C++ keeps in process
/// state beside them.
struct ReadWrite {
    segs: BlockAllocator,
    roots: MappingRw,
    header: MappingRw,
    _session_ops: MappingRw,
    iref: ImplicitRefPool,
    cfg: RuntimeConfig,
    ops: Box<dyn ObjectTypeOps>,
    /// The segment provider's state, and the lock under which the segment file
    /// grows and emptied segments come back from the read-lock queue.
    provider: Mutex<Provider>,
    /// Segment pages were made read-only (a sync mode above `none`).
    protected: AtomicBool,
    /// `_corruption_detected`: the compactor found an object that does not match
    /// its checksum; writes are refused from then on.
    corruption_detected: AtomicBool,
    /// Sessions alive (an allocator is not closed under one).
    sessions: AtomicU32,
    /// Held while a segment is compacted (one compaction at a time).
    compaction: Mutex<()>,
    /// Serializes `force_defrag` pause requests so only one defrag is between
    /// pausing and resuming the compactor at a time.
    defrag_serial: Mutex<()>,
    /// Pause handshake with the background compactor for `force_defrag`.
    compactor_pause: Mutex<CompactorPause>,
    compactor_pause_cv: Condvar,
    /// A background compactor thread was started for this open (process
    /// memory: a mapped thread state from an earlier process is not ours).
    compactor_started: AtomicBool,
    /// `_grow_refused`: the filesystem refused the last attempt to add a segment.
    grow_refused: AtomicBool,
    /// `enable_read_cache` as this process goes by it: read by every read of
    /// an object, so kept here beside what a read loads anyway and not read
    /// out of the mapped configuration each time.
    read_cache_on: AtomicBool,
    /// Whether pinned segments are also locked into memory (`mlock`). Off
    /// unless [`Allocator::set_mlock_pinned`] turns it on: a pinned segment
    /// is first of all where new and hot objects are put together.
    mlock_pinned: AtomicBool,
    /// The read cache's settings were changed: the compactor, which owns the
    /// controller's interval, starts it again from the initial difficulty.
    cache_restart: AtomicBool,
    /// Commits that flushed the roots (and, at `fsync` and above, the
    /// segments) to the device: [`Allocator::commit_flushes`].
    commit_flushes: AtomicU64,
    /// `_last_reservation_error`: its errno.
    last_reservation_error: core::sync::atomic::AtomicI32,
    /// The first flush of this store that failed
    /// ([`Allocator::flush_failure`]): set once, never cleared.
    flush_failed: std::sync::OnceLock<FlushFailure>,
    closed: bool,
}

/// Releases the background compactor's pause when `force_defrag` ends.
pub(crate) struct CompactorPauseGuard<'a> {
    alloc: &'a Allocator,
    active: bool,
}
impl Drop for CompactorPauseGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut st = self
            .alloc
            .compactor_pause_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.requested = false;
        self.alloc.compactor_pause_cv().notify_all();
        // Wait for the compactor to leave its parked wait before another
        // pause request can be made; bounded so a stopped thread never blocks.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while st.paused {
            let now = std::time::Instant::now();
            if now >= deadline || !self.alloc.compactor_thread_running() {
                st.paused = false;
                break;
            }
            let (g, _) = self
                .alloc
                .compactor_pause_cv()
                .wait_timeout(
                    st,
                    (deadline - now).min(std::time::Duration::from_millis(50)),
                )
                .unwrap_or_else(|e| e.into_inner());
            st = g;
        }
    }
}

/// State of the `force_defrag` pause handshake with the background compactor.
#[derive(Default)]
struct CompactorPause {
    /// `force_defrag` wants the compactor parked with no active segment.
    requested: bool,
    /// The compactor has released its working segment and is parked.
    paused: bool,
}

/// What [`Error::FlushFailed`] is made of.
struct FlushFailure {
    operation: &'static str,
    path: std::path::PathBuf,
    os_error: i32,
}

/// What the C++ keeps in `mapped_memory::segment_provider` and its provider
/// thread's members.
#[derive(Default)]
pub(crate) struct Provider {
    /// Segments that are nobody's and hold nothing: the provider's free map. Kept
    /// here; in the files a free segment is one whose state word says `free` and
    /// whose footer says nothing is allocated (what `repair_provider_state`
    /// rebuilds the map from on every open).
    free: BTreeSet<u32>,
    /// `_seg_promised`: free segments promised to sessions that announced a write
    /// (`claim_segments`) and have not taken them yet. Nobody else takes a free
    /// segment while no more are free than are promised.
    promised: u64,
    /// The pinned segments (`segment_provider::mlock_segments`): the working
    /// copy of the set the mapped header holds, changed only together with it
    /// and with the segments' `pinned` flags ([`Allocator::set_pinned_locked`]).
    pinned: BTreeSet<u32>,
}

enum Files {
    ReadOnly {
        _segs: Mapping,
        _roots: Mapping,
        _header: Mapping,
        /// The limits [`Allocator::storage`] reports: `max_database_size`,
        /// `min_free_disk_space` and the address space a writer with them
        /// would reserve. From the stored configuration until
        /// [`Allocator::set_reported_limits`] gives the opener's.
        limits: Mutex<(i64, i64, u64)>,
    },
    ReadWrite(Box<ReadWrite>),
}

/// `sal::allocator`: a store's files, its roots, and the resolution of a
/// `ptr_address` to an object. Opened read-only (nothing is written anywhere) or
/// read-write (sessions allocate, count references and commit; see the module
/// documentation for what threads share).
///
/// # `Send` and `Sync`
///
/// Both hold (through the fields: the raw pointers are inside [`MemRegion`] and
/// the mapping types, which state their own reasons). Everything reachable
/// through `&Allocator` is an atomic of a mapped file, a lock, a field that
/// does not change after open, or bytes handed out under the rules of
/// [`Reader::resolve`]. What needs exclusive access (closing, recovery) takes
/// `&mut Allocator`.
pub struct Allocator {
    dir: PathBuf,
    /// The segment file's mapping: its start never moves. For a writer the region
    /// is the whole reservation, of which `segs_len` bytes are the file.
    segs: MemRegion,
    /// Bytes of the segment file that are mapped. Stored (Release) after the file
    /// grew and the new blocks are mapped; loaded (Acquire) to bound every access.
    segs_len: AtomicUsize,
    roots: MemRegion,
    header: MemRegion,
    ptrs: ControlBlockAlloc,
    layout_stamp: u64,
    registered_types: Option<u128>,
    /// `_root_object_mutex`: taken shared around a reader's load of a root record
    /// and the retain of what it names, exclusive around a commit's exchange.
    /// Without it the exchange can come between the two, the committer releases
    /// the old root, and the reader retains a freed object.
    root_object_mutex: Box<[RwLock<()>]>,
    /// `_write_mutex`: held by the one transaction that may write a root.
    write_mutex: Box<[RootWriteLock]>,
    /// What the health figures are read from, shared with every
    /// [`HealthReader`]; retired before the files are unmapped.
    health: Arc<HealthShared>,
    files: Files,
}

/// A handle through which objects are read: `&Allocator` together with the
/// permission to dereference addresses. It is given by
///
/// * a session, which takes its read lock when it hands one out and keeps it
///   until the session is next borrowed mutably
///   ([`crate::AllocatorSession::reader`]): every slice read through the reader
///   borrows the session, so none of them is alive when the lock is given back;
/// * a store opened read-only ([`Allocator::read_only_reader`]), where nothing
///   moves and nothing is recycled.
#[derive(Clone, Copy)]
pub struct Reader<'a> {
    alloc: &'a Allocator,
    /// The address of the object the session is changing in place, which
    /// `resolve` refuses meanwhile (see [`crate::AllocatorSession::modify`]).
    writing: PtrAddress,
    /// The reading session's part in the read cache ([`crate::read_cache`]):
    /// none for a store opened read-only and for the compactor's own reads.
    cache: Option<&'a crate::read_cache::SessionCache<'a>>,
}
impl<'a> Reader<'a> {
    pub(crate) fn new(alloc: &'a Allocator, writing: PtrAddress) -> Self {
        Reader {
            alloc,
            writing,
            cache: None,
        }
    }
    pub(crate) fn sampling(mut self, cache: &'a crate::read_cache::SessionCache<'a>) -> Self {
        self.cache = Some(cache);
        self
    }
    /// The store (roots, statistics). Objects are read through `resolve`.
    #[inline(always)]
    pub fn allocator(&self) -> &'a Allocator {
        self.alloc
    }
    /// The control block word of `address`.
    #[inline(always)]
    pub fn control_block(&self, address: PtrAddress) -> Option<ControlBlockData> {
        self.alloc.ptrs.get(address)
    }
    /// `allocator_session::get_ref`: the object `address` names.
    ///
    /// Checked on every call, so that a damaged file gives an error and not a read
    /// out of bounds: the address has a control block; the block's reference count
    /// is not zero; the object's header lies inside the segment file; its `size()`
    /// is a multiple of 128, not zero, and ends inside the object area of its
    /// segment; and the header carries `address` (every object records the address
    /// it was allocated for). Not checked: the object's checksum.
    ///
    /// # Why the bytes may be held as a slice
    ///
    /// The slice lives as long as the reader's borrow, during which the read lock
    /// is held (or the store is read-only). Two things could change bytes under it:
    ///
    /// * *The segment is recycled and written again.* A segment is recycled only
    ///   after the compactor has redirected every live object out of it and every
    ///   session that held its read lock at that moment has given it back
    ///   ([`crate::mapped_memory`]'s read-lock queue): not while this lock is held.
    /// * *The object is changed in place.* A session changes an object in place
    ///   only when it holds the single reference to it and to every object on the
    ///   path from its working root ([`crate::AllocatorSession::modify`]), so no
    ///   other session can have read the address out of an object it reaches; and
    ///   the changing session's own reader refuses the address meanwhile.
    ///
    /// The second rests on a rule the compiler does not check, the one the C++
    /// rests on: **an address passed to `resolve` was read from a root the session
    /// holds a reference to, or from an object so reached.** An address made up
    /// from a number may name an object another session is building or changing,
    /// and reading it is a data race.
    #[inline(always)]
    pub fn resolve(&self, address: PtrAddress) -> Result<Object<'a>> {
        let Some(cb) = self.alloc.ptrs.get(address) else {
            return Err(self.alloc.bad_address(address, "has no control block"));
        };
        if cb.ref_count() == 0 {
            return Err(self
                .alloc
                .bad_address(address, "names a freed object (reference count 0)"));
        }
        if address == self.writing {
            return Err(self.alloc.bad_address(address, "is being modified"));
        }
        let object = self.alloc.object_at(address, cb.loc().absolute_address())?;
        if let Some(cache) = self.cache {
            cache.sampled_read(self.alloc, address, cb, object.size());
        }
        Ok(object)
    }
}

/// C++ `sal::storage_usage`: where a store stands against its limits
/// ([`Allocator::storage`], the Large Engine's `database::usage()`). The fields
/// have the C++ names and meanings; what this port has no counterpart for is
/// said at the field.
#[derive(Clone, Copy, Debug, Default)]
pub struct StorageUsage {
    /// Length of the segment file (`segs`) now: every segment the store has
    /// taken from the filesystem, whatever it holds.
    pub size_bytes: u64,
    /// The size the store may not exceed just now: the smaller of
    /// `max_database_size` (bounded by the address space reserved at open) and
    /// size + filesystem free space - `min_free_disk_space`.
    pub limit_bytes: u64,
    /// As configured.
    pub max_database_size: u64,
    /// As configured.
    pub min_free_disk_space: u64,
    /// Free space of the filesystem (`statvfs` `f_bavail`).
    pub disk_free_bytes: u64,
    /// False: the filesystem would not say; there is no disk bound then.
    pub disk_free_known: bool,
    /// Which of the two bounds is the smaller, so the one in force.
    pub bound: StorageBound,
    /// The last attempt to add a segment was refused by the filesystem
    /// (cleared when one succeeds).
    pub cannot_grow: bool,
    /// errno of the last refused block reservation, 0 if none since the store
    /// last grew.
    pub last_reservation_error: i32,
    /// False: this filesystem does not reserve blocks; growth only extends the
    /// file.
    pub blocks_reserved: bool,
    /// Segments free with their storage, not promised to any session.
    pub available_segments: i64,
    /// Segments promised to sessions for writes they have announced.
    pub promised_segments: i64,
    /// How many more segments ordinary writes can still be given: available
    /// plus what the store may still grow by, less `reserve_segments`.
    pub ordinary_segments_left: u64,
    /// The same in bytes.
    pub ordinary_bytes_left: u64,
    /// How much of the reserve exists as segments in the file now.
    pub reserve_bytes_held: u64,
    /// Bytes of all the store's files, by their lengths.
    pub store_bytes: u64,
    /// The same by the blocks the filesystem has allocated for them.
    pub store_disk_bytes: u64,
    /// Segments ordinary writes leave alone once the store cannot grow.
    pub reserve_segments: u32,
    /// Segments the limits would still let the store add
    /// (`(limit_bytes - size_bytes) / segment_bytes`).
    pub growable_segments: u64,
    /// The most the segment file can reach in this open.
    pub address_space_bytes: u64,
    /// The size of a segment.
    pub segment_bytes: u64,
    /// C++: writes that failed after they had begun. Always 0 here: the engine
    /// marks the transaction (`must_abort`) and does not count.
    pub refusals_inside_writes: u64,
    /// C++: times the compactor found no segment it could be given. Always 0
    /// here (not counted).
    pub background_deferrals: u64,

    // Not in the C++ struct:
    /// `min(max_database_size, address_space_bytes)`: the configured bound.
    pub configured_bytes: u64,
    /// `available_segments`, as this port named it first.
    pub free_segments: u64,
    /// Segments the store may still grow by as admission counts them
    /// (`_seg_room`): like `growable_segments`, but the reserve may use the
    /// part of the disk margin that is as large as itself.
    pub room_segments: u64,
    /// Control blocks in use.
    pub allocated_objects: u64,
}

fn round_to_page(n: usize) -> usize {
    n.next_multiple_of(os_page_size())
}

/// `steady_clock` in milliseconds (`get_current_time_msec`): what the C++ stamps
/// segments with. Only differences and order matter.
pub(crate) fn now_usec() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    #[cfg(target_os = "macos")]
    let clock = libc::CLOCK_MONOTONIC_RAW;
    #[cfg(not(target_os = "macos"))]
    let clock = libc::CLOCK_MONOTONIC;
    // SAFETY: clock_gettime with a valid timespec.
    unsafe { libc::clock_gettime(clock, &mut ts) };
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1000
}
/// `block_allocator::mlock_limit_bytes`: how much this process may lock into
/// memory (`RLIMIT_MEMLOCK`); `u64::MAX` when it is not limited or not known.
pub(crate) fn mlock_limit_bytes() -> u64 {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid `rlimit` to write to.
    if unsafe { libc::getrlimit(libc::RLIMIT_MEMLOCK, &mut limit) } != 0
        || limit.rlim_cur == libc::RLIM_INFINITY
    {
        return u64::MAX;
    }
    limit.rlim_cur as u64
}

pub(crate) fn now_msec() -> u64 {
    now_usec() / 1000
}
/// C++ `sal::get_current_time_msec`: the store's clock, milliseconds since
/// the machine started. What a segment's virtual age and its sealing time
/// ([`Allocator::segment_sealed_ms`]) are measured on, and the `now_ms` of
/// [`crate::compactor::qualifies`].
pub fn current_time_msec() -> u64 {
    now_msec()
}

impl Allocator {
    /// Opens the store in `dir` for reading. Fails, without having read anything
    /// else, when the `header` file's stamp is not the one the C++ built for this
    /// target writes ([`Error::IncompatibleStore`]); and when the store was not closed cleanly
    /// ([`Error::NotCleanlyClosed`]). Opens every file `O_RDONLY`, maps it
    /// `PROT_READ` and holds a shared lock on it.
    pub fn open_read_only(dir: impl AsRef<Path>) -> Result<Allocator> {
        let dir = dir.as_ref();
        // C++ database::open: "database does not exist" unless `roots` is there.
        if !dir.join("roots").is_file() {
            return Err(Error::io(
                &dir.join("roots"),
                std::io::Error::new(std::io::ErrorKind::NotFound, "database does not exist"),
            ));
        }
        // check_store_format, before any other file is looked at
        let header = Mapping::open_read_only(&dir.join("header"))?;
        let stamp = check_store_format(dir, header.bytes())?;
        // radix_tree::recover_before_use: a read-only open of a store that was not
        // closed cleanly is refused.
        if shutdown_record::read(dir) != ShutdownState::Clean {
            return Err(Error::NotCleanlyClosed {
                path: dir.to_path_buf(),
            });
        }
        let roots = Mapping::open_read_only(&dir.join("roots"))?;
        if roots.len() < ROOTS_BYTES {
            return Err(Error::corrupt(format!(
                "the roots file is {} bytes, smaller than the root table ({ROOTS_BYTES})",
                roots.len()
            )));
        }
        let ptrs = ControlBlockAlloc::open_read_only(&dir.join("ptrs"))?;
        let segs = Mapping::open_read_only(&dir.join("segs"))?;
        segs.advise_random();
        let registered_types = read_types(&dir.join("types.bin"));
        let ptrs_source = ptrs.health_source();
        let health = Arc::new(HealthShared::new(
            header.region(),
            segs.region(),
            MemRegion::EMPTY,
            ptrs_source,
            segs.len() as u64,
        ));
        let this = Allocator {
            dir: dir.to_path_buf(),
            segs: segs.region(),
            segs_len: AtomicUsize::new(segs.len()),
            health,
            roots: roots.region(),
            header: header.region(),
            ptrs,
            layout_stamp: stamp,
            registered_types,
            root_object_mutex: root_locks(),
            write_mutex: write_locks(),
            files: Files::ReadOnly {
                _segs: segs,
                _roots: roots,
                _header: header,
                limits: Mutex::new((0, 0, 0)),
            },
        };
        let stored = this.config();
        this.set_reported_limits(&stored);
        // the limit in force, for the health figures
        let _ = this.evaluate_limits();
        Ok(this)
    }

    /// Opens the store in `dir` for writing, creating it as `mode` says: the C++
    /// `allocator::allocator` with `start_threads_now` false, followed by what
    /// `start_background_threads` does to `types.bin`. Every file is opened
    /// read-write under the exclusive lock the C++ writer takes.
    ///
    /// The caller decides what to make of the `shutdown` record (the engine does,
    /// as in C++): this function does not read it, and does no recovery.
    pub fn open_read_write(
        dir: impl AsRef<Path>,
        cfg: RuntimeConfig,
        mode: OpenMode,
        ops: Box<dyn ObjectTypeOps>,
    ) -> Result<Allocator> {
        let dir = dir.as_ref();
        let exists = dir.join("roots").is_file();
        match mode {
            OpenMode::CreateNew if exists => {
                return Err(Error::InvalidArgument(format!(
                    "a store already exists at {}",
                    dir.display()
                )))
            }
            OpenMode::OpenExisting if !exists => {
                return Err(Error::io(
                    &dir.join("roots"),
                    std::io::Error::new(std::io::ErrorKind::NotFound, "database does not exist"),
                ))
            }
            _ => {}
        }
        std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        // check_store_format: before any file of the store is mapped
        let header_path = dir.join("header");
        let recreate_header = check_store_format_rw(dir, &header_path)?;
        if let Ok(md) = std::fs::metadata(dir.join("roots")) {
            if md.len() != 0 && (md.len() as usize) < ROOTS_BYTES {
                return Err(Error::corrupt(format!(
                    "the roots file is {} bytes, smaller than the root table ({ROOTS_BYTES})",
                    md.len()
                )));
            }
        }
        let ptrs = ControlBlockAlloc::open_read_write(&dir.join("ptrs"))?;
        let iref = ImplicitRefPool::open(&dir.join("iref"))?;
        let segs = BlockAllocator::open(
            &dir.join("segs"),
            SEGMENT_SIZE as usize,
            address_space_segments(dir, &cfg),
        )?;
        let header = MappingRw::open(&header_path, round_to_page(state::NATIVE_STATE_SIZE))?;
        let roots = MappingRw::open(&dir.join("roots"), round_to_page(ROOTS_BYTES))?;
        let session_ops = MappingRw::open(
            &dir.join("session_ops.bin"),
            round_to_page(SESSION_OPS_BYTES),
        )?;
        let h = header.region();
        if recreate_header || header.created() {
            fresh_allocator_state(h);
        }
        if roots.created() {
            // root_object_array(): every record is store(null_tree_id, 0)
            let null = TreeId {
                root: NULL_PTR_ADDRESS,
            }
            .pack();
            for i in 0..ROOT_COUNT as usize {
                let at = i * size_of::<RootObjectRecord>();
                roots.region().atomic_u64(at + 8).store(0, Relaxed);
                roots
                    .region()
                    .atomic_u64(at + 16)
                    .store(root_object_check(null, 0), Relaxed);
                roots.region().atomic_u64(at).store(null, Relaxed);
            }
        }
        reset_session_ops(session_ops.region());
        // types.bin: a store written with a type this engine does not register is
        // not opened (start_background_threads' check); else the union is stored.
        let types_file = dir.join("types.bin");
        let stored = read_types(&types_file);
        let registered = ops.registered_types();
        if let Some(stored) = stored {
            let missing = stored & !registered;
            if missing != 0 {
                return Err(Error::Unsupported(format!(
                    "the store was created with object types (bits {missing:#x}) that this \
                     engine does not register"
                )));
            }
        }
        let merged = stored.unwrap_or(0) | registered;
        let mut types = Vec::with_capacity(24);
        types.extend_from_slice(&TYPES_FILE_MAGIC.to_le_bytes());
        types.extend_from_slice(&(merged as u64).to_le_bytes());
        types.extend_from_slice(&((merged >> 64) as u64).to_le_bytes());
        std::fs::write(&types_file, &types).map_err(|e| Error::io(&types_file, e))?;

        let ptrs_source = ptrs.health_source();
        let health = Arc::new(HealthShared::new(
            h,
            segs.region(),
            session_ops.region(),
            ptrs_source,
            segs.file_size() as u64,
        ));
        let mut this = Allocator {
            dir: dir.to_path_buf(),
            segs: segs.region(),
            segs_len: AtomicUsize::new(segs.file_size()),
            health,
            roots: roots.region(),
            header: h,
            ptrs,
            layout_stamp: state::NATIVE_LAYOUT_STAMP,
            registered_types: Some(merged),
            root_object_mutex: root_locks(),
            write_mutex: write_locks(),
            files: Files::ReadWrite(Box::new(ReadWrite {
                segs,
                roots,
                header,
                _session_ops: session_ops,
                iref,
                cfg,
                ops,
                provider: Mutex::new(Provider::default()),
                protected: AtomicBool::new(false),
                corruption_detected: AtomicBool::new(false),
                sessions: AtomicU32::new(0),
                compaction: Mutex::new(()),
                defrag_serial: Mutex::new(()),
                compactor_pause: Mutex::new(CompactorPause::default()),
                compactor_pause_cv: Condvar::new(),
                compactor_started: AtomicBool::new(false),
                grow_refused: AtomicBool::new(false),
                read_cache_on: AtomicBool::new(cfg.enable_read_cache != 0),
                mlock_pinned: AtomicBool::new(false),
                cache_restart: AtomicBool::new(false),
                commit_flushes: AtomicU64::new(0),
                last_reservation_error: core::sync::atomic::AtomicI32::new(0),
                flush_failed: std::sync::OnceLock::new(),
                closed: false,
            })),
        };
        this.store_config(&cfg);
        this.health.set_max_database_size(cfg.max_database_size);
        this.reset_process_state();
        // (zeroed at open like the sessions' bytes written; and what this open
        // asked for and was granted of address space, for the health figures)
        {
            let (asked, granted) = {
                let segs = &this.rw().segs;
                (segs.address_space_asked(), segs.address_space_granted())
            };
            h.atomic_u64(state::OFFSET_COMPACTOR_BYTES_COPIED)
                .store(0, Relaxed);
            h.atomic_u64(state::OFFSET_ADDRESS_SPACE_ASKED)
                .store(asked, Relaxed);
            h.atomic_u64(state::OFFSET_ADDRESS_SPACE_GRANTED)
                .store(granted, Relaxed);
        }
        this.repair_provider_state();
        if let Files::ReadWrite(rw) = &this.files {
            rw.segs.advise_random();
        }
        // the limit in force, for the health figures (they do not ask the filesystem)
        let _ = this.evaluate_limits();
        Ok(this)
    }

    fn rw(&self) -> &ReadWrite {
        match &self.files {
            Files::ReadWrite(rw) => rw,
            Files::ReadOnly { .. } => panic!("the store is open read-only"),
        }
    }
    fn rw_mut(&mut self) -> &mut ReadWrite {
        match &mut self.files {
            Files::ReadWrite(rw) => rw,
            Files::ReadOnly { .. } => panic!("the store is open read-only"),
        }
    }
    /// For a store opened read-only: the limits [`Allocator::storage`] reports
    /// are those of `cfg` (`max_database_size`, `min_free_disk_space`), as the
    /// C++ read-only open reports the limits of the configuration it was
    /// given. Nothing is written, and nothing is enforced: a read-only store
    /// does not grow. No effect on a store opened for writing (its limits are
    /// the ones it was opened with).
    pub fn set_reported_limits(&self, cfg: &RuntimeConfig) {
        if let Files::ReadOnly { limits, .. } = &self.files {
            let address_space = address_space_segments(&self.dir, cfg) as u64 * SEGMENT_SIZE;
            *limits.lock().unwrap_or_else(|e| e.into_inner()) = (
                cfg.max_database_size,
                cfg.min_free_disk_space,
                address_space,
            );
            self.health.set_max_database_size(cfg.max_database_size);
        }
    }
    /// Whether the store was opened read-only.
    pub fn read_only(&self) -> bool {
        matches!(self.files, Files::ReadOnly { .. })
    }
    /// A reader of a store that was opened read-only: nothing moves and nothing is
    /// recycled there, so no read lock is needed. `None` for a store opened for
    /// writing, whose objects are read through a session
    /// ([`crate::AllocatorSession::reader`]).
    pub fn read_only_reader(&self) -> Option<Reader<'_>> {
        self.read_only()
            .then(|| Reader::new(self, NULL_PTR_ADDRESS))
    }
    fn provider(&self) -> MutexGuard<'_, Provider> {
        // A panic while the lock was held leaves the set as it was after the last
        // completed insert or removal: usable.
        self.rw().provider.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(crate) fn compaction_lock(&self) -> MutexGuard<'_, ()> {
        self.rw()
            .compaction
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }
    /// Held by `force_defrag` across its whole pause/defragment/resume run.
    pub(crate) fn defrag_serial(&self) -> MutexGuard<'_, ()> {
        self.rw()
            .defrag_serial
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }
    fn compactor_pause_mutex(&self) -> &Mutex<CompactorPause> {
        &self.rw().compactor_pause
    }
    fn compactor_pause_cv(&self) -> &Condvar {
        &self.rw().compactor_pause_cv
    }
    /// Whether the background compactor thread started for this open is still
    /// marked running in the mapped header.
    fn compactor_thread_running(&self) -> bool {
        self.rw().compactor_started.load(Relaxed)
            && self
                .header
                .atomic_u8(state::OFFSET_COMPACT_THREAD_STATE)
                .load(Relaxed)
                != 0
    }
    pub(crate) fn mark_compactor_started(&self) {
        self.rw().compactor_started.store(true, Relaxed);
    }
    /// The compactor thread's side of the `force_defrag` handshake: true while
    /// a defrag has asked it to park.
    pub(crate) fn compactor_pause_requested(&self) -> bool {
        self.compactor_pause_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .requested
    }
    /// The compactor has released its working segment: tell the waiting
    /// `force_defrag`, if the request is still there. False when the request
    /// went away first (nothing to wait for).
    pub(crate) fn compactor_mark_paused(&self) -> bool {
        let mut st = self
            .compactor_pause_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !st.requested {
            return false;
        }
        st.paused = true;
        self.compactor_pause_cv().notify_all();
        true
    }
    /// While a defrag holds the pause request, the compactor waits here (no
    /// compaction lock held, no active segment). `keep_going` is polled so a
    /// stopping thread can leave. Returns false when the thread is stopping.
    pub(crate) fn compactor_wait_while_paused(&self, keep_going: impl Fn() -> bool) -> bool {
        let mut st = self
            .compactor_pause_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while st.requested {
            if !keep_going() {
                st.paused = false;
                self.compactor_pause_cv().notify_all();
                return false;
            }
            let (g, _) = self
                .compactor_pause_cv()
                .wait_timeout(st, std::time::Duration::from_millis(5))
                .unwrap_or_else(|e| e.into_inner());
            st = g;
        }
        st.paused = false;
        self.compactor_pause_cv().notify_all();
        true
    }
    /// Ask the background compactor thread, if it is running, to park with no
    /// active segment and wait until it has. The returned guard releases it on
    /// drop (also on error). The caller holds [`Allocator::defrag_serial`].
    pub(crate) fn pause_compactor_for_defrag(&self) -> Result<CompactorPauseGuard<'_>> {
        let mut st = self
            .compactor_pause_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !self.compactor_thread_running() {
            return Ok(CompactorPauseGuard {
                alloc: self,
                active: false,
            });
        }
        st.requested = true;
        self.compactor_pause_cv().notify_all();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if st.paused {
                return Ok(CompactorPauseGuard {
                    alloc: self,
                    active: true,
                });
            }
            if !self.compactor_thread_running() {
                st.requested = false;
                st.paused = false;
                self.compactor_pause_cv().notify_all();
                return Ok(CompactorPauseGuard {
                    alloc: self,
                    active: false,
                });
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                st.requested = false;
                st.paused = false;
                self.compactor_pause_cv().notify_all();
                return Err(Error::InvalidArgument(
                    "force_defrag: the compactor thread did not become idle".into(),
                ));
            }
            let (g, _) = self
                .compactor_pause_cv()
                .wait_timeout(
                    st,
                    (deadline - now).min(std::time::Duration::from_millis(50)),
                )
                .unwrap_or_else(|e| e.into_inner());
            st = g;
        }
    }
    pub(crate) fn read_lock_queue(&self) -> ReadLockQueue {
        ReadLockQueue::new(self.header)
    }
    /// The bytes of the segment file that are mapped.
    #[inline(always)]
    pub(crate) fn segs_len(&self) -> usize {
        self.segs_len.load(Acquire)
    }

    /// `_mapped_state->_config = cfg`, field by field (the padding is left zero),
    /// and `configure_cache`.
    fn store_config(&self, cfg: &RuntimeConfig) {
        use crate::config::RuntimeConfig as C;
        let h = self.header;
        let at = state::OFFSET_CONFIG;
        h.fill(at, size_of::<C>(), 0);
        h.write::<u8>(at + offset_of!(C, read_only), cfg.read_only);
        h.write::<u64>(
            at + offset_of!(C, max_pinned_cache_size_mb),
            cfg.max_pinned_cache_size_mb,
        );
        h.write::<u64>(
            at + offset_of!(C, read_cache_window_sec),
            cfg.read_cache_window_sec,
        );
        h.write::<u8>(at + offset_of!(C, enable_read_cache), cfg.enable_read_cache);
        h.write::<u32>(at + offset_of!(C, sync_mode), cfg.sync_mode as u32);
        h.write::<u8>(
            at + offset_of!(C, write_protect_on_commit),
            cfg.write_protect_on_commit,
        );
        h.write::<u8>(
            at + offset_of!(C, checksum_on_commit),
            cfg.checksum_on_commit,
        );
        h.write::<u8>(
            at + offset_of!(C, checksum_on_compact),
            cfg.checksum_on_compact,
        );
        h.write::<u8>(
            at + offset_of!(C, update_checksum_on_upsert),
            cfg.update_checksum_on_upsert,
        );
        h.write::<u8>(
            at + offset_of!(C, validate_checksum_on_compact),
            cfg.validate_checksum_on_compact,
        );
        h.write::<u8>(
            at + offset_of!(C, update_checksum_on_compact),
            cfg.update_checksum_on_compact,
        );
        h.write::<u8>(
            at + offset_of!(C, update_checksum_on_modify),
            cfg.update_checksum_on_modify,
        );
        h.write::<u8>(
            at + offset_of!(C, compact_pinned_unused_threshold_mb),
            cfg.compact_pinned_unused_threshold_mb,
        );
        h.write::<u8>(
            at + offset_of!(C, compact_unpinned_unused_threshold_mb),
            cfg.compact_unpinned_unused_threshold_mb,
        );
        h.write::<i64>(at + offset_of!(C, max_database_size), cfg.max_database_size);
        h.write::<i64>(
            at + offset_of!(C, min_free_disk_space),
            cfg.min_free_disk_space,
        );
        h.write::<u64>(
            state::cache_difficulty::TOTAL_CACHE_SIZE,
            cfg.max_pinned_cache_size_mb.wrapping_mul(MB),
        );
        h.write::<u64>(
            state::cache_difficulty::FREQUENCY_WINDOW_MS,
            cfg.read_cache_window_sec.wrapping_mul(1000),
        );
    }

    /// `session_data::reset_process_state` and
    /// `read_lock_queue::reset_all_session_locks`: no session of an earlier owner
    /// is alive.
    fn reset_process_state(&self) {
        use state::{read_lock_queue as rlq, session_data as sd};
        let h = self.header;
        h.atomic_u64(sd::FREE_SESSIONS).store(!0, Relaxed);
        for i in 0..sd::SESSION_CAP {
            let (push, read) = sd::positions(1 << 20);
            let q = sd::RCACHE_QUEUE + i * sd::RCACHE_QUEUE_SIZE;
            h.atomic_u64(q + read).store(0, Relaxed);
            h.atomic_u64(q + push).store(0, Relaxed);
            let (push, read) = sd::positions(1 << 17);
            let q = sd::RELEASE_QUEUE + i * sd::RELEASE_QUEUE_SIZE;
            h.atomic_u64(q + read).store(0, Relaxed);
            h.atomic_u64(q + push).store(0, Relaxed);
            h.write::<u32>(
                sd::DIRTY_SEGMENTS + i * sd::DIRTY_SEGMENTS_SIZE + 4096 * 4,
                0,
            );
            h.write::<u32>(sd::SESSION_SEG_SEQ + i * 4, 0);
            h.write::<u64>(sd::TOTAL_BYTES_WRITTEN + i * 8, 0);
        }
        let _ = rlq::SESSION_LOCKS;
        self.read_lock_queue().reset_all_session_locks();
    }

    pub(crate) fn meta_flags(&self, seg: u32) -> &AtomicU32 {
        use state::segment_meta as m;
        self.header
            .atomic_u32(state::OFFSET_SEGMENT_DATA + seg as usize * m::SIZE + m::FLAGS)
    }
    pub(crate) fn meta_freed(&self, seg: u32) -> &AtomicU32 {
        use state::segment_meta as m;
        self.header
            .atomic_u32(state::OFFSET_SEGMENT_DATA + seg as usize * m::SIZE + m::FREED_SPACE)
    }
    pub(crate) fn meta_vage(&self, seg: u32) -> &AtomicU64 {
        use state::segment_meta as m;
        self.header
            .atomic_u64(state::OFFSET_SEGMENT_DATA + seg as usize * m::SIZE + m::VAGE)
    }
    /// `segment_meta::enter`: moves the segment to a state of its life cycle,
    /// keeping `pinned`.
    pub(crate) fn meta_enter(&self, seg: u32, new_state: u32) {
        use state::segment_meta::PINNED;
        let flags = self.meta_flags(seg);
        let mut cur = flags.load(Relaxed);
        while let Err(now) =
            flags.compare_exchange_weak(cur, (cur & PINNED) | new_state, Release, Relaxed)
        {
            cur = now;
        }
    }
    pub(crate) fn segment(&self, seg: u32) -> Segment {
        Segment::new(self.segs, seg)
    }
    /// Number of segments in the `segs` file.
    pub fn segment_count(&self) -> u64 {
        self.segs_len() as u64 / SEGMENT_SIZE
    }
    /// `segment_meta::may_compact`: read-only and in no other state. (Acquire: the
    /// state word hands the segment from its session to the compactor; see
    /// `meta_enter`.)
    pub(crate) fn may_compact(&self, seg: u32) -> bool {
        self.meta_flags(seg).load(Acquire) & !state::segment_meta::PINNED
            == state::segment_meta::READ_ONLY
    }

    /// `provider_process_recycled_segments`: segments the compactor emptied and
    /// queued come back as free, once no session that held its read lock when
    /// they were queued still holds it. A segment that comes back has no reader
    /// left: its footer is made writable again (it was synced, so its pages are
    /// read-only when a sync mode protects them) and says "nothing allocated",
    /// its state word says `free`.
    ///
    /// The C++ provider thread also gives the segment's blocks back to the
    /// filesystem (`punch_hole`) while the store can still grow; this port keeps
    /// them (what the C++ does on a store that cannot grow) and reuses the
    /// segment of the lowest number first.
    ///
    /// Once a flush of the store has failed, no segment comes back: what the
    /// device holds may still name what is in one the store has given up.
    fn provider_process_recycled_segments(&self, p: &mut Provider) -> Result<()> {
        if self.flush_failure().is_some() {
            return Ok(());
        }
        let q = self.read_lock_queue();
        let count = self.segment_count();
        let mut segs = [0u32; 256];
        loop {
            let available = q.available_to_pop() as usize;
            if available == 0 {
                return Ok(());
            }
            let n = q.pop_recycled_segments(&mut segs[..available.min(256)]);
            for &seg in &segs[..n] {
                if (seg as u64) >= count {
                    continue;
                }
                if self.rw().protected.load(Relaxed) {
                    self.rw().segs.protect(
                        seg as usize * SEGMENT_SIZE as usize,
                        SEGMENT_SIZE as usize,
                        true,
                    )?;
                }
                self.segment(seg).set_alloc_pos(0);
                self.meta_enter(seg, state::segment_meta::FREE);
                // emptied: what was freed in it described its last use
                self.meta_freed(seg).store(0, Relaxed);
                p.free.insert(seg);
            }
            if n == 0 {
                return Ok(());
            }
        }
    }
    /// Takes emptied segments off the read-lock queue (see
    /// `provider_process_recycled_segments`): the compactor calls it between
    /// segments, so that what it emptied is reusable before a writer needs it.
    pub(crate) fn recycle_segments(&self) -> Result<()> {
        let mut p = self.provider();
        self.unpin_excess_locked(&mut p);
        self.provider_process_recycled_segments(&mut p)
    }

    /// How many segments may be pinned: the pinned cache's budget
    /// (`max_pinned_cache_size_mb`, loaded each time: it can be changed while
    /// the store is open) in segments; while pinned segments are locked into
    /// memory, no more than the process may lock (`RLIMIT_MEMLOCK`).
    pub(crate) fn pinned_segment_limit(&self) -> usize {
        use crate::config::RuntimeConfig as C;
        let mut mb = self
            .header
            .atomic_u64(state::OFFSET_CONFIG + offset_of!(C, max_pinned_cache_size_mb))
            .load(Relaxed);
        if self.rw().mlock_pinned.load(Relaxed) {
            mb = mb.min(mlock_limit_bytes() / MB);
        }
        (mb / (SEGMENT_SIZE / MB)).min(crate::config::MAX_SEGMENT_COUNT) as usize
    }
    fn segment_ptr(&self, seg: u32) -> *mut libc::c_void {
        // (in bounds: `seg` is a segment of the file)
        self.segs
            .ptr()
            .wrapping_add(seg as usize * SEGMENT_SIZE as usize) as *mut libc::c_void
    }
    /// `update_segment_pinned_state`: the one place a segment enters or leaves
    /// the pinned set. The header's map, the segment's flag and the working
    /// copy change together, under the provider's lock.
    fn set_pinned_locked(&self, p: &mut Provider, seg: u32, pinned: bool) {
        use state::segment_meta::PINNED;
        let map = crate::mapped_memory::pinned_map::PinnedMap::new(self.header);
        if pinned {
            map.set(seg);
            p.pinned.insert(seg);
            self.meta_flags(seg).fetch_or(PINNED, Relaxed);
        } else {
            map.reset(seg);
            p.pinned.remove(&seg);
            self.meta_flags(seg).fetch_and(!PINNED, Relaxed);
        }
    }
    fn provider_counter(&self, index: usize) -> &AtomicU64 {
        self.header
            .atomic_u64(state::provider::COUNTERS + index * 8)
    }
    /// `mlock` of a segment, counted (`successful_mlock_regions`,
    /// `failed_mlock_regions`). True when it is locked.
    fn lock_segment(&self, seg: u32) -> bool {
        // SAFETY: the range is one whole segment of the mapping.
        let ok = unsafe { libc::mlock(self.segment_ptr(seg), SEGMENT_SIZE as usize) } == 0;
        self.provider_counter(if ok { 0 } else { 1 })
            .fetch_add(1, Relaxed);
        ok
    }
    /// `munlock`, counted (`successful_munlock_regions`, `failed_munlock_regions`).
    fn unlock_segment(&self, seg: u32) {
        // SAFETY: as `lock_segment`.
        let ok = unsafe { libc::munlock(self.segment_ptr(seg), SEGMENT_SIZE as usize) } == 0;
        self.provider_counter(if ok { 2 } else { 3 })
            .fetch_add(1, Relaxed);
    }
    /// The pinning half of `provider_prepare_segment`: a segment about to be
    /// handed to a session is pinned while a pinned cache is configured (every
    /// session, the compactor's too, allocates into pinned segments: what is
    /// new or was just found hot lies together), and the oldest pinned segment
    /// gives way when that makes one too many.
    fn pin_for_use_locked(&self, p: &mut Provider, seg: u32) {
        let limit = self.pinned_segment_limit();
        let locking = self.rw().mlock_pinned.load(Relaxed);
        if limit > 0 {
            if !p.pinned.contains(&seg) {
                if locking && !self.lock_segment(seg) {
                    return; // not locked: not pinned (the C++ rule)
                }
                self.set_pinned_locked(p, seg, true);
                self.unpin_excess_locked(p);
            }
        } else if p.pinned.contains(&seg) {
            if locking {
                self.unlock_segment(seg);
            }
            self.set_pinned_locked(p, seg, false);
        }
    }
    /// `provider_munlock_excess_segments`: while more segments are pinned than
    /// the budget allows, the one whose data is oldest (the smallest virtual
    /// age; a segment still being written has none and is passed over) stops
    /// being pinned. Its objects are not moved: what of them is still read is
    /// promoted again, into a younger pinned segment. With no budget at all,
    /// nothing stays pinned.
    fn unpin_excess_locked(&self, p: &mut Provider) {
        let limit = self.pinned_segment_limit();
        while p.pinned.len() > limit {
            let oldest = p
                .pinned
                .iter()
                .map(|&seg| (self.segment_vage(seg), seg))
                .filter(|&(vage, _)| vage != 0 || limit == 0)
                .min();
            let Some((_, seg)) = oldest else {
                return;
            };
            if self.rw().mlock_pinned.load(Relaxed) {
                self.unlock_segment(seg);
            }
            self.set_pinned_locked(p, seg, false);
            // no longer kept together in memory: read node by node, not in runs
            // SAFETY: the range is one whole segment of the mapping.
            unsafe {
                libc::madvise(
                    self.segment_ptr(seg),
                    SEGMENT_SIZE as usize,
                    libc::MADV_RANDOM,
                )
            };
        }
    }
    /// Whether pinned segments are locked into memory (`mlock`) as well as
    /// being where new and hot objects are placed. Off when a store is opened.
    /// Turning it on locks the segments pinned now (one that cannot be locked
    /// stops being pinned and is counted in `mlock_failures`); turning it off
    /// unlocks them and leaves them pinned.
    pub fn set_mlock_pinned(&self, on: bool) {
        if self.read_only() {
            return;
        }
        let mut p = self.provider();
        if self.rw().mlock_pinned.swap(on, Relaxed) == on {
            return;
        }
        let pinned: Vec<u32> = p.pinned.iter().copied().collect();
        for seg in pinned {
            if !on {
                self.unlock_segment(seg);
            } else if !self.lock_segment(seg) {
                self.set_pinned_locked(&mut p, seg, false);
            }
        }
        // (the limit may have become the process's lock limit)
        self.unpin_excess_locked(&mut p);
    }
    /// Recovery emptied the header's pinned map and rewrote every segment's
    /// state word: the working copy follows.
    pub(crate) fn forget_pinned(&self) {
        if !self.read_only() {
            self.provider().pinned.clear();
        }
    }
    /// Whether pinned segments are locked into memory.
    pub fn mlock_pinned(&self) -> bool {
        !self.read_only() && self.rw().mlock_pinned.load(Relaxed)
    }
    /// The pinned segments, ascending.
    pub fn pinned_segments(&self) -> Vec<u32> {
        if self.read_only() {
            let count = self.segment_count() as u32;
            return crate::mapped_memory::pinned_map::PinnedMap::new(self.header)
                .members_below(count);
        }
        self.provider().pinned.iter().copied().collect()
    }

    /// `repair_provider_state`: which segments are free. A segment is free when its
    /// bit of the free map is set, or when its state word says free, queued or
    /// nothing and its footer says nothing is allocated in it. Each gets an empty
    /// footer and the state `free`; the ready queues and the free map are then
    /// emptied (this port keeps the free set in process memory), which leaves
    /// exactly what the next `repair_provider_state`, here or in C++, rebuilds
    /// the same set from. The pinned set is kept: the map's members that are
    /// segments of the file stay pinned, the map's upper levels and count are
    /// rebuilt, and every segment's `pinned` flag is made to say what the map
    /// says. (Nothing is locked into memory by an open: see
    /// [`Allocator::set_mlock_pinned`].)
    pub(crate) fn repair_provider_state(&mut self) {
        use state::provider as p;
        use state::segment_meta as m;
        let h = self.header;
        let count = self.segment_count() as u32;
        let mut free = BTreeSet::new();
        for seg in 0..count {
            let bit = h
                .atomic_u64(p::FREE_SEGMENTS + (seg as usize / 64) * 8)
                .load(Relaxed)
                >> (seg % 64)
                & 1
                != 0;
            let state = self.meta_flags(seg).load(Relaxed) & !m::PINNED;
            let unclaimed = state == m::FREE || state == m::QUEUED || state == 0;
            if bit || (unclaimed && self.segment(seg).alloc_pos() == 0) {
                free.insert(seg);
            }
        }
        for &seg in &free {
            if self.segment(seg).alloc_pos() != 0 {
                self.segment(seg).set_alloc_pos(0);
            }
            self.meta_enter(seg, m::FREE);
            // (stored only where it changes something)
            if self.meta_freed(seg).load(Relaxed) != 0 {
                self.meta_freed(seg).store(0, Relaxed);
            }
        }
        for q in [p::READY_PINNED, p::READY_UNPINNED] {
            h.atomic_u64(q + p::POLY_CONSUMER).store(0, Relaxed);
            h.atomic_u64(q + p::POLY_PRODUCER).store(0, Relaxed);
            h.atomic_u64(q + p::POLY_BITMAP).store(0, Release);
        }
        h.fill(p::FREE_SEGMENTS, p::BITMAP_SIZE, 0);
        let map = crate::mapped_memory::pinned_map::PinnedMap::new(h);
        let pinned: BTreeSet<u32> = map.members_below(count).into_iter().collect();
        map.replace(pinned.iter().copied());
        for seg in 0..count {
            let flag = self.meta_flags(seg);
            let has = flag.load(Relaxed) & m::PINNED != 0;
            // (stored only where it changes something)
            if pinned.contains(&seg) && !has {
                flag.fetch_or(m::PINNED, Relaxed);
            } else if !pinned.contains(&seg) && has {
                flag.fetch_and(!m::PINNED, Relaxed);
            }
        }
        let mut p = self.provider();
        p.free = free;
        p.pinned = pinned;
        self.unpin_excess_locked(&mut p);
        // Segments an earlier owner's compactor emptied and queued: no session of
        // this process holds a lock yet, so all of them come back.
        let _ = self.provider_process_recycled_segments(&mut p);
    }

    /// `evaluate_limits`: the sizes and the two bounds, without the provider's
    /// counts. Works on a store opened read-only too (nothing is free or
    /// promised there, and the address space is the file).
    fn evaluate_limits(&self) -> StorageUsage {
        let (size, address_space, cfg, blocks_reserved) = match &self.files {
            Files::ReadWrite(rw) => (
                rw.segs.file_size() as u64,
                rw.segs.max_blocks() as u64 * SEGMENT_SIZE,
                rw.cfg,
                rw.segs.reserves_blocks(),
            ),
            Files::ReadOnly { limits, .. } => {
                let (max, min_free, address_space) =
                    *limits.lock().unwrap_or_else(|e| e.into_inner());
                let cfg = RuntimeConfig {
                    max_database_size: max,
                    min_free_disk_space: min_free,
                    ..RuntimeConfig::default()
                };
                (self.segs_len.load(Acquire) as u64, address_space, cfg, true)
            }
        };
        let mut u = StorageUsage {
            segment_bytes: SEGMENT_SIZE,
            size_bytes: size,
            max_database_size: cfg.max_database_size.max(0) as u64,
            min_free_disk_space: cfg.min_free_disk_space.max(0) as u64,
            reserve_segments: RESERVE_SEGMENTS as u32,
            blocks_reserved,
            address_space_bytes: address_space,
            ..StorageUsage::default()
        };
        // the configured bound, itself bounded by the address space reserved at
        // open (for a store opened read-only: what a writer would reserve)
        let configured = u.max_database_size.min(address_space);
        u.configured_bytes = configured;
        // the disk bound
        let mut disk = u64::MAX;
        if let Some(free) = disk_free_bytes(&self.dir) {
            u.disk_free_bytes = free;
            u.disk_free_known = true;
            disk = size.saturating_add(free.saturating_sub(u.min_free_disk_space));
        }
        u.limit_bytes = configured.min(disk);
        u.bound = if disk < configured {
            StorageBound::DiskSpace
        } else {
            StorageBound::ConfiguredSize
        };
        u.growable_segments = u.limit_bytes.saturating_sub(size) / SEGMENT_SIZE;
        self.health.publish_limit(
            u.limit_bytes,
            if u.bound == StorageBound::DiskSpace {
                HealthLimitKind::DiskSpace
            } else if u.max_database_size < MAX_DATABASE_SIZE {
                HealthLimitKind::ConfiguredSize
            } else {
                HealthLimitKind::None
            },
        );
        // provider_publish_room: all but the part of the margin the reserve may use
        let mut room = configured.saturating_sub(size) / SEGMENT_SIZE;
        if u.disk_free_known {
            let reserve = RESERVE_SEGMENTS * SEGMENT_SIZE;
            let keep = u.min_free_disk_space.saturating_sub(reserve);
            room = room.min(u.disk_free_bytes.saturating_sub(keep) / SEGMENT_SIZE);
        }
        u.room_segments = room;
        // for the health figures: what the compactor's pass for a store that
        // cannot grow goes by, as it was last worked out
        self.health.publish_no_room(room == 0);
        u
    }
    /// What admission compares: segments free and not promised, and segments
    /// the store may still grow by.
    pub(crate) fn segments_free_and_room(&self) -> (u64, u64) {
        (
            self.free_segment_count(),
            self.evaluate_limits().room_segments,
        )
    }

    /// C++ `allocator::health()`: the store's health figures, read passively
    /// (see [`crate::health`]): atomics of the mapped header, of
    /// `session_ops.bin` and of the control-block header. No segment is read
    /// (but, with a wait since sealing set, the close time in the footer of
    /// each segment that is over its threshold:
    /// [`Allocator::set_compact_min_sealed_ms`]),
    /// no lock taken (not the provider's), nothing allocated, the filesystem
    /// not asked. Any thread. ([`Allocator::storage`] is not passive: it takes
    /// the provider's lock, recycles segments under it and stats every file.)
    pub fn health(&self) -> StoreHealth {
        self.health.sample()
    }
    /// C++ `allocator::health_segments()`: the meta of the first `out.len()`
    /// segments. Returns how many were written.
    pub fn health_segments(&self, out: &mut [SegmentHealth]) -> usize {
        self.health.segments(out)
    }
    /// A handle that samples the same figures without this value: for a
    /// thread that holds neither the allocator nor the engine around it.
    pub fn health_reader(&self) -> HealthReader {
        HealthReader::new(Arc::clone(&self.health))
    }
    /// One row per session number, as [`HealthReader::session_io`].
    pub fn session_io_rows(&self, out: &mut [crate::SessionIoRow]) -> usize {
        self.health.io.rows(out)
    }
    /// Bytes by which all sessions have advanced their segment allocation
    /// positions since open, summed passively over the session I/O counters.
    pub(crate) fn allocated_bytes_total(&self) -> u64 {
        self.health.io.totals().0.allocated_bytes
    }
    /// Process-memory configuration of the Rust-only hybrid compaction policy.
    pub fn hybrid_compaction_config(&self) -> crate::compactor::HybridCompactionConfig {
        self.health.hybrid_compaction_config()
    }
    /// Change the process-memory configuration of the Rust-only hybrid
    /// compaction policy. Refused on a read-only store.
    pub fn set_hybrid_compaction_config(
        &self,
        cfg: crate::compactor::HybridCompactionConfig,
    ) -> Result<()> {
        if self.read_only() {
            return Err(Error::InvalidArgument(
                "the store is open read-only: it has no compactor to configure".into(),
            ));
        }
        self.health.set_hybrid_compaction_config(cfg);
        Ok(())
    }
    /// As [`HealthReader::segment_reads`].
    pub fn segment_reads(&self, out: &mut [f64]) {
        self.health.io.segment_reads(out)
    }
    /// The I/O counters of session number `session`.
    pub(crate) fn session_io(&self, session: u32) -> &crate::session_io::SessionIo {
        self.health.io.session(session)
    }
    /// Whether segment `seg` is pinned now, by its state word.
    pub(crate) fn segment_is_pinned(&self, seg: u32) -> bool {
        (seg as u64) < self.segment_count() as u64
            && self.meta_flags(seg).load(Relaxed) & state::segment_meta::PINNED != 0
    }
    /// What the health figures report as `prior_shutdown`: the engine says
    /// what it found in the `shutdown` record before it opened the store (the
    /// record says "open" from then on).
    pub fn set_prior_shutdown(&self, prior: crate::shutdown_record::PriorShutdown) {
        self.health.set_prior_shutdown(prior);
    }
    /// C++ `allocator::set_compact_thresholds` (gofractally/psitri#52): changes
    /// the compaction thresholds of an open store, in MiB of freed space. Each
    /// is 0..=[`crate::config::MAX_COMPACT_THRESHOLD_MB`] (the segment size in
    /// MiB: 32); 0: every segment the compactor may take qualifies; the largest
    /// value: only a segment that is wholly freed. A value out of range is
    /// [`Error::InvalidArgument`] and nothing is changed.
    ///
    /// Any thread, at any time after open, while the compactor runs: the values
    /// are stored in the mapped configuration, one byte each, and the compactor
    /// loads them at the start of each pass over the segments (it keeps no copy
    /// between passes), as a health sample does. The two bytes are independent:
    /// a pass may see the new value of one and the old of the other.
    ///
    /// Each applies to the segments of its kind, by the `pinned` flag.
    ///
    /// To qualify is not yet to be moved (gofractally/psitri#66): of the
    /// segments of a kind that qualify, a pass moves the 8 youngest (16 of the
    /// pinned) when those hold a whole segment of freed space between them,
    /// else the 8 (16) deadest if those do, else none. So a low threshold
    /// copies nothing for less than a segment back, and where the youngest do
    /// not hold a segment what is deader does not wait behind them. (Where
    /// they do hold one they go first, at any threshold, and of the deadest
    /// the whole list is moved, not as many as make up a segment.) A whole
    /// segment of freed space is what one segment holds, the segment less its
    /// footer ([`crate::compactor::GIVES_A_SEGMENT_BACK`]): one segment with
    /// nothing live in it is enough by itself.
    pub fn set_compact_thresholds(&self, unpinned_mb: u32, pinned_mb: u32) -> Result<()> {
        use crate::config::{RuntimeConfig as C, MAX_COMPACT_THRESHOLD_MB as MOST};
        if self.read_only() {
            return Err(Error::InvalidArgument(
                "the store is open read-only: its configuration cannot be changed".into(),
            ));
        }
        if unpinned_mb > MOST || pinned_mb > MOST {
            return Err(Error::InvalidArgument(format!(
                "a compaction threshold is 0 to {MOST} MiB (the segment size); given \
                 {unpinned_mb} (unpinned) and {pinned_mb} (pinned)"
            )));
        }
        let at = state::OFFSET_CONFIG;
        self.header
            .atomic_u8(at + offset_of!(C, compact_unpinned_unused_threshold_mb))
            .store(unpinned_mb as u8, Relaxed);
        self.header
            .atomic_u8(at + offset_of!(C, compact_pinned_unused_threshold_mb))
            .store(pinned_mb as u8, Relaxed);
        Ok(())
    }
    /// C++ `allocator::get_compact_thresholds`: the thresholds in force, as
    /// configured, MiB: `(unpinned_mb, pinned_mb)`.
    pub fn compact_thresholds(&self) -> (u32, u32) {
        crate::health::configured_thresholds_mb(self.header)
    }
    /// The thresholds this port's compactor goes by now, in bytes, as
    /// [`crate::compactor::qualifies`] takes them.
    pub fn compact_thresholds_now(&self) -> crate::compactor::CompactThresholds {
        self.health.thresholds_now()
    }
    /// gofractally/psitri#63: the compactor's threshold passes take a segment
    /// only when it has been sealed for `ms` milliseconds at least, beside
    /// having freed the share its threshold asks for
    /// ([`Allocator::set_compact_thresholds`]). 0, the default: no wait, and
    /// nothing is different from before this setting.
    ///
    /// Why wait: what is short-lived in a segment dies in the first seconds
    /// after its writer finished it. A segment that is half freed the moment it
    /// is sealed is moved at once without the wait, and of what is copied a
    /// part is dead a moment later; after the wait less is live in it.
    ///
    /// "Sealed" is the close time in the segment's footer (its writer finished
    /// it; [`Allocator::segment_sealed_ms`]), which both ports have always
    /// written: nothing is added to the store's files. With a wait set, a pass
    /// of the compactor and a health sample read that time, of each segment
    /// that is over its threshold and of no other; with none they read no
    /// segment, as before. A store that cannot grow does not wait.
    ///
    /// A setting of this open, kept in the process: not stored in the mapped
    /// configuration, not seen by another process that has the store open,
    /// gone when the store is closed. Any thread, at any time after open, while
    /// the compactor runs: in force from its next pass and in the health
    /// figures at once. Refused on a store opened read-only (it has no
    /// compactor).
    ///
    /// It cannot be given at open: an engine that starts the compactor in its
    /// open runs it without a wait until this is called. What that reaches:
    /// a segment sealed less than `ms` before the store was last closed, on a
    /// store reopened within that time, and a segment the open itself sealed
    /// (recovery finishes what a writer that died left open), where it is
    /// over its threshold then.
    pub fn set_compact_min_sealed_ms(&self, ms: u64) -> Result<()> {
        if self.read_only() {
            return Err(Error::InvalidArgument(
                "the store is open read-only: it has no compactor to set a wait for".into(),
            ));
        }
        self.health.set_min_sealed_ms(ms);
        Ok(())
    }
    /// The wait since sealing in force ([`Allocator::set_compact_min_sealed_ms`]),
    /// milliseconds.
    pub fn compact_min_sealed_ms(&self) -> u64 {
        self.health.thresholds_now().min_sealed_ms
    }
    /// When the writer of segment `seg` finished it, on the store's clock
    /// (milliseconds since the machine started): the close time in the
    /// segment's footer. 0 for a segment that is being written, for one that
    /// has never been written, and for a number past the file's end. A
    /// segment that is free after having been compacted keeps the time of its
    /// last sealing until it is handed out again: it says something only
    /// about a segment that is read-only.
    pub fn segment_sealed_ms(&self, seg: u32) -> u64 {
        if (seg as u64) < self.segment_count() {
            self.segment(seg).close_time()
        } else {
            0
        }
    }
    /// Bytes the compactor has copied since the store was opened (compaction
    /// and promotion to the read cache).
    pub fn compactor_bytes_copied(&self) -> u64 {
        self.header
            .atomic_u64(state::OFFSET_COMPACTOR_BYTES_COPIED)
            .load(Relaxed)
    }
    /// One writer (the compactor): a load and a store, no locked add.
    pub(crate) fn add_compactor_bytes_copied(&self, bytes: u64) {
        let total = self.header.atomic_u64(state::OFFSET_COMPACTOR_BYTES_COPIED);
        total.store(total.load(Relaxed).wrapping_add(bytes), Relaxed);
    }
    /// The counters of session `session` in `session_ops.bin`
    /// (`session_operation_stats::sessions[session].counts`).
    pub(crate) fn session_op_row(
        &self,
        session: u32,
    ) -> &[AtomicU64; SESSION_OPERATION_COUNT as usize] {
        use crate::health::session_ops as so;
        let r = self.rw()._session_ops.region();
        let at = so::ROWS + session as usize * so::ROW_BYTES;
        assert!(session < 64 && at + so::ROW_BYTES <= r.len());
        // SAFETY: in bounds (just checked) and aligned (the mapping is page
        // aligned, `at` a multiple of the cache line); the bytes are counters
        // nothing references except as atomics, mapped for as long as `self`.
        unsafe { &*(r.ptr().add(at) as *const [AtomicU64; SESSION_OPERATION_COUNT as usize]) }
    }
    /// `session_operation_slot::syncs` and `sync_padding_bytes` of session
    /// `session`: two words in the same row, behind the counters.
    pub(crate) fn session_sync_row(&self, session: u32) -> &[AtomicU64; 2] {
        use crate::health::session_ops as so;
        let r = self.rw()._session_ops.region();
        let at = so::ROWS + session as usize * so::ROW_BYTES + so::SYNCS;
        assert!(session < 64 && at + 16 <= r.len());
        // SAFETY: as in `session_op_row`.
        unsafe { &*(r.ptr().add(at) as *const [AtomicU64; 2]) }
    }
    /// [testing] Where the segment file is mapped and how many bytes of it:
    /// for the test that makes it inaccessible and then samples the health
    /// figures.
    #[doc(hidden)]
    pub fn testing_segment_mapping(&self) -> (*mut u8, usize) {
        (self.segs.ptr(), self.segs_len())
    }

    /// C++ `allocator::storage()`: where the store stands against its limits.
    /// Any thread; also on a store opened read-only.
    pub fn storage(&self) -> StorageUsage {
        let mut u = self.evaluate_limits();
        u.allocated_objects = self.ptrs.total_allocations();
        let mut free = 0;
        if let Files::ReadWrite(rw) = &self.files {
            free = self.free_segment_count();
            u.promised_segments = self.provider().promised as i64;
            u.last_reservation_error = rw.last_reservation_error.load(Relaxed);
            u.cannot_grow = rw.grow_refused.load(Relaxed);
        }
        u.free_segments = free;
        u.available_segments = free as i64;
        // what claim_segments admits an ordinary write against
        u.ordinary_segments_left = (free + u.room_segments).saturating_sub(RESERVE_SEGMENTS);
        u.ordinary_bytes_left = u.ordinary_segments_left * SEGMENT_SIZE;
        u.reserve_bytes_held = free.min(RESERVE_SEGMENTS) * SEGMENT_SIZE;
        // every file of the store (a dozen: one stat each)
        fn add(dir: &Path, u: &mut StorageUsage) {
            use std::os::unix::fs::MetadataExt;
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let Ok(md) = std::fs::metadata(entry.path()) else {
                    continue;
                };
                if md.is_dir() {
                    add(&entry.path(), u);
                } else if md.is_file() {
                    u.store_bytes += md.len();
                    u.store_disk_bytes += md.blocks() * 512;
                }
            }
        }
        add(&self.dir, &mut u);
        u
    }
    /// C++ `throw_storage_full(what_needed)`: the error of a write the store
    /// cannot take, with the numbers it was refused by.
    pub(crate) fn storage_full(&self, what_needed: &str) -> Error {
        let u = self.evaluate_limits();
        let err = match &self.files {
            Files::ReadWrite(rw) => rw.last_reservation_error.load(Relaxed),
            Files::ReadOnly { .. } => 0,
        };
        let mib = |b: u64| format!("{} MiB", b >> 20);
        // A refused reservation is the disk's doing whatever the arithmetic says.
        let which = if err != 0 {
            StorageBound::DiskSpace
        } else {
            u.bound
        };
        let mut what = format!("{} cannot give {what_needed}: ", self.dir.display());
        if which == StorageBound::ConfiguredSize {
            if u.max_database_size <= u.address_space_bytes {
                what += &format!(
                    "the store is {} and its configured limit (max_database_size) is {}",
                    mib(u.size_bytes),
                    mib(u.max_database_size)
                );
            } else {
                what += &format!(
                    "the store is {} and the address space reserved for it when it was opened \
                     is {} (max_database_size is {}: close and reopen the store to use it)",
                    mib(u.size_bytes),
                    mib(u.address_space_bytes),
                    mib(u.max_database_size)
                );
            }
        } else {
            what += &format!(
                "the filesystem has {} free and {} (min_free_disk_space) are kept free; the \
                 store is {}",
                mib(u.disk_free_bytes),
                mib(u.min_free_disk_space),
                mib(u.size_bytes)
            );
            if err != 0 {
                what += &format!(
                    "; reserving blocks for a segment failed: {}",
                    std::io::Error::from_raw_os_error(err)
                );
            }
        }
        what += &format!(
            "; {} segments are free, of which {RESERVE_SEGMENTS} are kept for removes and \
             compaction",
            self.free_segment_count()
        );
        Error::StorageFull(Box::new(crate::error::StorageFull {
            what,
            which,
            limit_bytes: u.limit_bytes,
            size_bytes: u.size_bytes,
            disk_free_bytes: u.disk_free_bytes,
            disk_margin_bytes: u.min_free_disk_space,
            os_error: err,
        }))
    }

    /// A segment for a session that holds no promise and found none free: one
    /// more block of the file, taken at once (so that no other session gets it
    /// in between). `None` when the store cannot grow.
    pub(crate) fn grow_and_take_segment(&self) -> Result<Option<u32>> {
        if self.evaluate_limits().room_segments == 0 {
            return Ok(None);
        }
        {
            let mut p = self.provider();
            if !self.grow_locked(&mut p)? {
                return Ok(None);
            }
            // one more is free than before: this caller's
            p.promised += 1;
        }
        self.take_segment(true)
    }
    /// Makes a free segment exist: one more block of the file. False when the
    /// filesystem does not allow it (the caller has looked at the limits).
    fn grow_locked(&self, p: &mut Provider) -> Result<bool> {
        let rw = self.rw();
        let n = rw.segs.num_blocks();
        if !rw.segs.grow(n + 1)? {
            // _grow_refused, _last_reservation_error
            rw.grow_refused.store(true, Relaxed);
            self.health.cannot_grow.store(true, Relaxed);
            rw.last_reservation_error
                .store(rw.segs.last_refusal(), Relaxed);
            return Ok(false);
        }
        if rw.grow_refused.swap(false, Relaxed) {
            self.health.cannot_grow.store(false, Relaxed);
        }
        rw.last_reservation_error.store(0, Relaxed);
        // a block the file grew by: nothing in it, nobody's. Its footer and state
        // are written before the new size is published to readers.
        let s = Segment::new(self.segs, n);
        s.set_alloc_pos(0);
        self.meta_enter(n, state::segment_meta::FREE);
        self.meta_freed(n).store(0, Relaxed);
        self.segs_len.store(rw.segs.file_size(), Release);
        self.health
            .segs_len
            .store(rw.segs.file_size() as u64, Relaxed);
        p.free.insert(n);
        Ok(true)
    }
    /// Active read, write and background session numbers (passive).
    pub(crate) fn session_kinds(&self) -> [u32; 3] {
        self.health.io.totals().1
    }
    /// Make the lowest-numbered free segment the one the next session takes:
    /// force-defrag's destination choice must not prefer a higher pinned free
    /// segment. This only clears the pinned flag on segments that are already
    /// free (empty); the next use re-pins as configured.
    pub(crate) fn defrag_clear_free_pins(&self) {
        let mut p = self.provider();
        let unpin: Vec<u32> = p
            .pinned
            .iter()
            .copied()
            .filter(|seg| p.free.contains(seg))
            .collect();
        for seg in unpin {
            self.set_pinned_locked(&mut p, seg, false);
        }
    }
    /// Cut a contiguous free tail from the segment file, after taking back what
    /// the compactor emptied and no reader holds any more.
    pub(crate) fn truncate_free_tail(&self) -> Result<()> {
        self.recycle_segments()?;
        self.truncate_free_tail_recycled()
    }
    /// [`Allocator::truncate_free_tail`] once emptied segments are recycled
    /// (`close_impl` has reset the session locks and recycled them first).
    /// The provider lock is held across the cut: `grow_locked` and
    /// `claim_segments` serialize growth under it, so no segment can be added
    /// to the file between choosing `keep` and truncating, and the file cannot
    /// grow back over the cut. The caller has no live session able to reach the
    /// cut blocks (force_defrag: no read/write sessions and the compaction lock;
    /// close: no session alive).
    fn truncate_free_tail_recycled(&self) -> Result<()> {
        let mut p = self.provider();
        let mut keep = self.segment_count() as u32;
        while keep > 0 && p.free.contains(&(keep - 1)) {
            keep -= 1;
        }
        p.free.retain(|&s| s < keep);
        let cut: Vec<u32> = p.pinned.range(keep..).copied().collect();
        for seg in cut {
            if self.rw().mlock_pinned.load(Relaxed) {
                self.unlock_segment(seg);
            }
            self.set_pinned_locked(&mut p, seg, false);
        }
        if (keep as u64) < self.segment_count() {
            let health = Arc::clone(&self.health);
            let _held = health.hold_samples();
            // SAFETY: the provider lock is held across the cut, so growth
            // cannot extend the file again, and the segments being cut were
            // removed from the free list above: a session started meanwhile
            // sees only free segments below `keep`, and no live segment below
            // `keep` is unmapped. Emptied segments were recycled and health
            // samples are held off above (force_defrag checks the read/write
            // session counts and holds the compaction lock; close has no
            // session alive).
            unsafe { self.rw().segs.truncate(keep)? };
            let len = self.rw().segs.file_size();
            self.segs_len.store(len, Release);
            self.health.segs_len.store(len as u64, Relaxed);
        }
        Ok(())
    }
    /// The lowest-numbered free segment, after taking back what the compactor
    /// emptied and no reader holds any more.
    pub(crate) fn lowest_free_segment(&self) -> Result<Option<u32>> {
        let mut p = self.provider();
        self.provider_process_recycled_segments(&mut p)?;
        Ok(p.free.iter().next().copied())
    }
    /// Segments that exist, are free and are promised to nobody, after taking
    /// back what the compactor emptied and no reader holds any more.
    pub(crate) fn free_segment_count(&self) -> u64 {
        let mut p = self.provider();
        let _ = self.provider_process_recycled_segments(&mut p);
        (p.free.len() as u64).saturating_sub(p.promised)
    }
    /// `claim_segments(count, role)`: promises a session that holds `held`
    /// promises `want` segments in all, adding segments to the file until that
    /// many are free beyond what other sessions were promised. False when the
    /// store cannot be given them (nothing is promised then). Only segments that
    /// exist with their storage are promised: the session's later allocations
    /// cannot find the store full.
    pub(crate) fn claim_segments(&self, held: u64, want: u64) -> Result<bool> {
        if want <= held {
            return Ok(true);
        }
        let mut room = self.evaluate_limits().room_segments;
        let mut p = self.provider();
        self.provider_process_recycled_segments(&mut p)?;
        let others = p.promised.saturating_sub(held);
        while (p.free.len() as u64) < others + want {
            if room == 0 || !self.grow_locked(&mut p)? {
                return Ok(false);
            }
            room -= 1;
        }
        p.promised += want - held;
        Ok(true)
    }
    /// `return_claims(count)`.
    pub(crate) fn return_claims(&self, count: u64) {
        if count != 0 {
            let mut p = self.provider();
            p.promised = p.promised.saturating_sub(count);
        }
    }

    /// `provider_prepare_segment` and `get_new_segment`: takes a free segment (one
    /// that is pinned already, else the one of the lowest number), pins it while
    /// a pinned cache is configured, and hands it out empty, sequenced, in the
    /// state `active`.
    /// `None` when no segment is free (the session's admission makes them exist).
    ///
    /// `promised`: the session holds a promise for the segment (`claim_segments`).
    /// Without one, a free segment is taken only while more are free than are
    /// promised to others.
    pub(crate) fn take_segment(&self, promised: bool) -> Result<Option<u32>> {
        let seg = {
            let mut p = self.provider();
            self.provider_process_recycled_segments(&mut p)?;
            if !promised && p.free.len() as u64 <= p.promised {
                return Ok(None);
            }
            // `provider_take_segment`: a free segment that is pinned already
            // first (its pages are the ones in memory), else the lowest free one
            let seg = p.pinned.iter().copied().find(|seg| p.free.contains(seg));
            let seg = match seg {
                Some(seg) => {
                    p.free.remove(&seg);
                    seg
                }
                None => match p.free.pop_first() {
                    Some(seg) => seg,
                    None => return Ok(None),
                },
            };
            if promised {
                p.promised = p.promised.saturating_sub(1);
            }
            // nothing of the segment's last use says how old its new data is
            self.meta_vage(seg).store(0, Relaxed);
            self.pin_for_use_locked(&mut p, seg);
            seg
        };
        // From here the segment is this caller's alone: it is in no set, and its
        // state word (free) keeps the compactor away until the session publishes it.
        if self.rw().protected.load(Relaxed) {
            // disable_segment_write_protection
            self.rw().segs.protect(
                seg as usize * SEGMENT_SIZE as usize,
                SEGMENT_SIZE as usize,
                true,
            )?;
        }
        let now = now_msec();
        let s = self.segment(seg);
        s.reset_for_reuse(now);
        s.age_reset(now);
        s.set_provider_sequence(
            self.header
                .atomic_u32(state::provider::NEXT_ALLOC_SEQ)
                .fetch_add(1, Relaxed),
        );
        // added_to_provider_queue, allocated_by_session
        self.meta_enter(seg, state::segment_meta::QUEUED);
        self.meta_enter(seg, state::segment_meta::ACTIVE);
        self.meta_freed(seg).store(0, Relaxed);
        Ok(Some(seg))
    }

    /// `record_freed_space`: `size` bytes of segment `seg` no longer hold a live
    /// object (what the compactor chooses segments by).
    pub(crate) fn add_freed_space(&self, seg: u32, size: u32) {
        self.meta_freed(seg).fetch_add(size, Relaxed);
    }
    /// `segment_data::prepare_for_compaction`: the segment is wholly read-only and
    /// the compactor's to take.
    pub(crate) fn prepare_for_compaction(&self, seg: u32, vage: u64) {
        self.meta_vage(seg).store(vage, Relaxed);
        self.meta_enter(seg, state::segment_meta::READ_ONLY);
    }
    /// Bytes of segment `seg` counted as freed.
    pub fn segment_freed_space(&self, seg: u32) -> u32 {
        self.meta_freed(seg).load(Relaxed)
    }
    /// The state word of segment `seg` (`segment_meta::flags`).
    pub fn segment_flags(&self, seg: u32) -> u32 {
        self.meta_flags(seg).load(Relaxed)
    }

    /// The segment file, for `mprotect` and `msync` of a session's own pages.
    pub(crate) fn segs_file(&self) -> &BlockAllocator {
        &self.rw().segs
    }
    /// Notes that segment pages were made read-only: a segment handed out again
    /// must be made writable first.
    pub(crate) fn set_protected(&self) {
        self.rw().protected.store(true, Relaxed);
    }
    pub(crate) fn ops_and_iref(&self) -> (&dyn ObjectTypeOps, &ImplicitRefPool) {
        let rw = self.rw();
        (rw.ops.as_ref(), &rw.iref)
    }
    pub(crate) fn ops(&self) -> &dyn ObjectTypeOps {
        self.rw().ops.as_ref()
    }
    pub(crate) fn config_rw(&self) -> RuntimeConfig {
        self.rw().cfg
    }
    pub(crate) fn iref(&self) -> &ImplicitRefPool {
        &self.rw().iref
    }
    pub(crate) fn segs_region(&self) -> MemRegion {
        self.segs
    }
    pub(crate) fn roots_region(&self) -> MemRegion {
        self.roots
    }
    pub(crate) fn header_region(&self) -> MemRegion {
        self.header
    }
    pub(crate) fn header_region_ref(&self) -> &MemRegion {
        &self.header
    }

    // ── the read cache ([`crate::read_cache`]) ────────────────────────────────

    /// Whether the read cache is on. A store opened read-only has none.
    #[inline(always)]
    pub(crate) fn read_cache_on(&self) -> bool {
        matches!(&self.files, Files::ReadWrite(rw) if rw.read_cache_on.load(Relaxed))
    }
    /// The read cache's settings as they are now.
    pub fn read_cache_settings(&self) -> ReadCacheSettings {
        use crate::config::RuntimeConfig as C;
        let at = state::OFFSET_CONFIG;
        ReadCacheSettings {
            enabled: self
                .header
                .atomic_u8(at + offset_of!(C, enable_read_cache))
                .load(Relaxed)
                != 0,
            window_sec: self.read_cache_window_sec(),
            pinned_cache_mb: self
                .header
                .atomic_u64(at + offset_of!(C, max_pinned_cache_size_mb))
                .load(Relaxed),
        }
    }
    /// Changes the read cache's settings of the open store: whether reads are
    /// sampled, the window (seconds) over which the pinned cache's budget is
    /// spent on promotions and after which a read's mark is cleared, and the
    /// pinned cache's size (MiB; 32 per pinned segment).
    ///
    /// Any thread, while sessions read and the compactor runs. Each value is
    /// one atomic word of the mapped configuration (a later open that passes
    /// its own configuration overrides them). In force: sampling at once; the
    /// window at the sweep's next pass; the budget at the compactor's next
    /// pass, when pinned segments over a smaller budget stop being pinned,
    /// oldest first. A change starts the controller again: the initial
    /// difficulty and a new interval, so that nothing measured under the old
    /// settings is scaled against the new target.
    ///
    /// A window of 0 is refused ([`Error::InvalidArgument`], nothing changed),
    /// as is a change on a read-only store.
    pub fn set_read_cache_settings(&self, new: ReadCacheSettings) -> Result<()> {
        use crate::config::RuntimeConfig as C;
        if self.read_only() {
            return Err(Error::InvalidArgument("the store is open read-only".into()));
        }
        if new.window_sec == 0 {
            return Err(Error::InvalidArgument(
                "the read cache's window is 0 seconds".into(),
            ));
        }
        // one change at a time (the provider's lock: the budget is its limit)
        let _one = self.provider();
        if self.read_cache_settings() == new {
            return Ok(());
        }
        let at = state::OFFSET_CONFIG;
        let h = &self.header;
        h.atomic_u64(at + offset_of!(C, max_pinned_cache_size_mb))
            .store(new.pinned_cache_mb, Relaxed);
        h.atomic_u64(at + offset_of!(C, read_cache_window_sec))
            .store(new.window_sec, Relaxed);
        h.atomic_u8(at + offset_of!(C, enable_read_cache))
            .store(new.enabled as u8, Relaxed);
        self.cache_difficulty()
            .configure(new.pinned_cache_mb.wrapping_mul(MB), new.window_sec);
        self.rw().cache_restart.store(true, Relaxed);
        self.rw().read_cache_on.store(new.enabled, Relaxed);
        Ok(())
    }
    /// True once after the settings changed (the compactor asks).
    pub(crate) fn take_cache_restart(&self) -> bool {
        self.rw().cache_restart.swap(false, Relaxed)
    }
    /// The difficulty as it is now: one load of a word that readers only read.
    #[inline(always)]
    pub(crate) fn cache_difficulty_now(&self) -> u64 {
        self.header
            .atomic_u64(state::cache_difficulty::CACHE_DIFFICULTY)
            .load(Relaxed)
    }
    pub(crate) fn cache_difficulty(
        &self,
    ) -> crate::mapped_memory::cache_difficulty::CacheDifficulty<'_> {
        crate::mapped_memory::cache_difficulty::CacheDifficulty::new(
            &self.header,
            state::OFFSET_CACHE_DIFFICULTY,
        )
    }
    pub(crate) fn rcache_queue(
        &self,
        session: u32,
    ) -> crate::mapped_memory::rcache_queue::RcacheQueue<'_> {
        crate::mapped_memory::rcache_queue::RcacheQueue::of_session(&self.header, session)
    }
    /// `read_cache_window_sec` as the mapped configuration has it.
    pub(crate) fn read_cache_window_sec(&self) -> u64 {
        self.header
            .atomic_u64(
                state::OFFSET_CONFIG + core::mem::offset_of!(RuntimeConfig, read_cache_window_sec),
            )
            .load(Relaxed)
    }
    /// `allocator::is_read_only(loc)`: the object lies below its segment's
    /// modify boundary, where no writer changes anything in place.
    #[inline]
    pub(crate) fn is_read_only_loc(&self, loc: crate::Location) -> bool {
        if loc.absolute_address() + crate::AllocHeader::SIZE as u64 > self.segs_len() as u64 {
            return false;
        }
        self.segment(loc.segment()).first_write_pos() > loc.segment_offset()
    }
    /// A segment's virtual age (`segment_meta::vage`).
    pub(crate) fn segment_vage(&self, seg: u32) -> u64 {
        self.header
            .atomic_u64(
                state::OFFSET_SEGMENT_DATA
                    + seg as usize * state::segment_meta::SIZE
                    + state::segment_meta::VAGE,
            )
            .load(Relaxed)
    }
    /// Sets the read cache's difficulty (tests, and a tool that wants every
    /// read, or none, to be a candidate).
    pub fn set_read_cache_difficulty(&self, difficulty: u64) {
        self.cache_difficulty().set_difficulty(difficulty);
    }
    /// The read cache's totals since the store was created.
    pub fn read_cache_totals(&self) -> crate::CacheTotals {
        self.cache_difficulty().totals()
    }
    /// The read cache's difficulty: a read makes an object a candidate with
    /// probability `(u64::MAX - difficulty) / u64::MAX`, divided by the
    /// object's size in 128-byte lines.
    pub fn read_cache_difficulty(&self) -> u64 {
        self.cache_difficulty_now()
    }
    /// Addresses waiting on the sessions' read-cache queues.
    pub fn read_cache_backlog(&self) -> u64 {
        (0..state::session_data::SESSION_CAP as u32)
            .map(|session| self.rcache_queue(session).usage())
            .sum()
    }
    /// `corruption_detected()`: the compactor found an object whose bytes do not
    /// match its checksum. Writers check it before they start a transaction.
    pub fn corruption_detected(&self) -> bool {
        match &self.files {
            Files::ReadWrite(rw) => rw.corruption_detected.load(Relaxed),
            Files::ReadOnly { .. } => false,
        }
    }
    /// `signal_corruption()`.
    pub(crate) fn signal_corruption(&self) {
        self.rw().corruption_detected.store(true, Relaxed);
    }
    /// `_root_object_mutex[ro]`.
    pub(crate) fn root_lock(&self, ro: u32) -> &RwLock<()> {
        &self.root_object_mutex[ro as usize]
    }
    /// Waits until root `ro` has no writer, or `timeout` has passed; true when
    /// it has none now. For a caller that was told "busy" by
    /// [`crate::AllocatorSession::try_start_transaction`] and wants to wait
    /// without holding anything of its own meanwhile.
    pub fn wait_root_writer(&self, ro: u32, timeout: std::time::Duration) -> bool {
        match self.write_mutex.get(ro as usize) {
            Some(lock) => lock.wait_free(timeout),
            None => true,
        }
    }
    /// `_write_mutex[ro]`.
    pub(crate) fn root_write_lock(&self, ro: u32) -> &RootWriteLock {
        &self.write_mutex[ro as usize]
    }

    /// `alloc_session_num`: one of the 64 session numbers (a bit of
    /// `session_data::free_sessions`), and with it a read lock and the session's
    /// slots in the mapped state.
    ///
    /// `kind` is what the session is for, stored in the number's I/O block
    /// ([`crate::session_io`]) as soon as the number is had. (Taking the
    /// number acquires what giving it back released: the kind stored here
    /// comes after the last owner's clearing of it, on every machine. Between
    /// the taking and the store a sampler sees the number in use with no
    /// kind, as it does between the clearing and the giving back in
    /// `end_session`.)
    pub(crate) fn begin_session(&self, kind: crate::SessionKind) -> Result<u32> {
        if self.read_only() || self.rw().closed {
            return Err(Error::InvalidArgument(
                "sessions exist on a store that is open for writing and not closed".into(),
            ));
        }
        let free = self.header.atomic_u64(state::session_data::FREE_SESSIONS);
        let mut bits = free.load(Relaxed);
        let num = loop {
            if bits == 0 {
                return Err(Error::InvalidArgument(
                    "all 64 allocator sessions are in use".into(),
                ));
            }
            let n = bits.trailing_zeros();
            match free.compare_exchange_weak(bits, bits & !(1u64 << n), Acquire, Relaxed) {
                Ok(_) => break n,
                Err(now) => bits = now,
            }
        };
        self.session_io(num).set_kind(Some(kind));
        self.rw().sessions.fetch_add(1, Relaxed);
        Ok(num)
    }
    /// `release_session_num`.
    pub(crate) fn end_session(&self, num: u32) {
        self.session_io(num).set_kind(None);
        // (released: see `begin_session`)
        self.header
            .atomic_u64(state::session_data::FREE_SESSIONS)
            .fetch_or(1u64 << num, Release);
        self.rw().sessions.fetch_sub(1, Relaxed);
    }
    /// `session_data::next_session_segment_seq`.
    pub(crate) fn next_session_segment_seq(&self, session: u32) -> u32 {
        let at = state::session_data::SESSION_SEG_SEQ + session as usize * 4;
        let next = self.header.read::<u32>(at).wrapping_add(1);
        self.header.write::<u32>(at, next);
        next
    }
    /// `session_data::add_bytes_written`.
    pub(crate) fn add_bytes_written(&self, session: u32, bytes: u64) {
        // One writer (the session's thread): a load and a store, no locked add.
        // An atomic, so that the health sampler may load it meanwhile.
        let total = self
            .header
            .atomic_u64(state::session_data::TOTAL_BYTES_WRITTEN + session as usize * 8);
        total.store(total.load(Relaxed).wrapping_add(bytes), Relaxed);
    }
    /// The read-lock word of a session (`read_lock_queue::get_session_lock`).
    pub(crate) fn session_rlock(&self, session: u32) -> &AtomicU64 {
        use state::read_lock_queue as rlq;
        self.header
            .atomic_u64(rlq::SESSION_LOCKS + session as usize * rlq::SESSION_LOCK_STRIDE)
    }
    /// Sessions alive.
    pub fn session_count(&self) -> u32 {
        match &self.files {
            Files::ReadWrite(rw) => rw.sessions.load(Relaxed),
            Files::ReadOnly { .. } => 0,
        }
    }

    /// The flush failure this store stopped at ([`Error::FlushFailed`]), if a
    /// flush of it has failed: an `msync`, an `fsync` or the `mprotect` of a
    /// sync, of a commit, a sync or the close. The first one stays; every
    /// later sync, commit and close returns it again and flushes nothing.
    /// C++ ends the process at the same failure (`sal::fail_durable_io`).
    pub fn flush_failure(&self) -> Option<Error> {
        let Files::ReadWrite(rw) = &self.files else {
            return None;
        };
        rw.flush_failed.get().map(|first| Error::FlushFailed {
            operation: first.operation,
            path: first.path.clone(),
            os_error: first.os_error,
        })
    }
    /// Before anything that flushes, or that says something is durable:
    /// refused once a flush has failed.
    pub(crate) fn check_flushes(&self) -> Result<()> {
        match self.flush_failure() {
            Some(failure) => Err(failure),
            None => Ok(()),
        }
    }
    /// The outcome of one call of a flush. A failure becomes the store's (the
    /// first one stays) and is returned as [`Error::FlushFailed`]. A call
    /// that succeeded is the store's failure too once another thread's has
    /// failed: a sync or a commit that was under way when the flush of
    /// another failed does not come back as done. (One whose last call was
    /// answered before the failure was recorded here is done: nothing orders
    /// the two, as nothing orders a C++ commit's return and another thread's
    /// exit.)
    pub(crate) fn flushed(&self, operation: &'static str, outcome: Result<()>) -> Result<()> {
        let (path, os_error) = match outcome {
            Ok(()) => return self.check_flushes(),
            Err(Error::Io { path, source }) => (path, source.raw_os_error().unwrap_or(0)),
            Err(other) => return Err(other),
        };
        let _ = self.rw().flush_failed.set(FlushFailure {
            operation,
            path,
            os_error,
        });
        self.check_flushes()
    }

    /// `allocator::sync(st)`: the commit's flush of what is not per session. The
    /// segment file's `fsync` for `fsync` and above, and the roots file.
    pub(crate) fn sync_roots_and_data(&self, st: SyncType) -> Result<()> {
        // (whatever the level: after a failed flush no commit goes through)
        self.check_flushes()?;
        if st < SyncType::MsyncSync {
            return Ok(());
        }
        let rw = self.rw();
        rw.commit_flushes.fetch_add(1, Relaxed);
        if st >= SyncType::Fsync {
            self.flushed("fsync of the segment file", rw.segs.fsync(false))?;
        }
        self.flushed(
            "sync of the roots file",
            rw.roots.sync(st == SyncType::Full),
        )
    }

    // ── deferred releases ───────────────────────────────────────────────────

    pub(crate) fn release_state(&self) -> &crate::release::ReleaseState {
        &self.health.release
    }
    pub(crate) fn release_queue(
        &self,
        session: u32,
    ) -> crate::mapped_memory::release_queue::ReleaseQueue<'_> {
        crate::mapped_memory::release_queue::ReleaseQueue::of_session(&self.header, session)
    }
    /// Entries in the 64 release queues now.
    pub(crate) fn release_queued_now(&self) -> u64 {
        crate::health::queue_usage(
            self.header,
            state::session_data::RELEASE_QUEUE,
            state::session_data::RELEASE_QUEUE_SIZE,
        )
    }
    /// Whether a release thread is running (deferred releases are applied).
    pub fn release_thread_running(&self) -> bool {
        self.release_state().running.load(Relaxed)
    }
    /// C++ `post_release(adr)`: gives up one reference to `address` from a
    /// thread that has no session (a shared tree dropped anywhere). Returns at
    /// once: the release thread applies it. With no release thread running,
    /// the reference waits until one is started or the store is closed, which
    /// applies everything.
    pub fn post_release(&self, address: PtrAddress) {
        if !address.is_null() && !self.read_only() {
            self.release_state().post(address);
        }
    }
    /// C++ `total_pending_releases()`: references that wait to be given up
    /// (queued, posted, or being destroyed by the release thread). 0: every
    /// deferred release has been applied, and a count of the store's objects
    /// is exact.
    pub fn pending_releases(&self) -> u64 {
        self.release_state().pending(|| self.release_queued_now())
    }
    /// The deferred releases' counters ([`crate::ReleaseStats`]).
    pub fn release_stats(&self) -> crate::ReleaseStats {
        self.release_state().stats(|| self.release_queued_now())
    }
    /// Waits until nothing is pending ([`Allocator::pending_releases`]) or
    /// `timeout` has passed; true when nothing is. (What the C++ engines call
    /// `wait_for_compactor`: it waits for the release thread, not for the
    /// compactor.)
    pub fn wait_for_releases(&self, timeout: std::time::Duration) -> bool {
        let end = std::time::Instant::now() + timeout;
        loop {
            if self.pending_releases() == 0 {
                return true;
            }
            if std::time::Instant::now() >= end {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// How many commits of this process flushed to the device (a commit at a
    /// sync level below `msync_sync` publishes without flushing and is not
    /// counted). Since the store was opened.
    pub fn commit_flushes(&self) -> u64 {
        if self.read_only() {
            return 0;
        }
        self.rw().commit_flushes.load(Relaxed)
    }

    /// Closes the store as `allocator::~allocator` does with its threads stopped:
    /// trailing free segments are cut from the segment file, and the control
    /// state is flushed when the sync mode asks for it (`sync_control_state`).
    /// No session may be alive. The engine writes the clean `shutdown` record
    /// after this returns.
    pub fn close(mut self) -> Result<()> {
        self.close_impl()
    }
    /// [`Allocator::close`] for an owner that keeps the value (to drop it after
    /// writing its own closing record). Reads of the store remain possible; no
    /// further session may be started.
    pub fn close_in_place(&mut self) -> Result<()> {
        self.close_impl()
    }
    fn close_impl(&mut self) -> Result<()> {
        if self.read_only() || self.rw().closed {
            return Ok(());
        }
        // A store whose flush failed is not closed: it stays as a process that
        // died would leave it, and its next read-write open recovers it.
        self.check_flushes()?;
        if self.rw().sessions.load(Relaxed) != 0 {
            return Err(Error::InvalidArgument(
                "a session outlived its allocator's close".into(),
            ));
        }
        // drain_releases_stopped: the threads are stopped; what is still
        // queued or posted is applied here, so that a clean close leaks nothing
        crate::release::drain_stopped(self)?;
        // No session is alive, so no read lock is held: everything the compactor
        // queued comes back before the free tail is cut.
        self.read_lock_queue().reset_all_session_locks();
        self.recycle_segments()?;
        // truncate_free_tail_stopped: the tail's pages are unmapped here. A
        // health sample may be reading the close time in a segment's footer
        // (`compactor::sealed_ms_for`, with a wait since sealing set), of a
        // segment it saw read-only a moment ago: none is under way while the
        // tail is cut, and one that comes meanwhile waits and counts the
        // segments that are left. (After `close_in_place` a reader goes on
        // answering, as before.)
        self.truncate_free_tail_recycled()?;
        // sync_control_state
        let st = SyncType::from_raw(self.rw().cfg.sync_mode).unwrap_or(SyncType::None);
        if st >= SyncType::Fsync {
            let full = st == SyncType::Full;
            let rw = self.rw();
            let control_state = self
                .ptrs
                .sync(full)
                .and_then(|()| rw.iref.sync(full))
                .and_then(|()| rw.header.sync(full))
                .and_then(|()| rw.segs.sync(full))
                .and_then(|()| rw.roots.sync(full));
            self.flushed("sync of the store's files at close", control_state)?;
        }
        self.rw_mut().closed = true;
        Ok(())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
    /// The layout stamp found in the `header` file.
    pub fn layout_stamp(&self) -> u64 {
        self.layout_stamp
    }
    /// The header types the store's writers registered (`types.bin`), bit `t` for
    /// type `t`; `None` if the file is absent or not a types file.
    pub fn registered_types(&self) -> Option<u128> {
        self.registered_types
    }
    /// `allocator_state::_config` as the last writer left it.
    pub fn config(&self) -> crate::config::RuntimeConfig {
        use crate::config::RuntimeConfig as C;
        let h = self.header;
        let at = state::OFFSET_CONFIG;
        if h.len() < at + size_of::<C>() {
            return C::default();
        }
        C {
            read_only: h.read::<u8>(at + offset_of!(C, read_only)),
            max_pinned_cache_size_mb: h.read::<u64>(at + offset_of!(C, max_pinned_cache_size_mb)),
            read_cache_window_sec: h.read::<u64>(at + offset_of!(C, read_cache_window_sec)),
            enable_read_cache: h.read::<u8>(at + offset_of!(C, enable_read_cache)),
            sync_mode: h.read::<u32>(at + offset_of!(C, sync_mode)) as i32,
            write_protect_on_commit: h.read::<u8>(at + offset_of!(C, write_protect_on_commit)),
            checksum_on_commit: h.read::<u8>(at + offset_of!(C, checksum_on_commit)),
            checksum_on_compact: h.read::<u8>(at + offset_of!(C, checksum_on_compact)),
            update_checksum_on_upsert: h.read::<u8>(at + offset_of!(C, update_checksum_on_upsert)),
            validate_checksum_on_compact: h
                .read::<u8>(at + offset_of!(C, validate_checksum_on_compact)),
            update_checksum_on_compact: h
                .read::<u8>(at + offset_of!(C, update_checksum_on_compact)),
            update_checksum_on_modify: h.read::<u8>(at + offset_of!(C, update_checksum_on_modify)),
            compact_pinned_unused_threshold_mb: h
                .read::<u8>(at + offset_of!(C, compact_pinned_unused_threshold_mb)),
            compact_unpinned_unused_threshold_mb: h
                .read::<u8>(at + offset_of!(C, compact_unpinned_unused_threshold_mb)),
            max_database_size: h.read::<i64>(at + offset_of!(C, max_database_size)),
            min_free_disk_space: h.read::<i64>(at + offset_of!(C, min_free_disk_space)),
        }
    }

    /// The control blocks.
    pub fn control_blocks(&self) -> &ControlBlockAlloc {
        &self.ptrs
    }

    /// The record of root `index`.
    pub fn root_record(&self, index: u32) -> Result<RootObjectRecord> {
        if index >= ROOT_COUNT {
            return Err(Error::InvalidArgument(format!(
                "root index {index} out of range"
            )));
        }
        let at = index as usize * size_of::<RootObjectRecord>();
        if at + size_of::<RootObjectRecord>() > self.roots.len() {
            return Err(Error::corrupt("roots file shorter than the root table"));
        }
        Ok(RootObjectRecord {
            tree: self.roots.atomic_u64(at).load(Acquire),
            version: self.roots.atomic_u64(at + 8).load(Relaxed),
            check: self.roots.atomic_u64(at + 16).load(Relaxed),
        })
    }
    /// `allocator_session::get_root`, without the reference a session takes: the
    /// address of root `index`'s tree, null for an empty root.
    pub fn get_root(&self, index: u32) -> Result<PtrAddress> {
        Ok(TreeId::unpack(self.root_record(index)?.tree).root)
    }
    /// `root_object_record::version_for`: the commit number of root `index`, or
    /// `None` when the record's check word does not match its tree and version.
    pub fn root_version(&self, index: u32) -> Result<Option<u64>> {
        let r = self.root_record(index)?;
        Ok((root_object_check(r.tree, r.version) == r.check).then_some(r.version))
    }

    /// The control block word of `address`.
    #[inline(always)]
    pub fn control_block(&self, address: PtrAddress) -> Option<ControlBlockData> {
        self.ptrs.get(address)
    }

    /// The object at byte `offset` of the segment file, which must carry `address`.
    #[inline(always)]
    pub(crate) fn object_at(&self, address: PtrAddress, offset: u64) -> Result<Object<'_>> {
        let len = self.segs_len() as u64;
        if offset >= len || len - offset < AllocHeader::SIZE as u64 {
            return Err(self.bad_address(address, "is located beyond the segment file"));
        }
        let offset = offset as usize;
        let header = self.segs.read::<AllocHeader>(offset);
        let size = header.size() as u64;
        if size < AllocHeader::SIZE as u64
            || size % crate::config::CACHELINE_SIZE as u64 != 0
            || offset as u64 % SEGMENT_SIZE + size > SEGMENT_END_POS
            || size > len - offset as u64
        {
            return Err(self.bad_address(address, "has a size that does not fit its segment"));
        }
        if header.address() != address {
            return Err(self.bad_address(address, "is located at another object"));
        }
        Ok(Object {
            // SAFETY: the range lies inside the mapped segment file (just checked;
            // the file only shrinks under `&mut self`). That nothing writes these
            // bytes while the slice is alive is the caller's to ensure: see
            // `Reader::resolve` for the two rules (the read lock; no in-place
            // change of what another session can reach), and the session for the
            // bytes of its own allocations and modifications.
            bytes: unsafe { self.segs.slice(offset, size as usize) },
            header_type: header.header_type(),
        })
    }

    #[cold]
    #[inline(never)]
    fn bad_address(&self, address: PtrAddress, why: &str) -> Error {
        Error::corrupt(format!("address {} {why}", address.0))
    }
}

impl Drop for Allocator {
    fn drop(&mut self) {
        // A store dropped without `close` is closed the same way, unless the thread
        // is unwinding: a panic in the middle of a write must not look like a clean
        // close. (The engine writes the clean record; see its `Drop`.)
        if !std::thread::panicking() {
            let _ = self.close_impl();
        }
        // The files are unmapped when the fields drop, after this returns: no
        // health sample reads them from here on.
        self.health.retire();
    }
}

fn root_locks() -> Box<[RwLock<()>]> {
    (0..ROOT_COUNT).map(|_| RwLock::new(())).collect()
}
fn write_locks() -> Box<[RootWriteLock]> {
    (0..ROOT_COUNT).map(|_| RootWriteLock::default()).collect()
}

/// What an attempt to become a root's writer found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RootWriteAttempt {
    Taken,
    /// Another thread's transaction is the root's writer.
    Busy,
    /// A transaction started by the calling thread is the root's writer:
    /// waiting for it would be waiting for oneself.
    HeldByCaller,
}

/// `allocator::_write_mutex[root]`: one writer per root at a time.
///
/// The C++ is a `std::mutex`, locked in `start_transaction` and unlocked at
/// commit or abort. Here it is a flag under a mutex with a condition variable,
/// so that what holds it ([`crate::RootWriter`]) is not a guard of a lock (it
/// can be kept in a structure that moves between threads), and so that the
/// lock knows which thread took it: a thread that asks for a root it is
/// already writing is told so instead of being left to wait for itself.
#[derive(Default)]
pub(crate) struct RootWriteLock {
    holder: Mutex<Option<std::thread::ThreadId>>,
    released: std::sync::Condvar,
}
impl RootWriteLock {
    pub(crate) fn try_lock(&self) -> RootWriteAttempt {
        let me = std::thread::current().id();
        let mut holder = self.holder.lock().unwrap_or_else(|e| e.into_inner());
        match *holder {
            None => {
                *holder = Some(me);
                RootWriteAttempt::Taken
            }
            Some(other) if other == me => RootWriteAttempt::HeldByCaller,
            Some(_) => RootWriteAttempt::Busy,
        }
    }
    /// Waits for the root's writer to finish and takes its place. Does not
    /// wait when the writer was started by this thread.
    pub(crate) fn lock(&self) -> RootWriteAttempt {
        let me = std::thread::current().id();
        let mut holder = self.holder.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match *holder {
                None => {
                    *holder = Some(me);
                    return RootWriteAttempt::Taken;
                }
                Some(other) if other == me => return RootWriteAttempt::HeldByCaller,
                Some(_) => {
                    holder = self
                        .released
                        .wait(holder)
                        .unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }
    /// Waits until the root has no writer, or `timeout` has passed. True when
    /// it has none now (it may have one again by the time the caller looks).
    pub(crate) fn wait_free(&self, timeout: std::time::Duration) -> bool {
        let holder = self.holder.lock().unwrap_or_else(|e| e.into_inner());
        if holder.is_none() {
            return true;
        }
        let (holder, _) = self
            .released
            .wait_timeout(holder, timeout)
            .unwrap_or_else(|e| e.into_inner());
        holder.is_none()
    }
    pub(crate) fn unlock(&self) {
        *self.holder.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.released.notify_all();
    }
}

pub(crate) fn destroy_context<'a>(
    pending: &'a mut Vec<PtrAddress>,
    iref: &'a ImplicitRefPool,
) -> DestroyContext<'a> {
    DestroyContext { pending, iref }
}

/// `allocator::reserve_segments`: segments kept out of ordinary writes once the
/// store cannot grow, `COMPACTOR_RESERVE_SEGMENTS` of them for the compactor alone
/// and the rest for removes.
pub const RESERVE_SEGMENTS: u64 = COMPACTOR_RESERVE_SEGMENTS + REMOVE_RESERVE_SEGMENTS;
pub const COMPACTOR_RESERVE_SEGMENTS: u64 = 2;
pub const REMOVE_RESERVE_SEGMENTS: u64 = 2;
/// `allocator::metadata_slots_per_write`.
pub const METADATA_SLOTS_PER_WRITE: u64 = 8192;

/// `sizeof(mapped_memory::session_operation_stats)`: a header and 64 slots of 25
/// counters, each aligned to the cache line.
const SESSION_OPS_BYTES: usize = crate::health::session_ops::BYTES;
const SESSION_OPS_MAGIC: u64 = crate::health::session_ops::MAGIC;
/// `session_operation_count`.
const SESSION_OPERATION_COUNT: u32 = crate::health::SESSION_OPERATION_COUNT as u32;

/// `session_operation_stats::reset()`.
fn reset_session_ops(r: MemRegion) {
    r.fill(0, SESSION_OPS_BYTES.min(r.len()), 0);
    r.write::<u64>(0, SESSION_OPS_MAGIC);
    r.write::<u32>(8, 1); // schema_version
    r.write::<u32>(12, 64); // session_cap
    r.write::<u32>(16, SESSION_OPERATION_COUNT);
}

/// `new (file) allocator_state()` and the stamp: what a header file holds before
/// its first opener configures it. Everything is zero except what is set here
/// (checked against the C++ constructor by `psitri_interop_gen --fresh-header`,
/// see `tests/`). The stamp's magic is stored last, as in C++.
fn fresh_allocator_state(h: MemRegion) {
    use state::{cache_difficulty as cd, read_lock_queue as rlq, session_data as sd};
    h.atomic_u64(state::OFFSET_MAGIC).store(0, Relaxed);
    h.fill(0, state::NATIVE_STATE_SIZE, 0);
    // runtime_config(): replaced by the opener's configuration right after
    // cache_difficulty_state(): 32 segments of cache, now, the default window
    h.write::<u64>(cd::TOTAL_CACHE_SIZE, 32 * SEGMENT_SIZE);
    h.write::<u64>(
        cd::LAST_UPDATE,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_micros() as u64),
    );
    h.write::<u64>(cd::FREQUENCY_WINDOW_MS, 60_000);
    h.write::<u64>(cd::CACHE_DIFFICULTY, cd::INITIAL_DIFFICULTY);
    // session_rlock: not locked
    for i in 0..64 {
        h.atomic_u64(rlq::SESSION_LOCKS + i * rlq::SESSION_LOCK_STRIDE)
            .store(u32::MAX as u64, Relaxed);
    }
    // session_data: every session number free
    h.atomic_u64(sd::FREE_SESSIONS).store(!0, Relaxed);
    h.atomic_u64(state::OFFSET_LAYOUT)
        .store(state::NATIVE_LAYOUT_STAMP, Relaxed);
    h.atomic_u64(state::OFFSET_MAGIC)
        .store(state::HEADER_MAGIC, Release);
}

/// The bytes of a new `header` file that are not zero, as `(offset, bytes)` runs:
/// for the test that compares them with the C++ constructor's.
#[doc(hidden)]
pub fn fresh_header_image() -> Vec<u8> {
    let mut image = vec![0u8; state::NATIVE_STATE_SIZE];
    // SAFETY: the vector outlives the region, which is used only in this function.
    let region = unsafe { MemRegion::new(image.as_mut_ptr(), image.len()) };
    fresh_allocator_state(region);
    image
}

/// `address_space_for`: how many segments of address space to reserve for the
/// segment file. No limit configured: what the filesystem could ever hold. A
/// limit: four times it, at least 64 GiB. Never less than the file already is.
fn address_space_segments(dir: &Path, cfg: &RuntimeConfig) -> u32 {
    let most = MAX_DATABASE_SIZE;
    let mut want = most;
    if cfg.max_database_size > 0 && (cfg.max_database_size as u64) < most {
        let limit = cfg.max_database_size as u64;
        want = most.min((if limit > most / 4 { most } else { limit * 4 }).max(64 * GB));
    } else if let Some(capacity) = disk_capacity_bytes(dir) {
        if capacity != 0 {
            want = capacity.min(most);
        }
    }
    if let Ok(md) = std::fs::metadata(dir.join("segs")) {
        want = want.max(md.len().min(most));
    }
    ((want / SEGMENT_SIZE).max(8)) as u32
}

fn statvfs(dir: &Path) -> Option<libc::statvfs> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: a zeroed statvfs is a valid out-parameter; `path` is NUL-terminated.
    let mut vfs: libc::statvfs = unsafe { core::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::statvfs(path.as_ptr(), &mut vfs) } != 0 {
        return None;
    }
    Some(vfs)
}
// (the fields of `statvfs` are of different integer types on different systems)
#[allow(clippy::unnecessary_cast)]
fn disk_free_bytes(dir: &Path) -> Option<u64> {
    statvfs(dir).map(|v| v.f_bavail as u64 * v.f_frsize as u64)
}
#[allow(clippy::unnecessary_cast)]
fn disk_capacity_bytes(dir: &Path) -> Option<u64> {
    statvfs(dir).map(|v| v.f_blocks as u64 * v.f_frsize as u64)
}

/// C++ `check_store_format`, for a writer: `Ok(true)` when the header is to be
/// built anew (absent, empty, or never stamped: its creation was interrupted),
/// `Ok(false)` when it carries this target's stamp.
fn check_store_format_rw(dir: &Path, header_path: &Path) -> Result<bool> {
    let Ok(md) = std::fs::metadata(header_path) else {
        return Ok(true);
    };
    if md.len() == 0 {
        return Ok(true);
    }
    use std::io::Read;
    let mut head = [0u8; 256];
    let mut got = 0;
    let mut file = std::fs::File::open(header_path).map_err(|e| Error::io(header_path, e))?;
    while got < head.len() {
        match file.read(&mut head[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) => return Err(Error::io(header_path, e)),
        }
    }
    let incompatible = |magic, layout| Error::IncompatibleStore {
        path: dir.to_path_buf(),
        found_magic: magic,
        found_layout: layout,
    };
    if got < 16 {
        return Err(incompatible(!0, 0));
    }
    let magic = pod::u64_at(&head, 0).unwrap_or(0);
    let layout = pod::u64_at(&head, 8).unwrap_or(0);
    if magic == state::HEADER_MAGIC
        && layout == state::NATIVE_LAYOUT_STAMP
        && md.len() as usize >= state::NATIVE_STATE_SIZE
    {
        return Ok(false);
    }
    if magic == 0 && layout == state::NATIVE_LAYOUT_STAMP {
        return Ok(true); // this layout was being created when its owner died
    }
    if magic == 0 && layout == 0 && head[16..got].iter().all(|&b| b == 0) {
        return Ok(true); // never stamped
    }
    Err(incompatible(magic, layout))
}

/// C++ `check_store_format`, for a reader: the stamp must be a known one and the
/// header complete. (A header that was never stamped is a store still being
/// created; the C++ writer goes on to create it, a reader has nothing to read.)
fn check_store_format(dir: &Path, header: &[u8]) -> Result<u64> {
    let magic = pod::u64_at(header, state::OFFSET_MAGIC);
    let layout = pod::u64_at(header, state::OFFSET_LAYOUT);
    let (Some(magic), Some(layout)) = (magic, layout) else {
        // empty, or too short to be a header of any format
        return if header.is_empty() {
            Err(Error::NotCleanlyClosed {
                path: dir.to_path_buf(),
            })
        } else {
            Err(Error::IncompatibleStore {
                path: dir.to_path_buf(),
                found_magic: magic.unwrap_or(0),
                found_layout: 0,
            })
        };
    };
    // Only the stamp of this target's layout is accepted, as in C++: a store written
    // where the cache line is 64 bytes is refused where it is 128 and the reverse
    // (see mapped_memory::allocator_state).
    if magic == state::HEADER_MAGIC && layout == state::NATIVE_LAYOUT_STAMP {
        if let Some(struct_size) = state::layout_of_stamp(layout) {
            if header.len() >= struct_size {
                return Ok(layout);
            }
        }
    }
    if magic == 0 && (layout == 0 || layout == state::NATIVE_LAYOUT_STAMP) {
        // never stamped, or being created when its owner died: nothing to read yet.
        // (An all-zero stamp over a non-zero configuration is a header of an older
        // format in C++; for a reader both are "cannot be read".)
        let head = &header[16..header.len().min(256)];
        if layout != 0 || head.iter().all(|&b| b == 0) {
            return Err(Error::NotCleanlyClosed {
                path: dir.to_path_buf(),
            });
        }
    }
    Err(Error::IncompatibleStore {
        path: dir.to_path_buf(),
        found_magic: magic,
        found_layout: layout,
    })
}

fn read_types(path: &Path) -> Option<u128> {
    let bytes = std::fs::read(path).ok()?;
    if pod::u64_at(&bytes, 0)? != TYPES_FILE_MAGIC {
        return None;
    }
    let lo = pod::u64_at(&bytes, 8)?;
    let hi = pod::u64_at(&bytes, 16)?;
    Some(lo as u128 | (hi as u128) << 64)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn empty_root_record_checks() {
        // a fresh record is store(null_tree_id, 0)
        let null = TreeId {
            root: crate::numbers::NULL_PTR_ADDRESS,
        }
        .pack();
        assert_eq!(null, 0xFFFF_FFFF);
        assert_ne!(root_object_check(null, 0), 0);
        assert_ne!(root_object_check(null, 0), root_object_check(null, 1));
    }
    #[test]
    fn stamps() {
        assert_eq!(
            state::AllocatorState64::LAYOUT_STAMP,
            (1 << 48) | 93_616_640
        );
        assert_eq!(
            state::AllocatorState128::LAYOUT_STAMP,
            (1 << 48) | 93_637_376
        );
        let mut h = vec![0u8; 64];
        // unknown layout version
        h[0..8].copy_from_slice(&state::HEADER_MAGIC.to_le_bytes());
        h[8..16].copy_from_slice(&((2u64 << 48) | 93_637_376).to_le_bytes());
        assert!(matches!(
            check_store_format(Path::new("x"), &h),
            Err(Error::IncompatibleStore { .. })
        ));
        // the other line size's layout
        let other = if state::HARDWARE_CACHELINE_SIZE == 128 {
            state::AllocatorState64::LAYOUT_STAMP
        } else {
            state::AllocatorState128::LAYOUT_STAMP
        };
        let mut big = vec![0u8; 93_637_376];
        big[0..8].copy_from_slice(&state::HEADER_MAGIC.to_le_bytes());
        big[8..16].copy_from_slice(&other.to_le_bytes());
        assert!(matches!(
            check_store_format(Path::new("x"), &big),
            Err(Error::IncompatibleStore { .. })
        ));
        big[8..16].copy_from_slice(&state::NATIVE_LAYOUT_STAMP.to_le_bytes());
        assert_eq!(
            check_store_format(Path::new("x"), &big).unwrap(),
            state::NATIVE_LAYOUT_STAMP
        );
        // this target's stamp but a truncated header
        h[8..16].copy_from_slice(&state::NATIVE_LAYOUT_STAMP.to_le_bytes());
        assert!(matches!(
            check_store_format(Path::new("x"), &h),
            Err(Error::IncompatibleStore { .. })
        ));
        // never stamped
        let z = vec![0u8; 4096];
        assert!(matches!(
            check_store_format(Path::new("x"), &z),
            Err(Error::NotCleanlyClosed { .. })
        ));
    }
}

#[cfg(test)]
mod root_write_lock_tests {
    use super::{RootWriteAttempt, RootWriteLock};
    use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
    use std::time::{Duration, Instant};

    #[test]
    fn one_writer_at_a_time_and_no_thread_waits_for_itself() {
        let lock = RootWriteLock::default();
        assert_eq!(lock.try_lock(), RootWriteAttempt::Taken);
        // the holder asks again: told so, by both forms, at once
        assert_eq!(lock.try_lock(), RootWriteAttempt::HeldByCaller);
        let started = Instant::now();
        assert_eq!(lock.lock(), RootWriteAttempt::HeldByCaller);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!lock.wait_free(Duration::from_millis(1)));
        std::thread::scope(|scope| {
            // another thread: busy for `try_lock`, a wait for `lock`
            scope
                .spawn(|| assert_eq!(lock.try_lock(), RootWriteAttempt::Busy))
                .join()
                .unwrap();
            let waiter = scope.spawn(|| {
                assert_eq!(lock.lock(), RootWriteAttempt::Taken);
                lock.unlock();
            });
            std::thread::sleep(Duration::from_millis(30));
            assert!(!waiter.is_finished(), "the second writer did not wait");
            // unlocked by a thread that did not lock it (a transaction that moved)
            scope.spawn(|| lock.unlock()).join().unwrap();
            waiter.join().unwrap();
        });
        assert!(lock.wait_free(Duration::from_millis(1)));
        assert_eq!(lock.try_lock(), RootWriteAttempt::Taken);
        lock.unlock();
    }

    #[test]
    fn writers_take_turns() {
        let lock = RootWriteLock::default();
        let (inside, turns) = (AtomicU64::new(0), AtomicU64::new(0));
        let rounds = if cfg!(miri) { 20 } else { 20_000 };
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..rounds {
                        assert_eq!(lock.lock(), RootWriteAttempt::Taken);
                        assert_eq!(inside.fetch_add(1, SeqCst), 0, "two writers at once");
                        turns.fetch_add(1, SeqCst);
                        inside.fetch_sub(1, SeqCst);
                        lock.unlock();
                    }
                });
            }
        });
        assert_eq!(turns.load(SeqCst), 4 * rounds);
    }
}
