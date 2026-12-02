//! `sal_art_ref/versioned.hpp` and `sal_art_ref/paged.hpp`: the two header layers
//! between `sal::alloc_header` and a node.

use core::mem::{offset_of, size_of};
use sal::{AllocHeader, PtrAddress};

/// `sal_art_ref::versioned`: `alloc_header` + a version-history address (unused by
/// the engine; always null).
#[derive(Clone, Copy)]
#[repr(C, packed)]
pub struct Versioned {
    pub header: AllocHeader,
    pub version_history: PtrAddress,
}
const _: () = assert!(size_of::<Versioned>() == 20); // static_assert in versioned.hpp

/// `sal_art_ref::paged`: `versioned` + the depth of the tail heap. The heap grows
/// down from the end of the allocation (`alloc_header::tail()`); what is in it is
/// addressed by its distance from that end, so that an object can be copied to an
/// allocation of another size.
#[derive(Clone, Copy)]
#[repr(C, packed)]
pub struct Paged {
    pub versioned: Versioned,
    /// `tail_ptr<> heap_alloc_pos`: bytes of the tail heap in use.
    pub heap_alloc_pos: u16,
}
const _: () = assert!(size_of::<Paged>() == 22); // static_assert in paged.hpp
pub const OFFSET_HEAP_ALLOC_POS: usize = offset_of!(Paged, heap_alloc_pos);
const _: () = assert!(OFFSET_HEAP_ALLOC_POS == 20);

/// The `len` bytes that start `offset_from_tail` bytes before the end of `node`
/// (`paged::resolve`), or `None` if they do not lie inside the node. An offset of
/// 0 with a length of 0 is the empty slice.
#[inline(always)]
pub fn tail_slice(node: &[u8], offset_from_tail: usize, len: usize) -> Option<&[u8]> {
    if len > offset_from_tail {
        return None;
    }
    let start = node.len().checked_sub(offset_from_tail)?;
    node.get(start..start + len)
}
