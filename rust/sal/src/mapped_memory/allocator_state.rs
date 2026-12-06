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
            /// gofractally/psitri#52: three words in what was padding before the
            /// provider's 64-byte aligned queues (zero in every header written
            /// before; size, offsets and stamp unchanged). The address space
            /// asked of the system for the segment file at this open, bytes.
            pub address_space_asked: u64,
            /// What was granted (the request, or a half, a quarter, ... of it).
            pub address_space_granted: u64,
            /// Bytes the compactor has copied since open. One writer.
            pub compactor_bytes_copied: u64,
            pub unused_before_provider: [u64; 3],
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
        const _: () = assert!(offset_of!($state, segment_provider_thread_state) == 120);
        const _: () = assert!(offset_of!($state, address_space_asked) == 144);
        const _: () = assert!(offset_of!($state, address_space_granted) == 152);
        const _: () = assert!(offset_of!($state, compactor_bytes_copied) == 160);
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

// ── the layout this target's C++ uses, by offset (for the writer) ──────────────
//
// A writer reads and writes the `header` file through atomics at these offsets
// (see `crate::mapping::MemRegion`); the opaque blocks above only pin the sizes.

macro_rules! native {
    ($field:ident) => {
        if HARDWARE_CACHELINE_SIZE == 128 {
            offset_of!(AllocatorState128, $field)
        } else {
            offset_of!(AllocatorState64, $field)
        }
    };
}
/// `ucc::hardware_cacheline_size`.
pub const LINE: usize = HARDWARE_CACHELINE_SIZE;
/// `sizeof(allocator_state)` on this target.
pub const NATIVE_STATE_SIZE: usize = if LINE == 128 {
    size_of::<AllocatorState128>()
} else {
    size_of::<AllocatorState64>()
};
pub const OFFSET_SEGMENT_PROVIDER: usize = native!(segment_provider);
/// `address_space_asked`, `address_space_granted`, `compactor_bytes_copied`
/// (`std::atomic<uint64_t>` each; the same in both layouts).
pub const OFFSET_ADDRESS_SPACE_ASKED: usize = native!(address_space_asked);
pub const OFFSET_ADDRESS_SPACE_GRANTED: usize = native!(address_space_granted);
pub const OFFSET_COMPACTOR_BYTES_COPIED: usize = native!(compactor_bytes_copied);
/// `_compact_thread_state` (a `segment_thread_state`: running, pid, start, last alive).
pub const OFFSET_COMPACT_THREAD_STATE: usize = native!(compact_thread_state);
/// `release_thread_state`: the thread that applies deferred releases.
pub const OFFSET_RELEASE_THREAD_STATE: usize = native!(release_thread_state);
/// The sweep that clears the read cache's bits (`read_bit_decay_thread_state`)
/// and the control block it has got to.
pub const OFFSET_READ_BIT_DECAY_THREAD_STATE: usize = native!(read_bit_decay_thread_state);
pub const OFFSET_NEXT_CLEAR_READ_BIT_POSITION: usize = native!(next_clear_read_bit_position);
const _: () = assert!(OFFSET_READ_BIT_DECAY_THREAD_STATE == 88);
const _: () = assert!(OFFSET_NEXT_CLEAR_READ_BIT_POSITION == 112);
pub const OFFSET_CACHE_DIFFICULTY: usize = native!(cache_difficulty_state);
pub const OFFSET_READ_LOCK_QUEUE: usize = native!(read_lock_queue);
pub const OFFSET_SESSION_DATA: usize = native!(session_data);
pub const OFFSET_SEGMENT_DATA: usize = native!(segment_data);

