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
//! What is here: steps 1 and 2 of `docs/rust_port_plan.md` for the allocator, and of
//! step 5 the allocator itself: creating and opening a store for writing
//! ([`Allocator::open_read_write`]), one [`AllocatorSession`] (segments, objects,
//! control blocks, reference counts, admission against the store's limits, sync and
//! commit), a clean close. What is not: more than one session, reader locks that
//! anything waits on, recovery, the compactor and the other background threads
//! (see [`allocator`]).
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
//! (`MemRegion`), [`allocator`] and [`allocator_session`], and rests on two rules,
//! spelled out there: the bookkeeping words of the files are reached only through
//! atomics and unaligned loads and stores, never through a slice; and the bytes of
//! an object are handed out as a slice only under the borrow of the one session,
//! which holds the allocator mutably (shared slices to read, one exclusive slice to
//! build or change one object).

#[cfg(not(target_endian = "little"))]
compile_error!("the mapped files of sal are little-endian; this crate does not convert");
#[cfg(not(target_pointer_width = "64"))]
compile_error!("sal maps files larger than a 32-bit address space");

pub mod alloc_header;
pub mod allocator;
pub mod allocator_session;
mod block_allocator;
pub mod config;
pub mod control_block;
pub mod control_block_alloc;
pub mod error;
mod implicit_ref_pool;
pub mod location;
pub mod mapped_memory;
pub mod mapping;
pub mod numbers;
pub mod pod;
pub mod shutdown_record;

pub use alloc_header::{AllocHeader, HeaderType, PtrAddressSeq, SyncHeader};
pub use allocator::{
    Allocator, DestroyContext, Object, ObjectTypeOps, OpenMode, RootObjectRecord, StorageUsage,
};
pub use allocator_session::AllocatorSession;
pub use config::{RuntimeConfig, SyncType};
pub use config::{CACHELINE_SIZE, SEGMENT_SIZE};
pub use control_block::{ControlBlock, ControlBlockData};
pub use error::{Error, Result};
pub use location::Location;
pub use numbers::{PtrAddress, NULL_PTR_ADDRESS};
