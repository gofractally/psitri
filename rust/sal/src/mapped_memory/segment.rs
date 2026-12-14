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
    /// Was `_first_writable_page` (the modify boundary as an OS page number).
    /// Unused: the boundary is `first_write_pos`, a byte position.
    pub unused_page: u16,
    pub session_id: u32,
    pub _pad0: u16,
    pub seg_sequence: u32,
    pub open_time_usec: u64,
    pub close_time_usec: u64,
    pub provider_sequence: u32,
    pub last_aheader_pos: u32,
    /// `_first_write_pos`: the first byte of `data` that may still be modified
    /// in place. Everything below it has been closed by a sync and is
    /// read-only; the segment size when the whole segment is. A byte position,
    /// not a page number: a sync that protects no pages (`SyncType::None`)
    /// ends right behind its header, mid-page.
    pub first_write_pos: u32,
    pub unused: u32,
    /// `ucc::weighted_average age_accumulator`: two 64-bit sums.
    pub age_accumulator: [u64; 2],
}
// SAFETY: integers only, packed.
unsafe impl crate::pod::Pod for SegmentFooter {}

const SEG: usize = SEGMENT_SIZE as usize;
const FOOT: usize = SEG - SEGMENT_FOOTER_SIZE as usize;
const _: () = assert!(SEGMENT_SIZE == 32 << 20); // SAL_PIN_LAYOUT(sizeof(segment), 32u << 20)
const _: () = assert!(size_of::<SegmentFooter>() == 64); // SAL_PIN_LAYOUT(segment_footer_size, 64)
const _: () = assert!(FOOT + offset_of!(SegmentFooter, unused_page) == SEG - 60);
const _: () = assert!(FOOT + offset_of!(SegmentFooter, first_write_pos) == SEG - 24);
const _: () = assert!(FOOT + offset_of!(SegmentFooter, session_id) == SEG - 58);
const _: () = assert!(FOOT + offset_of!(SegmentFooter, provider_sequence) == SEG - 32);
const _: () = assert!(FOOT + offset_of!(SegmentFooter, last_aheader_pos) == SEG - 28);
const _: () = assert!(FOOT + offset_of!(SegmentFooter, age_accumulator) == SEG - 16);

// ── a segment as a writer sees it ──────────────────────────────────────────────

use crate::mapping::MemRegion;
use core::sync::atomic::Ordering::{Relaxed, Release};

/// `sal::system_config::os_page_size()`.
pub fn os_page_size() -> usize {
    // SAFETY: sysconf has no preconditions.
    let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if n > 0 {
        n as usize
    } else {
        4096
    }
}

/// The footer of one segment of the mapped `segs` file: `mapped_memory::segment`'s
/// members after `data[]`, through the atomics and unaligned words the C++ uses.
#[derive(Clone, Copy)]
pub(crate) struct Segment {
    segs: MemRegion,
    /// Byte offset of the segment in the file.
    base: usize,
}
const O_ALLOC_POS: usize = FOOT + offset_of!(SegmentFooter, alloc_pos);
const O_FIRST_WRITE_POS: usize = FOOT + offset_of!(SegmentFooter, first_write_pos);
const O_SESSION_ID: usize = FOOT + offset_of!(SegmentFooter, session_id);
const O_SEG_SEQUENCE: usize = FOOT + offset_of!(SegmentFooter, seg_sequence);
const O_OPEN_TIME: usize = FOOT + offset_of!(SegmentFooter, open_time_usec);
const O_CLOSE_TIME: usize = FOOT + offset_of!(SegmentFooter, close_time_usec);
// (read and written as an atomic word: `Segment::close_time`)
const _: () = assert!(O_CLOSE_TIME % 8 == 0);
const O_PROVIDER_SEQUENCE: usize = FOOT + offset_of!(SegmentFooter, provider_sequence);
const O_LAST_AHEADER_POS: usize = FOOT + offset_of!(SegmentFooter, last_aheader_pos);
const O_AGE: usize = FOOT + offset_of!(SegmentFooter, age_accumulator);

