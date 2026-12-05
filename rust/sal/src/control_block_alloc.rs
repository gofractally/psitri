//! `sal/control_block_alloc.hpp`: the directory `ptrs/` with the control blocks.
//!
//! Three files: `header.bin` ([`PtrAllocHeader`]), `zone.bin` (the control blocks,
//! 2^22 per zone, indexed by `ptr_address`) and `free_list.bin` (one bit per control
//! block, set while it is free).

use crate::block_allocator::BlockAllocator;
use crate::control_block::{ControlBlock, ControlBlockData};
use crate::error::{Error, Result};
use crate::mapping::{Mapping, MappingRw, MemRegion};
use crate::numbers::PtrAddress;
use crate::pod;
use core::mem::{offset_of, size_of};
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicUsize};
use std::path::Path;
use std::sync::Mutex;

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

const H_MIN_ALLOC_ZONE: usize = offset_of!(PtrAllocHeader, min_alloc_zone);
const H_ALLOC_SEQ: usize = offset_of!(PtrAllocHeader, alloc_seq);
const H_TOTAL_ALLOCATIONS: usize = offset_of!(PtrAllocHeader, total_allocations);
const H_ALLOCATED_ZONES: usize = offset_of!(PtrAllocHeader, allocated_zones);
const H_ZONE_ALLOC_COUNT: usize = offset_of!(PtrAllocHeader, zone_alloc_count);
const _: () = assert!(H_MIN_ALLOC_ZONE == 0 && H_ALLOC_SEQ == 4 && H_TOTAL_ALLOCATIONS == 8);

/// The three files of a pool of slots addressed by `ptr_address`, read-write: the
/// storage of `sal::control_block_alloc` (8-byte slots, `ptrs/`) and of
/// `sal::colo_alloc<std::atomic<uint8_t>>` (1-byte slots, `iref/`). The header and
/// the free map are the same for both.
pub(crate) struct ZoneFiles {
    header: MappingRw,
    zones: BlockAllocator,
    free: BlockAllocator,
    slot_bytes: usize,
    /// What a new zone's slots are filled with (0xFF for control blocks, 0 for counters).
    zone_fill: u8,
    /// Where the next search for a free slot starts (a word of the free map). A
    /// hint shared by the allocating threads; any value is correct.
    cursor: AtomicUsize,
    /// The filesystem refused the last attempt to add a zone.
    growth_refused: AtomicBool,
    /// Serializes `ensure_capacity` (growing the two files and publishing the zone).
    growth: Mutex<()>,
    /// The header's mapping, and the reservations of the other two files (their
    /// starts never move; what is mapped of them is published by `allocated_zones`).
    h: MemRegion,
    zone_r: MemRegion,
    free_r: MemRegion,
}
const WORDS_PER_ZONE: usize = (PTRS_PER_ZONE / 64) as usize;

