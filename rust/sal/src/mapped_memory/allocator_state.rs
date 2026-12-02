//! `sal/mapped_memory/allocator_state.hpp`: the `header` file.
//!
//! The file has two layouts: what is padded to the machine's cache line is laid out
//! for lines of 64 bytes (x86-64) or of 128 (arm64). The C++ refuses a store of the
//! other line size because the sizes, and so the stamps, differ. Both layouts are
//! mirrored here ([`AllocatorState64`], [`AllocatorState128`]) and each pinned
//! number is asserted for both, on every target; the reader accepts the stamp of
//! the target it is compiled for ([`NATIVE_LAYOUT_STAMP`]), as the C++ does.

use crate::config::RuntimeConfig;
use core::mem::{align_of, offset_of, size_of};

/// `allocator_state::header_magic`: "sal-rdh1".
pub const HEADER_MAGIC: u64 = 0x3168_6472_2d6c_6173;
/// `allocator_state::layout_version`.
pub const LAYOUT_VERSION: u64 = 1;
/// `allocator_state::layout_stamp`.
pub const fn layout_stamp(struct_size: u64) -> u64 {
    (LAYOUT_VERSION << 48) | struct_size
}
const _: () = assert!(LAYOUT_VERSION == 1); // SAL_PIN_LAYOUT(allocator_state::layout_version, 1)
const _: () =
    assert!(HEADER_MAGIC.to_le_bytes()[0] == b's' && HEADER_MAGIC.to_le_bytes()[7] == b'1');

/// `mapped_memory::segment_thread_state`.
#[repr(C)]
pub struct SegmentThreadState {
    pub running: u8, // std::atomic<bool>
    pub pid: i32,
    pub start_time_ms: i64,
    pub last_alive_time_ms: i64,
}
const _: () = assert!(size_of::<SegmentThreadState>() == 24);

/// `mapped_memory::segment_provider`: the free-segment maps and queues. Opaque.
#[repr(C, align(64))]
pub struct SegmentProvider(pub [u8; 267_136]);
const _: () = assert!(size_of::<SegmentProvider>() == 267_136);

/// `mapped_memory::cache_difficulty_state`. Opaque.
#[repr(C, align(8))]
pub struct CacheDifficultyState(pub [u8; 160]);
const _: () = assert!(size_of::<CacheDifficultyState>() == 160);

/// `mapped_memory::segment_data`: per-segment metadata. Opaque.
#[repr(C, align(8))]
pub struct SegmentData(pub [u8; 16_777_216]);
const _: () = assert!(size_of::<SegmentData>() == 16_777_216);