impl Segment {
    pub(crate) fn new(segs: MemRegion, number: u32) -> Segment {
        let base = number as usize * SEG;
        assert!(base + SEG <= segs.len());
        Segment { segs, base }
    }
    /// Byte offset of the segment's first object in the `segs` file.
    pub(crate) fn base(&self) -> usize {
        self.base
    }
    /// `get_alloc_pos()`.
    pub(crate) fn alloc_pos(&self) -> u32 {
        self.segs.atomic_u32(self.base + O_ALLOC_POS).load(Relaxed)
    }
    /// `get_alloc_pos_acquire()`: for a thread that is not the segment's owner
    /// (the compactor): pairs with the release store of `set_alloc_pos`.
    pub(crate) fn alloc_pos_acquire(&self) -> u32 {
        self.segs
            .atomic_u32(self.base + O_ALLOC_POS)
            .load(core::sync::atomic::Ordering::Acquire)
    }
    /// `set_alloc_pos()`.
    pub(crate) fn set_alloc_pos(&self, pos: u32) {
        debug_assert!(pos as u64 <= SEGMENT_END_POS);
        self.segs
            .atomic_u32(self.base + O_ALLOC_POS)
            .store(pos, Release);
    }
    /// `get_first_write_pos()`: the modify boundary, a byte position (the
    /// segment size for a wholly read-only segment).
    pub(crate) fn first_write_pos(&self) -> u64 {
        self.segs
            .atomic_u32(self.base + O_FIRST_WRITE_POS)
            .load(Relaxed) as u64
    }
    pub(crate) fn set_first_write_pos(&self, pos: u32) {
        self.segs
            .atomic_u32(self.base + O_FIRST_WRITE_POS)
            .store(pos, Relaxed);
    }
    pub(crate) fn session_id(&self) -> u32 {
        self.segs.read::<u32>(self.base + O_SESSION_ID)
    }
    pub(crate) fn set_session_id(&self, id: u32) {
        self.segs.write::<u32>(self.base + O_SESSION_ID, id);
    }
    pub(crate) fn set_seg_sequence(&self, seq: u32) {
        self.segs.write::<u32>(self.base + O_SEG_SEQUENCE, seq);
    }
    pub(crate) fn set_open_time(&self, ms: u64) {
        self.segs.write::<u64>(self.base + O_OPEN_TIME, ms);
    }
    /// `_close_time_usec` (milliseconds, whatever its name): when the
    /// segment's writer finished it, 0 while it has not. An atomic: the
    /// compactor and a health sample read it of segments that are not theirs
    /// (`compactor::sealed_ms_for`), and a segment that is handed out again is
    /// given 0 while such a read may be under way.
    pub(crate) fn close_time(&self) -> u64 {
        self.segs.atomic_u64(self.base + O_CLOSE_TIME).load(Relaxed)
    }
    pub(crate) fn set_close_time(&self, ms: u64) {
        self.segs
            .atomic_u64(self.base + O_CLOSE_TIME)
            .store(ms, Relaxed);
    }
    /// `is_finalized()`.
    pub(crate) fn is_finalized(&self) -> bool {
        self.close_time() != 0
    }
    /// `is_read_only()`: the whole segment is.
    pub(crate) fn is_read_only(&self) -> bool {
        self.first_write_pos() as usize == SEG
    }
    pub(crate) fn provider_sequence(&self) -> u32 {
        self.segs.read::<u32>(self.base + O_PROVIDER_SEQUENCE)
    }
    pub(crate) fn set_provider_sequence(&self, seq: u32) {
        self.segs.write::<u32>(self.base + O_PROVIDER_SEQUENCE, seq);
    }
    pub(crate) fn last_aheader_pos(&self) -> u32 {
        self.segs.read::<u32>(self.base + O_LAST_AHEADER_POS)
    }
    pub(crate) fn set_last_aheader_pos(&self, pos: u32) {
        self.segs.write::<u32>(self.base + O_LAST_AHEADER_POS, pos);
    }
    /// `age_accumulator.reset(vage)`.
    pub(crate) fn age_reset(&self, vage: u64) {
        self.segs.write::<u64>(self.base + O_AGE, vage);
        self.segs.write::<u32>(self.base + O_AGE + 8, 1);
    }
    /// `age_accumulator.add(bytes, vage)`.
    pub(crate) fn age_add(&self, bytes: u32, vage: u64) {
        let sum = self.segs.read::<u64>(self.base + O_AGE);
        let size = self.segs.read::<u32>(self.base + O_AGE + 8);
        self.segs.write::<u64>(
            self.base + O_AGE,
            sum.wrapping_add(vage.wrapping_mul(bytes as u64)),
        );
        self.segs
            .write::<u32>(self.base + O_AGE + 8, size.wrapping_add(bytes));
    }
    /// `age_accumulator.average()`.
    pub(crate) fn age_average(&self) -> u64 {
        let sum = self.segs.read::<u64>(self.base + O_AGE);
        let size = self.segs.read::<u32>(self.base + O_AGE + 8);
        if size != 0 {
            sum / size as u64
        } else {
            0
        }
    }
    /// What the provider's `new (sp) segment()` and the stores after it leave: an
    /// empty segment that no session has.
    pub(crate) fn reset_for_reuse(&self, now_ms: u64) {
        self.set_alloc_pos(0);
        self.set_first_write_pos(0);
        self.set_session_id(u32::MAX);
        self.set_seg_sequence(u32::MAX);
        self.set_open_time(0);
        self.set_close_time(0);
        self.set_provider_sequence(0);
        self.set_last_aheader_pos(0);
        self.age_reset(now_ms);
    }
}
