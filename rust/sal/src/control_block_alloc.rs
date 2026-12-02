//! `sal/control_block_alloc.hpp`: the directory `ptrs/` with the control blocks.
//!
//! Three files: `header.bin` ([`PtrAllocHeader`]), `zone.bin` (the control blocks,
//! 2^22 per zone, indexed by `ptr_address`) and `free_list.bin` (one bit per control
//! block, set while it is free).

use crate::control_block::ControlBlockData;
use crate::error::{Error, Result};
use crate::mapping::Mapping;
use crate::numbers::PtrAddress;
use crate::pod;
use core::mem::{offset_of, size_of};
use std::path::Path;

/// `detail::ptrs_per_zone`.
pub const PTRS_PER_ZONE: u32 = 1 << 22;
/// `detail::zone_size_bytes`: 32 MiB.
pub const ZONE_SIZE_BYTES: u32 = PTRS_PER_ZONE * 8;
/// `detail::max_allocated_zones`.
pub const MAX_ALLOCATED_ZONES: u32 = ((1u64 << 32) / PTRS_PER_ZONE as u64) as u32;
/// `sizeof(detail::zone_free_list)`: the block size of `free_list.bin`.
pub const ZONE_FREE_LIST_BYTES: usize = (PTRS_PER_ZONE / 8) as usize;

/// `detail::ptr_alloc_header`: `ptrs/header.bin`. All members are atomics in C++.
#[repr(C)]
pub struct PtrAllocHeader {
    pub min_alloc_zone: u16,
    pub alloc_seq: u32,
    pub total_allocations: u64,
    pub allocated_zones: u32,
    /// The thirteen mlock diagnostics counters.
    pub mlock_stats: [u64; 13],
    pub zone_alloc_count: [u32; MAX_ALLOCATED_ZONES as usize],
}
const _: () = assert!(MAX_ALLOCATED_ZONES == 1024);
const _: () = assert!(size_of::<PtrAllocHeader>() == 4224); // static_assert in the C++
const _: () = assert!(ZONE_FREE_LIST_BYTES == 524_288); // sizeof(zone_free_list)
const _: () = assert!(offset_of!(PtrAllocHeader, allocated_zones) == 16);
const _: () = assert!(offset_of!(PtrAllocHeader, zone_alloc_count) == 128);

/// A read-only `sal::control_block_alloc`.
pub struct ControlBlockAlloc {
    zones: Mapping,
    free_list: Mapping,
    /// Control blocks that exist: zones the header says are allocated, no more than
    /// the files hold.
    capacity: u32,
    total_allocations: u64,
}

impl ControlBlockAlloc {
    pub fn open_read_only(dir: &Path) -> Result<Self> {
        let header = Mapping::open_read_only(&dir.join("header.bin"))?;
        if header.len() != size_of::<PtrAllocHeader>() {
            // C++: "control_block_alloc header file is wrong size"
            return Err(Error::corrupt(format!(
                "{} is {} bytes, not {}",
                header.path().display(),
                header.len(),
                size_of::<PtrAllocHeader>()
            )));
        }
        let allocated_zones =
            pod::u32_at(header.bytes(), offset_of!(PtrAllocHeader, allocated_zones)).unwrap_or(0);
        let total_allocations = pod::u64_at(
            header.bytes(),
            offset_of!(PtrAllocHeader, total_allocations),
        )
        .unwrap_or(0);
        let zones = Mapping::open_read_only(&dir.join("zone.bin"))?;
        let free_list = Mapping::open_read_only(&dir.join("free_list.bin"))?;
        let in_file = (zones.len() / ZONE_SIZE_BYTES as usize)
            .min(free_list.len() / ZONE_FREE_LIST_BYTES)
            .min(MAX_ALLOCATED_ZONES as usize) as u64;
        let zone_count = in_file.min(allocated_zones as u64);
        let capacity = (zone_count * PTRS_PER_ZONE as u64).min(u32::MAX as u64) as u32;
        Ok(ControlBlockAlloc {
            zones,
            free_list,
            capacity,
            total_allocations,
        })
    }

    /// `control_block_alloc::get`, bounds-checked: the control block word of
    /// `address`, or `None` if no such control block exists.
    #[inline(always)]
    pub fn get(&self, address: PtrAddress) -> Option<ControlBlockData> {
        if address.0 >= self.capacity {
            return None;
        }
        pod::u64_at(self.zones.bytes(), address.0 as usize * 8).map(ControlBlockData)
    }

    /// `control_block_alloc::is_free`: the free bit of `address` (true also for an
    /// address beyond the files).
    pub fn is_free(&self, address: PtrAddress) -> bool {
        if address.0 >= self.capacity {
            return true;
        }
        match pod::u64_at(self.free_list.bytes(), (address.0 / 64) as usize * 8) {
            Some(word) => word & (1u64 << (address.0 % 64)) != 0,
            None => true,
        }
    }

    /// Number of control blocks the files hold (allocated or free).
    pub fn capacity(&self) -> u32 {
        self.capacity
    }
    /// `ptr_alloc_header::total_allocations`: control blocks in use at close.
    pub fn total_allocations(&self) -> u64 {
        self.total_allocations
    }
}