macro_rules! allocator_state {
    ($state:ident, $rlq:ident, $sd:ident, line = $line:literal,
     read_lock_queue = $rlq_size:literal, session_data = $sd_size:literal,
     size = $size:literal, off_read_lock_queue = $off_rlq:literal,
     off_session_data = $off_sd:literal, off_segment_data = $off_seg:literal) => {
        /// `mapped_memory::read_lock_queue` for this line size. Opaque.
        #[repr(C, align($line))]
        pub struct $rlq(pub [u8; $rlq_size]);
        /// `mapped_memory::session_data` for this line size. Opaque.
        #[repr(C, align($line))]
        pub struct $sd(pub [u8; $sd_size]);

        /// `mapped_memory::allocator_state` for this line size.
        #[repr(C)]
        pub struct $state {
            pub magic: u64,
            pub layout: u64,
            /// `std::atomic<bool>`: "set to 0 just before exit, set to 1 when opening".
            pub clean_exit_flag: u8,
            pub config: RuntimeConfig,
            pub read_bit_decay_thread_state: SegmentThreadState,
            pub next_clear_read_bit_position: u32,
            pub segment_provider_thread_state: SegmentThreadState,
            pub segment_provider: SegmentProvider,
            pub release_thread_state: SegmentThreadState,
            pub compact_thread_state: SegmentThreadState,
            pub cache_difficulty_state: CacheDifficultyState,
            pub pinned_compact_thread_state: SegmentThreadState,
            pub read_lock_queue: $rlq,
            pub session_data: $sd,
            pub segment_data: SegmentData,
        }
        impl $state {
            /// The stamp a `header` file of this layout carries.
            pub const LAYOUT_STAMP: u64 = layout_stamp(size_of::<$state>() as u64);
        }
        const _: () = assert!(size_of::<$state>() == $size);
        const _: () = assert!(offset_of!($state, magic) == 0);
        const _: () = assert!(offset_of!($state, layout) == 8);
        const _: () = assert!(offset_of!($state, clean_exit_flag) == 16);
        const _: () = assert!(offset_of!($state, config) == 24);
        const _: () = assert!(offset_of!($state, read_bit_decay_thread_state) == 88);
        const _: () = assert!(offset_of!($state, segment_provider) == 192);
        const _: () = assert!(offset_of!($state, cache_difficulty_state) == 267_376);
        const _: () = assert!(offset_of!($state, read_lock_queue) == $off_rlq);
        const _: () = assert!(offset_of!($state, session_data) == $off_sd);
        const _: () = assert!(offset_of!($state, segment_data) == $off_seg);
        const _: () = assert!(size_of::<$rlq>() == $rlq_size);
        const _: () = assert!(size_of::<$sd>() == $sd_size);
        const _: () = assert!(align_of::<$state>() == $line);
    };
}

// SAL_PIN_LAYOUT_BY_LINE(what, with_64, with_128)
allocator_state!(
    AllocatorState64,
    ReadLockQueue64,
    SessionData64,
    line = 64,
    read_lock_queue = 8320,
    session_data = 76_563_520,
    size = 93_616_640,
    off_read_lock_queue = 267_584,
    off_session_data = 275_904,
    off_segment_data = 76_839_424
);
allocator_state!(
    AllocatorState128,
    ReadLockQueue128,
    SessionData128,
    line = 128,
    read_lock_queue = 12_544,
    session_data = 76_579_968,
    size = 93_637_376,
    off_read_lock_queue = 267_648,
    off_session_data = 280_192,
    off_segment_data = 76_860_160
);

/// `ucc::hardware_cacheline_size` of the target this crate is compiled for: the
/// line size whose layout the C++ built for the same target uses.
pub const HARDWARE_CACHELINE_SIZE: usize =
    if cfg!(any(target_arch = "aarch64", target_arch = "arm")) {
        128
    } else {
        64
    };

/// The stamp the C++ built for this target writes and accepts.
pub const NATIVE_LAYOUT_STAMP: u64 = if HARDWARE_CACHELINE_SIZE == 128 {
    AllocatorState128::LAYOUT_STAMP
} else {
    AllocatorState64::LAYOUT_STAMP
};

/// Offsets of the fields the read-only view reads, the same in both layouts.
pub const OFFSET_MAGIC: usize = offset_of!(AllocatorState64, magic);
pub const OFFSET_LAYOUT: usize = offset_of!(AllocatorState64, layout);
pub const OFFSET_CLEAN_EXIT_FLAG: usize = offset_of!(AllocatorState64, clean_exit_flag);
pub const OFFSET_CONFIG: usize = offset_of!(AllocatorState64, config);
const _: () = assert!(offset_of!(AllocatorState128, config) == OFFSET_CONFIG);

/// Which of the two layouts a stamp names, as the size of the struct; `None` for a
/// stamp of another layout or version.
pub const fn layout_of_stamp(stamp: u64) -> Option<usize> {
    if stamp == AllocatorState64::LAYOUT_STAMP {
        Some(size_of::<AllocatorState64>())
    } else if stamp == AllocatorState128::LAYOUT_STAMP {
        Some(size_of::<AllocatorState128>())
    } else {
        None
    }
}