impl ZoneFiles {
    pub(crate) fn open(dir: &Path, slot_bytes: usize, zone_fill: u8) -> Result<ZoneFiles> {
        std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        let header_path = dir.join("header.bin");
        if let Ok(md) = std::fs::metadata(&header_path) {
            if md.len() != 0 && md.len() != size_of::<PtrAllocHeader>() as u64 {
                // C++: "control_block_alloc header file is wrong size"
                return Err(Error::corrupt(format!(
                    "{} is {} bytes, not {}",
                    header_path.display(),
                    md.len(),
                    size_of::<PtrAllocHeader>()
                )));
            }
        }
        // a new header is all zero, which is `ptr_alloc_header()`
        let header = MappingRw::open(&header_path, size_of::<PtrAllocHeader>())?;
        let zones = BlockAllocator::open(
            &dir.join("zone.bin"),
            PTRS_PER_ZONE as usize * slot_bytes,
            MAX_ALLOCATED_ZONES,
        )?;
        let free = BlockAllocator::open(
            &dir.join("free_list.bin"),
            ZONE_FREE_LIST_BYTES,
            MAX_ALLOCATED_ZONES,
        )?;
        let this = ZoneFiles {
            header,
            zones,
            free,
            slot_bytes,
            zone_fill,
            cursor: AtomicUsize::new(0),
            growth_refused: AtomicBool::new(false),
            growth: Mutex::new(()),
            h: MemRegion::EMPTY,
            zone_r: MemRegion::EMPTY,
            free_r: MemRegion::EMPTY,
        };
        let mut this = this;
        this.h = this.header.region();
        this.zone_r = this.zones.region();
        this.free_r = this.free.region();
        // The mlock diagnostics a C++ opener publishes are per process: this one
        // locks nothing.
        this.h
            .fill(offset_of!(PtrAllocHeader, mlock_stats), 13 * 8, 0);
        // Zones the header counts but the files do not hold (an owner that died
        // while growing): the files are the truth, as in C++ (`reserve` returns
        // what the file holds).
        let in_files = this.zones.num_blocks().min(this.free.num_blocks());
        if this.allocated_zones() > in_files {
            this.h32(H_ALLOCATED_ZONES).store(in_files, Relaxed);
        }
        if !this.ensure_capacity(this.allocated_zones().max(1))? && this.allocated_zones() == 0 {
            return Err(Error::full(format!(
                "no room for the first zone of {}",
                dir.display()
            )));
        }
        Ok(this)
    }

    fn h32(&self, offset: usize) -> &AtomicU32 {
        self.h.atomic_u32(offset)
    }
    fn total(&self) -> &AtomicU64 {
        self.h.atomic_u64(H_TOTAL_ALLOCATIONS)
    }
    fn min_alloc_zone(&self) -> &AtomicU16 {
        self.h.atomic_u16(H_MIN_ALLOC_ZONE)
    }
    fn zone_count(&self, zone: u32) -> &AtomicU32 {
        self.h32(H_ZONE_ALLOC_COUNT + 4 * zone as usize)
    }
    fn free_word(&self, word: usize) -> &AtomicU64 {
        self.free_r.atomic_u64(word * 8)
    }
    /// The header file's region and where `allocated_zones` lies in it: for the
    /// health figures, which load it without this value.
    pub(crate) fn health_source(&self) -> (MemRegion, usize) {
        (self.h, H_ALLOCATED_ZONES)
    }
    /// `num_allocated_zones()`.
    pub(crate) fn allocated_zones(&self) -> u32 {
        // Acquire: pairs with the Release store in `ensure_capacity`, which is made
        // after the zone's pages are mapped and filled.
        self.h32(H_ALLOCATED_ZONES).load(Acquire)
    }
    /// Slots the files hold, allocated or free (`current_max_address_count`).
    pub(crate) fn capacity(&self) -> u32 {
        (self.allocated_zones() as u64 * PTRS_PER_ZONE as u64).min(u32::MAX as u64) as u32
    }
    /// `used()`.
    pub(crate) fn used(&self) -> u64 {
        self.total().load(Relaxed)
    }
    /// `free_slots()`.
    pub(crate) fn free_slots(&self) -> u64 {
        (self.allocated_zones() as u64 * PTRS_PER_ZONE as u64).saturating_sub(self.used())
    }
    pub(crate) fn zone_region(&self) -> MemRegion {
        self.zone_r
    }
    pub(crate) fn free_region(&self) -> MemRegion {
        self.free_r
    }
    /// The one-byte slot of `address` (for the pool of share counters).
    pub(crate) fn slot_u8(&self, address: PtrAddress) -> &core::sync::atomic::AtomicU8 {
        self.zone_r.atomic_u8(address.0 as usize)
    }
    /// `is_free`.
    pub(crate) fn is_free(&self, address: PtrAddress) -> bool {
        address.0 >= self.capacity()
            || self.free_word((address.0 / 64) as usize).load(Relaxed) & (1u64 << (address.0 % 64))
                != 0
    }

