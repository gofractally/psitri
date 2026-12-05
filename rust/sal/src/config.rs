//! `sal/config.hpp`: the constants of the format and the runtime configuration that
//! is stored in the `header` file.

use crate::pod::Pod;
use core::mem::{offset_of, size_of};

/// `sal::cacheline_size`: the allocation grain and the unit of a `location`. A
/// constant of the persistent format (128 on every architecture).
pub const CACHELINE_SIZE: u32 = 128;
/// `sal::cacheline_shift`.
pub const CACHELINE_SHIFT: u32 = 7;
pub const MB: u64 = 1024 * 1024;
pub const GB: u64 = 1024 * MB;
pub const TB: u64 = 1024 * GB;
/// `sal::max_database_size`: 32 TiB.
pub const MAX_DATABASE_SIZE: u64 = 32 * TB;
/// `sal::segment_size`: 32 MiB.
pub const SEGMENT_SIZE: u64 = 32 * MB;
/// `sal::max_segment_count`.
pub const MAX_SEGMENT_COUNT: u64 = MAX_DATABASE_SIZE / SEGMENT_SIZE;
/// `sal::max_compact_threshold_mb`: the largest compaction threshold, a whole
/// segment in MiB (32). At it only a segment that is wholly freed qualifies
/// ([`crate::compactor::qualifies`]).
pub const MAX_COMPACT_THRESHOLD_MB: u32 = (SEGMENT_SIZE / MB) as u32;
/// `sal::max_threads`.
pub const MAX_THREADS: u32 = 64;
/// `sal::max_object_size`: the largest allocation, a segment less its 64-byte
/// footer and one grain.
pub const MAX_OBJECT_SIZE: u64 = SEGMENT_SIZE - 2 * CACHELINE_SIZE as u64;
/// `sal::max_cacheable_object_size`.
pub const MAX_CACHEABLE_OBJECT_SIZE: u32 = 4096;

const _: () = assert!(CACHELINE_SIZE == 1 << CACHELINE_SHIFT);
const _: () = assert!(MAX_OBJECT_SIZE < (1u64 << 25)); // alloc_header::_size

/// `sal::sync_type`, stored as a C `int` in [`RuntimeConfig`].
#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
#[repr(i32)]
pub enum SyncType {
    None = 0,
    Mprotect = 1,
    MsyncAsync = 2,
    MsyncSync = 3,
    Fsync = 4,
    Full = 5,
}
impl SyncType {
    /// C++ `sync_flushes_pages`: whether a sync of this level flushes what it
    /// commits. The level says only that (`None`: no flush); whether a sync
    /// write-protects what it commits is `RuntimeConfig::write_protect_on_commit`,
    /// for every level. `Mprotect` is kept as the name of "no flush, protected".
    ///
    /// Until gofractally/psitri#52 the levels were cumulative: every level
    /// above `None` also protected. What each did, and the pair that does the
    /// same now: `None` = (None, switch off); `Mprotect` = (Mprotect, either)
    /// or (None, switch on); `MsyncAsync`, `MsyncSync`, `Fsync`, `Full` = the
    /// same level with the switch on.
    pub const fn flushes_pages(self) -> bool {
        self as i32 >= SyncType::MsyncAsync as i32
    }
    /// C++ `sync_protects_pages`.
    pub const fn protects_pages(self, write_protect_on_commit: bool) -> bool {
        write_protect_on_commit || self as i32 == SyncType::Mprotect as i32
    }
    /// C++ `sync_pads_to_page`. THE rule for where a sync ends: it pads to the
    /// next OS page boundary if and only if it write-protects the pages it
    /// commits (only whole pages can be protected, and a protected page takes
    /// no further allocation). Flushing does not need it: the whole pages that
    /// cover the committed range are flushed, allocation goes on in the rest
    /// of the last one, and the next sync flushes that page again. (See the
    /// C++ `sync_pads_to_page` for what that means on storage that can leave
    /// a sector half written.)
    pub const fn pads_to_page(self, write_protect_on_commit: bool) -> bool {
        self.protects_pages(write_protect_on_commit)
    }
    pub fn from_raw(v: i32) -> Option<Self> {
        Some(match v {
            0 => SyncType::None,
            1 => SyncType::Mprotect,
            2 => SyncType::MsyncAsync,
            3 => SyncType::MsyncSync,
            4 => SyncType::Fsync,
            5 => SyncType::Full,
            _ => return None,
        })
    }
}

/// `sal::runtime_config` as it lies in the `header` file (`allocator_state::_config`).
/// `bool` fields are `u8` here and the `sync_type` an `i32`: read as integers, to
/// be validated by whoever interprets them.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct RuntimeConfig {
    pub read_only: u8,
    pub max_pinned_cache_size_mb: u64,
    pub read_cache_window_sec: u64,
    pub enable_read_cache: u8,
    pub sync_mode: i32,
    pub write_protect_on_commit: u8,
    pub checksum_on_commit: u8,
    pub checksum_on_compact: u8,
    pub update_checksum_on_upsert: u8,
    pub validate_checksum_on_compact: u8,
    pub update_checksum_on_compact: u8,
    pub update_checksum_on_modify: u8,
    pub compact_pinned_unused_threshold_mb: u8,
    pub compact_unpinned_unused_threshold_mb: u8,
    pub max_database_size: i64,
    pub min_free_disk_space: i64,
}
impl Default for RuntimeConfig {
    /// `sal::runtime_config()`.
    fn default() -> Self {
        RuntimeConfig {
            read_only: 0,
            max_pinned_cache_size_mb: 1024 * 8,
            read_cache_window_sec: 60 * 60 * 5,
            enable_read_cache: 1,
            sync_mode: SyncType::None as i32,
            write_protect_on_commit: 0,
            checksum_on_commit: 0,
            checksum_on_compact: 1,
            update_checksum_on_upsert: 0,
            validate_checksum_on_compact: 1,
            update_checksum_on_compact: 1,
            update_checksum_on_modify: 0,
            compact_pinned_unused_threshold_mb: 4,
            compact_unpinned_unused_threshold_mb: 16,
            max_database_size: MAX_DATABASE_SIZE as i64,
            min_free_disk_space: GB as i64,
        }
    }
}
// Read only field by field (see mapped_memory::allocator_state), never as a whole:
// the struct has padding.
const _: () = assert!(size_of::<RuntimeConfig>() == 64); // SAL_PIN_LAYOUT(sizeof(runtime_config), 64)
const _: () = assert!(offset_of!(RuntimeConfig, max_pinned_cache_size_mb) == 8);
const _: () = assert!(offset_of!(RuntimeConfig, read_cache_window_sec) == 16);
const _: () = assert!(offset_of!(RuntimeConfig, enable_read_cache) == 24);
const _: () = assert!(offset_of!(RuntimeConfig, sync_mode) == 28);
const _: () = assert!(offset_of!(RuntimeConfig, write_protect_on_commit) == 32);
const _: () = assert!(offset_of!(RuntimeConfig, compact_unpinned_unused_threshold_mb) == 40);
const _: () = assert!(offset_of!(RuntimeConfig, max_database_size) == 48);
const _: () = assert!(offset_of!(RuntimeConfig, min_free_disk_space) == 56);

/// `sal::config_state`: hashed into `sal::file_magic` (xxh32). Not stored in any
/// file the reader opens; kept for the layout record.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct ConfigState {
    pub max_database_size: i64,
    pub max_threads: u32,
    pub cacheline_size: u32,
    pub segment_size: u32,
}
const _: () = assert!(size_of::<ConfigState>() == 24);

#[allow(dead_code)]
fn _assert_pod<T: Pod>() {}
