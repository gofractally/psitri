//! `sal/mapped_memory/segment.hpp`: a segment is 32 MiB, objects from its start and
//! a 64-byte footer at its end.

use crate::config::SEGMENT_SIZE;
use core::mem::{offset_of, size_of};

/// `mapped_memory::segment_footer_size`.
pub const SEGMENT_FOOTER_SIZE: u64 = 64;
/// `segment::end_pos()`: where the object area of a segment ends.
pub const SEGMENT_END_POS: u64 = SEGMENT_SIZE - SEGMENT_FOOTER_SIZE;

/// The members of `mapped_memory::segment` after `data[]`: its last 64 bytes.
/// (`ucc::typed_int` is packed, so `_session_id` lies at an offset that is not a
/// multiple of its size; the struct is declared packed with the padding explicit.)
#[derive(Clone, Copy)]
#[repr(C, packed)]
pub struct SegmentFooter {
    /// `_alloc_pos_LOCKED`: bytes allocated from `data`.
    pub alloc_pos: u32,
    pub first_writable_page: u16,
    pub session_id: u32,
    pub _pad0: u16,
    pub seg_sequence: u32,
    pub open_time_usec: u64,
    pub close_time_usec: u64,
    pub provider_sequence: u32,
    pub last_aheader_pos: u32,
    pub unused: u64,
    /// `ucc::weighted_average age_accumulator`: two 64-bit sums.
    pub age_accumulator: [u64; 2],
}
// SAFETY: integers only, packed.
unsafe impl crate::pod::Pod for SegmentFooter {}

const SEG: usize = SEGMENT_SIZE as usize;
const FOOT: usize = SEG - SEGMENT_FOOTER_SIZE as usize;
const _: () = assert!(SEGMENT_SIZE == 32 << 20); // SAL_PIN_LAYOUT(sizeof(segment), 32u << 20)
const _: () = assert!(size_of::<SegmentFooter>() == 64); // SAL_PIN_LAYOUT(segment_footer_size, 64)
const _: () = assert!(FOOT + offset_of!(SegmentFooter, first_writable_page) == SEG - 60);
const _: () = assert!(FOOT + offset_of!(SegmentFooter, session_id) == SEG - 58);
const _: () = assert!(FOOT + offset_of!(SegmentFooter, provider_sequence) == SEG - 32);
const _: () = assert!(FOOT + offset_of!(SegmentFooter, last_aheader_pos) == SEG - 28);
const _: () = assert!(FOOT + offset_of!(SegmentFooter, age_accumulator) == SEG - 16);