    /// `ensure_capacity`: at least `zones` zones. False when the filesystem has no
    /// room for another (the zones there are stay usable).
    pub(crate) fn ensure_capacity(&self, zones: u32) -> Result<bool> {
        let _growing = self.growth.lock().unwrap_or_else(|e| e.into_inner());
        let have = self.allocated_zones();
        if zones <= have && self.zones.num_blocks() >= have && self.free.num_blocks() >= have {
            return Ok(true);
        }
        if zones > MAX_ALLOCATED_ZONES {
            return Ok(false);
        }
        let zones = zones.max(have);
        if !self.zones.grow(zones)? || !self.free.grow(zones)? {
            self.growth_refused.store(true, Relaxed);
            return Ok(false);
        }
        self.growth_refused.store(false, Relaxed);
        for z in have..zones {
            let zb = PTRS_PER_ZONE as usize * self.slot_bytes;
            self.zone_r.fill(z as usize * zb, zb, self.zone_fill);
            self.free_r.fill(
                z as usize * ZONE_FREE_LIST_BYTES,
                ZONE_FREE_LIST_BYTES,
                0xFF,
            );
        }
        if zones > have {
            self.h32(H_ALLOCATED_ZONES).store(zones, Release);
            self.min_alloc_zone().store((zones - 1) as u16, Relaxed);
            self.cursor
                .store((zones - 1) as usize * WORDS_PER_ZONE, Relaxed);
        }
        Ok(true)
    }
    /// `try_add_zone`.
    pub(crate) fn try_add_zone(&self) -> Result<bool> {
        let before = self.allocated_zones();
        Ok(before < MAX_ALLOCATED_ZONES && self.ensure_capacity(before + 1)?)
    }

    /// `ptr_alloc_header::update_min_zone`.
    fn update_min_zone(&self) {
        let zones = self.allocated_zones();
        let mut best = (0u32, self.zone_count(0).load(Relaxed));
        for z in 1..zones {
            let c = self.zone_count(z).load(Relaxed);
            if c < best.1 {
                best = (z, c);
            }
        }
        self.min_alloc_zone().store(best.0 as u16, Release);
    }
    /// `ptr_alloc_header::inc_alloc_count`: returns the allocation's sequence number.
    fn inc_alloc_count(&self, address: u32) -> u32 {
        let total = self.total().fetch_add(1, Relaxed);
        let zone = address / PTRS_PER_ZONE;
        let prior = self.zone_count(zone).fetch_add(1, Relaxed);
        let average = (total / self.allocated_zones().max(1) as u64) as u32;
        if self.min_alloc_zone().load(Relaxed) as u32 == zone && prior >= average {
            self.update_min_zone();
        }
        self.h32(H_ALLOC_SEQ).fetch_add(1, Relaxed)
    }

    /// Claims a free bit of `word` among `mask`; the address claimed.
    fn claim_in_word(&self, word: usize, mask: u64) -> Option<u32> {
        let w = self.free_word(word);
        let mut cur = w.load(Relaxed);
        loop {
            let avail = cur & mask;
            if avail == 0 {
                return None;
            }
            let bit = avail & avail.wrapping_neg();
            match w.compare_exchange_weak(cur, cur ^ bit, Acquire, Relaxed) {
                Ok(_) => return Some(word as u32 * 64 + bit.trailing_zeros()),
                Err(now) => cur = now,
            }
        }
    }

    /// `try_alloc(ptr_address)`: a free slot on the cacheline of `near` (16 control
    /// blocks, or 128 counters).
    fn try_alloc_near(&self, near: PtrAddress) -> Option<u32> {
        if near.is_reserved() || near.0 >= self.capacity() {
            return None;
        }
        let per_line = (crate::CACHELINE_SIZE as usize / self.slot_bytes) as u32;
        let first = near.0 & !(per_line - 1);
        let mut b = first;
        while b < first + per_line {
            let off = b % 64;
            let span = (64 - off).min(first + per_line - b);
            let mask = if span == 64 {
                !0u64
            } else {
                ((1u64 << span) - 1) << off
            };
            if let Some(a) = self.claim_in_word((b / 64) as usize, mask) {
                return Some(a);
            }
            b += span;
        }
        None
    }