/// `mapped_memory::segment_provider`:
/// `[ ready_pinned | ready_unpinned | free_segments | mlock_segments | 4 counters | _next_alloc_seq ]`.
pub mod provider {
    use super::OFFSET_SEGMENT_PROVIDER as BASE;
    /// `sizeof(ucc::poly_buffer<segment_number>)`: 64 slots, then the occupancy
    /// bitmap, the producer count and the consumer count.
    pub const POLY_BUFFER_SIZE: usize = 64 * 4 + 3 * 8;
    pub const POLY_BITMAP: usize = 256;
    pub const POLY_PRODUCER: usize = 264;
    pub const POLY_CONSUMER: usize = 272;
    pub const READY_PINNED: usize = BASE;
    pub const READY_UNPINNED: usize = BASE + POLY_BUFFER_SIZE;
    /// `ucc::hierarchical_bitmap<max_segment_count>`: four levels, each aligned to
    /// 64 bytes; level 0 has one bit per segment.
    pub const BITMAP_L0_WORDS: usize = (crate::config::MAX_SEGMENT_COUNT / 64) as usize;
    pub const BITMAP_SIZE: usize = BITMAP_L0_WORDS * 8 + (BITMAP_L0_WORDS / 64) * 8 + 64 + 64;
    pub const FREE_SEGMENTS: usize = BASE + 576;
    pub const MLOCK_SEGMENTS: usize = FREE_SEGMENTS + BITMAP_SIZE;
    pub const COUNTERS: usize = MLOCK_SEGMENTS + BITMAP_SIZE;
    pub const NEXT_ALLOC_SEQ: usize = COUNTERS + 4 * 8;
    const _: () = assert!(BITMAP_SIZE == 133_248);
    const _: () = assert!(2 * POLY_BUFFER_SIZE <= 576);
    // the provider ends with the sequence counter, padded to its 64-byte alignment
    const _: () = assert!((NEXT_ALLOC_SEQ + 4 - BASE).next_multiple_of(64) == 267_136);
}

/// `mapped_memory::cache_difficulty_state`: the fields a new header has set.
pub mod cache_difficulty {
    use super::OFFSET_CACHE_DIFFICULTY as BASE;
    pub const TOTAL_CACHE_SIZE: usize = BASE;
    /// `_bytes_promoted_since_last_difficulty_update` (the compactor's alone).
    pub const BYTES_SINCE_UPDATE: usize = BASE + 8;
    pub const LAST_UPDATE: usize = BASE + 16;
    pub const FREQUENCY_WINDOW_MS: usize = BASE + 24;
    /// The fourteen totals, each an atomic `u64`, in the order the C++ declares
    /// them (`cache_difficulty_state.hpp`).
    pub const TOTAL_POLICY_SATISFIED_BYTES: usize = BASE + 32;
    pub const TOTAL_PROMOTED_BYTES: usize = BASE + 40;
    pub const TOTAL_HOT_TO_HOT_PROMOTIONS: usize = BASE + 48;
    pub const TOTAL_HOT_TO_HOT_PROMOTED_BYTES: usize = BASE + 56;
    pub const TOTAL_HOT_TO_HOT_DEMOTE_PRESSURE_PPM: usize = BASE + 64;
    pub const TOTAL_HOT_TO_HOT_BYTE_DEMOTE_PRESSURE_PPM: usize = BASE + 72;
    pub const TOTAL_YOUNG_HOT_SKIPS: usize = BASE + 80;
    pub const TOTAL_YOUNG_HOT_SKIPPED_BYTES: usize = BASE + 88;
    pub const TOTAL_YOUNG_HOT_SKIP_DEMOTE_PRESSURE_PPM: usize = BASE + 96;
    pub const TOTAL_YOUNG_HOT_SKIP_BYTE_DEMOTE_PRESSURE_PPM: usize = BASE + 104;
    pub const TOTAL_COLD_TO_HOT_PROMOTIONS: usize = BASE + 112;
    pub const TOTAL_COLD_TO_HOT_PROMOTED_BYTES: usize = BASE + 120;
    pub const TOTAL_PROMOTED_TO_COLD_PROMOTIONS: usize = BASE + 128;
    pub const TOTAL_PROMOTED_TO_COLD_BYTES: usize = BASE + 136;
    /// (`_last_difficulty_update` at +144: declared in the C++, never used.)
    pub const CACHE_DIFFICULTY: usize = BASE + 152;
    pub const SIZE: usize = 160;
    /// `uint64_t(-1) - (uint64_t(-1) >> 10)`, the constructor's difficulty.
    pub const INITIAL_DIFFICULTY: u64 = 0xFFC0_0000_0000_0000;
}

