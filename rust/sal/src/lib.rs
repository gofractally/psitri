//! `sal`: the layout of the files psitri's segment allocator maps, and a read-only
//! view of a store that was closed cleanly.
//!
//! This crate mirrors the C++ library `libraries/sal`. Each module names the header
//! it was taken from; the types keep the C++ names (in Rust case) and the fields the
//! C++ field names without the leading underscore.
//!
//! The mapped files are read as the bytes the C++ wrote. The C++ builds only for
//! little-endian targets with the clang/GCC ABI, where the first bitfield of a word
//! occupies its least significant bits; the accessors here decode the same bits with
//! shifts and masks.
//!
//! What is here: steps 1 and 2 of `docs/rust_port_plan.md` for the allocator. What
//! is not: sessions, reader locks, allocation, sync, recovery, the compactor.
//!
//! # Safety model of the read-only view
//!
//! [`Allocator::open_read_only`] maps the files `PROT_READ` and takes a shared
//! `flock` on each, as the C++ read-only open does; a C++ writer takes an exclusive
//! one, so the two exclude each other. Every byte handed out is borrowed from the
//! mapping for the lifetime of the `Allocator`. That is sound as long as no process
//! that ignores the lock writes to or truncates the files; such a process can make
//! any mapping reader fault, in C++ as here.

#[cfg(not(target_endian = "little"))]
compile_error!("the mapped files of sal are little-endian; this crate does not convert");
#[cfg(not(target_pointer_width = "64"))]
compile_error!("sal maps files larger than a 32-bit address space");

pub mod alloc_header;
pub mod allocator;
pub mod config;
pub mod control_block;
pub mod control_block_alloc;
pub mod error;
pub mod location;
pub mod mapped_memory;
pub mod mapping;
pub mod numbers;
pub mod pod;
pub mod shutdown_record;

pub use alloc_header::{AllocHeader, HeaderType, PtrAddressSeq, SyncHeader};
pub use allocator::{Allocator, Object, RootObjectRecord};
pub use config::{CACHELINE_SIZE, SEGMENT_SIZE};
pub use control_block::{ControlBlock, ControlBlockData};
pub use error::{Error, Result};
pub use location::Location;
pub use numbers::{PtrAddress, NULL_PTR_ADDRESS};