    /// `alloc(hint)`: a slot near one of `hint`'s addresses if one is free there,
    /// else any. Returns the address and the allocation's sequence number.
    ///
    /// Where "any" is differs from the C++ (which picks a random cacheline of the
    /// emptiest zone, so that threads do not collide): this takes the next free
    /// slot after the last one it gave, in the emptiest zone.
    pub(crate) fn alloc(&self, hint: &[PtrAddress]) -> Result<(PtrAddress, u32)> {
        for &h in hint.iter().take(32) {
            if let Some(a) = self.try_alloc_near(h) {
                return Ok((PtrAddress(a), self.inc_alloc_count(a)));
            }
        }
        // "if average allocations is > 50% then we need to add a new zone"
        let zones = self.allocated_zones().max(1);
        if self.used() / zones as u64 > PTRS_PER_ZONE as u64 / 2
            && !self.growth_refused.load(Relaxed)
        {
            self.try_add_zone()?;
        }
        for _attempt in 0..2 {
            let zones = self.allocated_zones() as usize;
            // the cursor's zone first, then the emptiest, then every zone
            let cursor = self.cursor.load(Relaxed);
            let first = [
                cursor / WORDS_PER_ZONE,
                self.min_alloc_zone().load(Relaxed) as usize,
            ];
            for zone in first.into_iter().chain(0..zones) {
                if zone >= zones {
                    continue;
                }
                if self.zone_count(zone as u32).load(Relaxed) >= PTRS_PER_ZONE {
                    continue;
                }
                let base = zone * WORDS_PER_ZONE;
                let start = if cursor / WORDS_PER_ZONE == zone {
                    cursor - base
                } else {
                    0
                };
                for i in 0..WORDS_PER_ZONE {
                    let word = base + (start + i) % WORDS_PER_ZONE;
                    if let Some(a) = self.claim_in_word(word, !0) {
                        self.cursor.store(word, Relaxed);
                        return Ok((PtrAddress(a), self.inc_alloc_count(a)));
                    }
                }
            }
            if !self.try_add_zone()? {
                break;
            }
        }
        Err(Error::full(
            "every control block is in use and their files cannot grow",
        ))
    }

    /// `free`: gives `address` back. An address that is already free is a damaged
    /// store (the C++ aborts: "freed twice").
    pub(crate) fn free(&self, address: PtrAddress) -> Result<()> {
        if address.0 >= self.capacity() {
            return Err(Error::corrupt(format!(
                "address {} freed beyond the zones",
                address.0
            )));
        }
        let bit = 1u64 << (address.0 % 64);
        let prior = self
            .free_word((address.0 / 64) as usize)
            .fetch_or(bit, Release);
        if prior & bit != 0 {
            return Err(Error::corrupt(format!(
                "address {} was freed twice",
                address.0
            )));
        }
        // dec_alloc_count
        let zone = address.0 / PTRS_PER_ZONE;
        let prior = self.zone_count(zone).fetch_sub(1, Relaxed);
        let maz = self.min_alloc_zone().load(Acquire) as u32;
        if prior.wrapping_sub(1) < self.zone_count(maz).load(Relaxed) {
            self.min_alloc_zone().store(zone as u16, Release);
        }
        self.total().fetch_sub(1, Relaxed);
        Ok(())
    }

    // ── recovery (`@group recovery_api`): no session is alive ──────────────────