/// `mapped_memory::read_lock_queue`:
/// `[ recycled_segments: circular_buffer<segment_number, 1024> | session_rlock[64] ]`.
pub mod read_lock_queue {
    use super::{LINE, OFFSET_READ_LOCK_QUEUE as BASE};
    pub const RECYCLED_BUF: usize = BASE;
    pub const RECYCLED_CAPACITY: usize = 1024;
    pub const RECYCLED_PUSH_POS: usize = BASE + 4096;
    pub const RECYCLED_READ_POS: usize = RECYCLED_PUSH_POS + LINE;
    /// `session_rlock[i]` is one padded 64-bit word: the low half is the position
    /// the session has locked (all ones = not locked), the high half the queue's end.
    pub const SESSION_LOCKS: usize = RECYCLED_READ_POS + LINE;
    pub const SESSION_LOCK_STRIDE: usize = LINE;
    const _: () = assert!(SESSION_LOCKS + 64 * LINE == super::OFFSET_SESSION_DATA);
}

/// `mapped_memory::session_data`.
pub mod session_data {
    use super::{LINE, OFFSET_SESSION_DATA as BASE};
    pub const SESSION_CAP: usize = 64;
    pub const FREE_SESSIONS: usize = BASE;
    /// `rcache_queue_type = circular_buffer<ptr_address, 1024 * 256>`.
    pub const RCACHE_QUEUE: usize = BASE + LINE;
    pub const RCACHE_QUEUE_SIZE: usize = (1 << 20) + 2 * LINE;
    /// `release_queue_type = circular_buffer<ptr_address, 1024 * 32>`.
    pub const RELEASE_QUEUE: usize = RCACHE_QUEUE + SESSION_CAP * RCACHE_QUEUE_SIZE;
    pub const RELEASE_QUEUE_SIZE: usize = (1 << 17) + 2 * LINE;
    /// `dirty_segment_queue`: 4,096 segment numbers and the count in use.
    pub const DIRTY_SEGMENTS: usize = RELEASE_QUEUE + SESSION_CAP * RELEASE_QUEUE_SIZE;
    pub const DIRTY_SEGMENTS_SIZE: usize = 4096 * 4 + 4;
    pub const SESSION_SEG_SEQ: usize = DIRTY_SEGMENTS + SESSION_CAP * DIRTY_SEGMENTS_SIZE;
    pub const TOTAL_BYTES_WRITTEN: usize = SESSION_SEG_SEQ + SESSION_CAP * 4;
    const _: () = assert!(TOTAL_BYTES_WRITTEN + SESSION_CAP * 8 == super::OFFSET_SEGMENT_DATA);
    /// Offsets of a circular buffer's two positions from its start, given its
    /// payload bytes.
    pub const fn positions(payload: usize) -> (usize, usize) {
        (payload, payload + LINE)
    }
}

/// `mapped_memory::segment_meta`, one per possible segment from
/// [`OFFSET_SEGMENT_DATA`]: `{ atomic<u64> vage; atomic<u32> freed_space; atomic<u32> flags }`.
pub mod segment_meta {
    pub const SIZE: usize = 16;
    pub const VAGE: usize = 0;
    pub const FREED_SPACE: usize = 8;
    pub const FLAGS: usize = 12;
    /// `segment_meta::segment_flags`.
    pub const READ_ONLY: u32 = 1 << 0;
    pub const PINNED: u32 = 1 << 1;
    pub const ACTIVE: u32 = 1 << 2;
    pub const PENDING: u32 = 1 << 3;
    pub const FREE: u32 = 1 << 4;
    pub const QUEUED: u32 = 1 << 5;
    const _: () = assert!(
        SIZE * crate::config::MAX_SEGMENT_COUNT as usize
            == core::mem::size_of::<super::SegmentData>()
    );
}
