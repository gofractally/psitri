//! `sal`: the files psitri's segment allocator maps: their layout, a read-only
//! view of a store that was closed cleanly, and a writer.
//!
//! This crate mirrors the C++ library `libraries/sal`. Each module names the header
//! it was taken from; the types keep the C++ names (in Rust case) and the fields the
//! C++ field names without the leading underscore.
//!
//! The mapped files are read and written as the bytes the C++ reads and writes. The
//! C++ builds only for little-endian targets with the clang/GCC ABI, where the first
//! bitfield of a word occupies its least significant bits; the accessors here decode
//! the same bits with shifts and masks.
//!
//! What is here: the layout of the mapped files and a read-only view of a store
//! that was closed cleanly (steps 1 and 2 of `docs/rust_port_plan.md`); the
//! allocator opened for writing ([`Allocator::open_read_write`]): sessions on any
//! number of threads ([`AllocatorSession`]: the read lock, objects, control
//! blocks, reference counts, roots, admission against the store's limits, sync
//! and commit), the compactor and the recycling of the segments it empties
//! ([`compactor`]), recovery of a store that was not closed cleanly
//! ([`recovery`]), checksums (XXH3, as the C++ computes them), a clean close.
//! What is not: the C++ segment provider thread, release thread and read-bit
//! decay (see [`allocator`]), `mlock`, hole punching, the read cache.
//!
//! # Safety model of the read-only view
//!
//! [`Allocator::open_read_only`] maps the files `PROT_READ` and takes a shared
//! `flock` on each, as the C++ read-only open does; a C++ writer takes an exclusive
//! one, so the two exclude each other. Every byte handed out is borrowed from the
//! mapping for the lifetime of the `Allocator`. That is sound as long as no process
//! that ignores the lock writes to or truncates the files; such a process can make
//! any mapping reader fault, in C++ as here.
//!
//! # Safety model of the writer
//!
//! A writer maps the files shared and writable under the exclusive `flock` the C++
//! writer takes. All `unsafe` that touches the mappings is in [`mapping`]
//! (`MemRegion`), [`allocator`], [`allocator_session`], [`compactor`] and
//! [`recovery`], and rests on these rules, spelled out there:
//!
//! * The bookkeeping words of the files are reached only through atomics and
//!   unaligned loads and stores, never through a slice.
//! * The bytes of an object are handed out as a shared slice only through a
//!   [`Reader`]: under a session's read lock, which keeps the segment the bytes
//!   lie in from being reused, and for objects that are immutable because more
//!   than their one owner can reach them.
//! * The bytes of an object are handed out as an exclusive slice only to the
//!   session that is building it (no control block points at it yet) or that
//!   holds the only reference to it on a path only it holds, and only in a
//!   segment that session owns, which the compactor does not walk.
//!
//! The second and third rest on the reference protocol of the engine (an address
//! is read from a root one holds or from an object so reached; an object is
//! changed in place only by its single owner), which the compiler does not
//! check: see [`Reader::resolve`].

#[cfg(not(target_endian = "little"))]
compile_error!("the mapped files of sal are little-endian; this crate does not convert");
#[cfg(not(target_pointer_width = "64"))]
compile_error!("sal maps files larger than a 32-bit address space");

pub mod alloc_header;
pub mod allocator;
pub mod allocator_session;
mod block_allocator;
pub mod compactor;
pub mod config;
pub mod control_block;
pub mod control_block_alloc;
pub mod error;
pub mod health;
mod implicit_ref_pool;
pub mod location;
pub mod mapped_memory;
pub mod mapping;
pub mod numbers;
pub mod pod;
pub mod read_cache;
pub mod recovery;
pub mod release;
mod segment_thread;
pub mod session_io;
pub mod shutdown_record;

pub use alloc_header::{AllocHeader, HeaderType, PtrAddressSeq, SyncHeader};
pub use allocator::{
    current_time_msec, Allocator, DestroyContext, Object, ObjectTypeOps, OpenMode,
    ReadCacheSettings, Reader, RecoveryContext, RootObjectRecord, StorageUsage,
};
pub use allocator_session::{AllocatorSession, CommitFailed, RootWriter};
#[doc(hidden)]
pub use block_allocator::testing_refuse_address_space_above;
pub use compactor::{
    compact_threshold_bytes, qualifies, BackgroundThreads, CompactStats, CompactThresholds,
    DefragStats, HybridCompactionConfig, DEADEST_MIN_FREED_BYTES, GIVES_A_SEGMENT_BACK,
    SEALED_NOT_KNOWN, WHOLLY_FREED_BYTES,
};
pub use config::{RuntimeConfig, SyncType};
pub use config::{CACHELINE_SIZE, MAX_COMPACT_THRESHOLD_MB, SEGMENT_SIZE};
pub use control_block::{ControlBlock, ControlBlockData};
pub use error::{Error, Result, StorageBound, StorageFull, FLUSH_FAILURE_EXIT_CODE};
pub use health::{
    HealthLimitKind, HealthReader, SegmentHealth, SessionOperation, StoreHealth,
    SESSION_OPERATION_COUNT, SESSION_OPERATION_NAMES,
};
pub use location::Location;
pub use mapped_memory::cache_difficulty::CacheTotals;
pub use mapping::{store_lock_held, wait_store_unlocked};
#[doc(hidden)]
pub use mapping::{testing_before_flush, testing_fail_flush, testing_flush_calls, FlushCall};
pub use numbers::{PtrAddress, NULL_PTR_ADDRESS};
pub use read_cache::PromoteStats;
pub use recovery::{RecoveryHooks, RecoveryStats};
pub use release::{OwnedRef, ReleaseStats, INLINE_DESTROY_BUDGET};
pub use session_io::{
    reads_per_win, SessionIoCounts, SessionIoRow, SessionKind, USER_READ_BYTES_COUNTED,
};

// The thread-safety the port claims, checked by the compiler: the allocator is
// shared by the sessions of many threads; a session may move to another thread
// but is used by one at a time (it is not `Sync`: see `allocator_session`).
const _: fn() = || {
    fn send_and_sync<T: Send + Sync>() {}
    fn send<T: Send>() {}
    send_and_sync::<Allocator>();
    send_and_sync::<HealthReader>();
    send::<AllocatorSession<'static>>();
    send::<RootWriter<'static>>();
    send_and_sync::<Reader<'static>>();
};