    /// `clear_all()`: every slot zero and free, every count zero.
    pub(crate) fn clear_all(&self) {
        let zones = self.allocated_zones() as usize;
        let zb = PTRS_PER_ZONE as usize * self.slot_bytes;
        self.zone_r.fill(0, zones * zb, 0);
        self.free_r.fill(0, zones * ZONE_FREE_LIST_BYTES, 0xFF);
        for z in 0..zones {
            self.zone_count(z as u32).store(0, Relaxed);
        }
        self.total().store(0, Relaxed);
        self.min_alloc_zone().store(0, Relaxed);
        self.h32(H_ALLOC_SEQ).store(0, Relaxed);
    }
    /// `claim_address`: takes the free bit of `address`. False when it is taken.
    fn claim_address(&self, address: PtrAddress) -> bool {
        self.claim_in_word((address.0 / 64) as usize, 1u64 << (address.0 % 64))
            .is_some()
    }
    /// `get_or_alloc` (control blocks: the counts are made afresh by
    /// `release_unreachable`): makes `address` an allocated slot, adding zones
    /// as needed. False when the files cannot hold it.
    pub(crate) fn get_or_alloc(&self, address: PtrAddress) -> Result<bool> {
        if address.is_reserved() {
            return Ok(false);
        }
        if address.0 >= self.capacity() && !self.ensure_capacity(address.0 / PTRS_PER_ZONE + 1)? {
            return Ok(false);
        }
        self.claim_address(address);
        Ok(true)
    }
    /// `get_or_claim` and `retally` of the share counters: one more owner of
    /// `address` reached by the recovery walk. True for the first.
    pub(crate) fn recovery_retain(&self, address: PtrAddress) -> Result<bool> {
        if address.is_reserved()
            || (address.0 >= self.capacity()
                && !self.ensure_capacity(address.0 / PTRS_PER_ZONE + 1)?)
        {
            return Err(Error::corrupt(format!(
                "share counter {} lies beyond what the files can hold",
                address.0
            )));
        }
        if self.claim_address(address) {
            self.inc_alloc_count(address.0);
        }
        let slot = self.slot_u8(address);
        let previous = slot.fetch_add(1, Relaxed);
        if previous == u8::MAX {
            slot.fetch_sub(1, Relaxed);
            return Err(Error::corrupt(
                "implicit_ref_pool: share count overflow during recovery",
            ));
        }
        Ok(previous == 0)
    }
    /// `set_next_alloc_sequence`.
    pub(crate) fn set_next_alloc_sequence(&self, next: u32) {
        self.h32(H_ALLOC_SEQ).store(next, Relaxed);
    }
    /// The free map's word `word` (64 slots), for the recovery passes over every
    /// allocated control block.
    pub(crate) fn free_word_at(&self, word: usize) -> &AtomicU64 {
        self.free_word(word)
    }
    /// Makes the counts of the header what `per_zone` says (`release_unreachable`).
    pub(crate) fn set_counts(&self, per_zone: &[u32]) {
        let mut total = 0u64;
        for (z, &n) in per_zone.iter().enumerate() {
            self.zone_count(z as u32).store(n, Relaxed);
            total += n as u64;
        }
        self.total().store(total, Relaxed);
        self.update_min_zone();
    }

    /// `sync`: zones, free map and header.
    pub(crate) fn sync(&self, full: bool) -> Result<()> {
        self.zones.sync(full)?;
        self.free.sync(full)?;
        self.header.sync(full)
    }
}

enum Backing {
    ReadOnly {
        _zones: Mapping,
        _free_list: Mapping,
        total_allocations: u64,
    },
    ReadWrite(ZoneFiles),
}

/// `sal::control_block_alloc`: the control blocks, read-only or read-write.
pub struct ControlBlockAlloc {
    zones: MemRegion,
    free_list: MemRegion,
    /// Control blocks that exist: zones the header says are allocated, no more than
    /// the files hold. Grows while other threads resolve addresses: it is stored
    /// (Release) after a new zone is mapped and filled, and loaded (Acquire) to
    /// bound every access to `zones` and `free_list`, whose regions are the files'
    /// whole reservations when the store is open for writing.
    capacity: AtomicU32,
    backing: Backing,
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
            zones: zones.region(),
            free_list: free_list.region(),
            capacity: AtomicU32::new(capacity),
            backing: Backing::ReadOnly {
                _zones: zones,
                _free_list: free_list,
                total_allocations,
            },
        })
    }

    /// Opens (creating them if absent) the control-block files for writing.
    pub(crate) fn open_read_write(dir: &Path) -> Result<Self> {
        let files = ZoneFiles::open(dir, 8, 0xFF)?;
        let this = ControlBlockAlloc {
            zones: files.zone_region(),
            free_list: files.free_region(),
            capacity: AtomicU32::new(files.capacity()),
            backing: Backing::ReadWrite(files),
        };
        Ok(this)
    }
    /// For the health figures: the header file's region and where
    /// `allocated_zones` lies in it (they load it without this value), or, for a
    /// store opened read-only (which keeps no header mapped), an empty region
    /// and the zones there are.
    pub(crate) fn health_source(&self) -> (MemRegion, usize, u32) {
        match &self.backing {
            Backing::ReadWrite(f) => {
                let (region, at) = f.health_source();
                (region, at, 0)
            }
            Backing::ReadOnly { .. } => (
                MemRegion::EMPTY,
                0,
                self.capacity.load(Acquire) / PTRS_PER_ZONE,
            ),
        }
    }
    /// Publishes the capacity again after the files grew (it only grows).
    fn refresh(&self) {
        if let Backing::ReadWrite(f) = &self.backing {
            self.capacity.fetch_max(f.capacity(), Release);
        }
    }
    fn files(&self) -> &ZoneFiles {
        match &self.backing {
            Backing::ReadWrite(f) => f,
            Backing::ReadOnly { .. } => {
                panic!("a read-only store has no allocator of control blocks")
            }
        }
    }

    /// `control_block_alloc::get`, bounds-checked: the control block word of
    /// `address`, or `None` if no such control block exists.
    #[inline(always)]
    pub fn get(&self, address: PtrAddress) -> Option<ControlBlockData> {
        self.control_block(address).map(|cb| cb.load())
    }
    /// The control block of `address` (an atomic word shared with every thread and
    /// process that maps the store), or `None` if the files hold none.
    #[inline(always)]
    pub fn control_block(&self, address: PtrAddress) -> Option<&ControlBlock> {
        if address.0 >= self.capacity.load(Acquire) {
            return None;
        }
        let word = self.zones.atomic_u64(address.0 as usize * 8);
        // SAFETY: ControlBlock is repr(transparent) over AtomicU64.
        Some(unsafe { &*(word as *const AtomicU64 as *const ControlBlock) })
    }

    /// `control_block_alloc::is_free`: the free bit of `address` (true also for an
    /// address beyond the files).
    pub fn is_free(&self, address: PtrAddress) -> bool {
        if address.0 >= self.capacity.load(Acquire) {
            return true;
        }
        self.free_list
            .atomic_u64((address.0 / 64) as usize * 8)
            .load(Relaxed)
            & (1u64 << (address.0 % 64))
            != 0
    }

    /// Number of control blocks the files hold (allocated or free).
    pub fn capacity(&self) -> u32 {
        self.capacity.load(Acquire)
    }
    /// `current_max_address_count()`: addresses of the zones there are.
    pub fn allocated_address_count(&self) -> u64 {
        self.capacity() as u64
    }
    /// `ptr_alloc_header::total_allocations`: control blocks in use.
    pub fn total_allocations(&self) -> u64 {
        match &self.backing {
            Backing::ReadOnly {
                total_allocations, ..
            } => *total_allocations,
            Backing::ReadWrite(f) => f.used(),
        }
    }

    /// `alloc(hint)`: a control block, its word still as the free slot left it; the
    /// caller stores the location and the first reference. Returns its address and
    /// the sequence number of the allocation.
    pub(crate) fn alloc(&self, hint: &[PtrAddress]) -> Result<(PtrAddress, u32)> {
        let r = self.files().alloc(hint);
        if let Ok((a, _)) = &r {
            if a.0 >= self.capacity.load(Acquire) {
                self.refresh();
            }
        }
        r
    }
    /// `free`: the control block's reference count must be zero.
    pub(crate) fn free(&self, address: PtrAddress) -> Result<()> {
        self.files().free(address)
    }
    /// `free_slots()`.
    pub(crate) fn free_slots(&self) -> u64 {
        self.files().free_slots()
    }
    /// `try_add_zone`.
    pub(crate) fn try_add_zone(&self) -> Result<bool> {
        let r = self.files().try_add_zone();
        self.refresh();
        r
    }
    pub(crate) fn sync(&self, full: bool) -> Result<()> {
        self.files().sync(full)
    }
    // ── recovery: no session is alive (the caller holds the allocator mutably) ──

    /// `clear_all()`.
    pub(crate) fn recovery_clear_all(&self) {
        self.files().clear_all();
    }
    /// `get_or_alloc(address)`: `address` is an allocated control block from here
    /// on. False for an address the files cannot hold (a reserved one).
    pub(crate) fn recovery_get_or_alloc(&self, address: PtrAddress) -> Result<bool> {
        let ok = self.files().get_or_alloc(address)?;
        self.refresh();
        Ok(ok)
    }
    /// `set_next_alloc_sequence`.
    pub(crate) fn recovery_set_next_alloc_sequence(&self, next: u32) {
        self.files().set_next_alloc_sequence(next);
    }
    /// `reset_all_refs()`: every allocated control block with more than one
    /// reference gets one; zero stays zero.
    pub(crate) fn recovery_reset_all_refs(&self) {
        self.for_each_allocated_block(|_, cb| {
            let word = cb.load();
            if word.ref_count() > 1 {
                cb.store(ControlBlockData(
                    (word.0 & !((1u64 << ControlBlockData::REF_BITS) - 1)) | 1,
                ));
            }
        });
    }
    /// `release_unreachable()`: after the walk every allocated control block
    /// holds one reference more than the walk counted. One with no more than
    /// that one is unreachable: it is reset and freed. The others give the one
    /// back. The counts of the header are made afresh. Returns how many were
    /// freed.
    pub(crate) fn recovery_release_unreachable(&self) -> u64 {
        let files = self.files();
        let zones = files.allocated_zones() as usize;
        let mut per_zone = vec![0u32; zones];
        let mut freed = 0u64;
        for word in 0..zones * WORDS_PER_ZONE {
            let flb = files.free_word_at(word);
            let free_bits = flb.load(Relaxed);
            if free_bits == !0 {
                continue;
            }
            let mut new_free = free_bits;
            let mut used = !free_bits;
            while used != 0 {
                let bit = used.trailing_zeros();
                used &= used - 1;
                let address = PtrAddress(word as u32 * 64 + bit);
                let Some(cb) = self.control_block(address) else {
                    continue;
                };
                if cb.load().ref_count() <= 1 {
                    cb.store(ControlBlockData(0)); // reset()
                    new_free |= 1u64 << bit;
                    freed += 1;
                } else {
                    let _ = cb.release();
                    per_zone[word / WORDS_PER_ZONE] += 1;
                }
            }
            if new_free != free_bits {
                flb.store(new_free, Relaxed);
            }
        }
        files.set_counts(&per_zone);
        freed
    }
    fn for_each_allocated_block(&self, mut f: impl FnMut(PtrAddress, &ControlBlock)) {
        for word in 0..(self.capacity() / 64) as usize {
            let mut used = !self.free_list.atomic_u64(word * 8).load(Relaxed);
            while used != 0 {
                let bit = used.trailing_zeros();
                used &= used - 1;
                let a = PtrAddress(word as u32 * 64 + bit);
                if let Some(cb) = self.control_block(a) {
                    f(a, cb);
                }
            }
        }
    }

    /// Every allocated control block: its address and word.
    pub fn for_each_allocated(&self, mut f: impl FnMut(PtrAddress, ControlBlockData)) {
        for word in 0..(self.capacity() / 64) as usize {
            let free = self.free_list.atomic_u64(word * 8).load(Relaxed);
            let mut used = !free;
            while used != 0 {
                let bit = used.trailing_zeros();
                used &= used - 1;
                let a = PtrAddress(word as u32 * 64 + bit);
                if let Some(cb) = self.get(a) {
                    f(a, cb);
                }
            }
        }
    }
}
