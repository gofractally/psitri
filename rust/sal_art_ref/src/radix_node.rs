//! `sal_art_ref/radix_node.hpp`: what every router node begins with.

use crate::smart_address::SmartAddress;
use crate::versioned::Paged;
use core::mem::{offset_of, size_of};
use sal::pod;

/// `sal_art_ref::radix_node_headroom`.
pub const RADIX_NODE_HEADROOM: u32 = 128;

/// `sal_art_ref::radix_node_type`: a format tag in the node (`radix_base::_rtype`).
/// Stored as a byte; the reader dispatches on the SAL header type and does not
/// interpret this field.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum RadixNodeType {
    SuffixValue = 0,
    PrefixNext,
    SetlistU8,
    SetlistU16,
    SetlistU24,
    SetlistU32,
    Bitset256,
    Bitset128,
    Bitset64,
    Full256,
}

/// `sal_art_ref::dispatch_shape`: how a node's branches are spread over cachelines,
/// kept in the low 2 bits of the control block's user field as a routing hint. The
/// reader reads every node's header and does not use the hint.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum DispatchShape {
    R1 = 0,
    R2 = 1,
    R4 = 2,
    R8 = 3,
}

/// `sal_art_ref::radix_base`: `paged` + the routing fields.
///
/// ```text
/// offset 22  radix_node_type _rtype
/// offset 23  smart_address   _term_value      where a key that ends here leads
/// offset 27  uint16_t        _prefix_length : 12;  _seg_presence : 4;
/// ```
#[derive(Clone, Copy)]
#[repr(C, packed)]
pub struct RadixBase {
    pub paged: Paged,
    pub rtype: u8,
    pub term_value: SmartAddress,
    /// `_prefix_length : 12` in the low bits, `_seg_presence : 4` above.
    pub prefix_word: u16,
}
const _: () = assert!(size_of::<RadixBase>() == 29); // static_assert in radix_node.hpp
pub const OFFSET_RTYPE: usize = offset_of!(RadixBase, rtype);
pub const OFFSET_TERM_VALUE: usize = offset_of!(RadixBase, term_value);
pub const OFFSET_PREFIX_WORD: usize = offset_of!(RadixBase, prefix_word);
const _: () = assert!(OFFSET_RTYPE == 22 && OFFSET_TERM_VALUE == 23 && OFFSET_PREFIX_WORD == 27);

/// `radix_impl<Derived, FixedHeader>::prefix_capacity`: a node's first cacheline is
/// `[ radix_base 29 | FixedHeader | prefix ]`.
pub const fn prefix_capacity(fixed_header_size: usize) -> usize {
    sal::CACHELINE_SIZE as usize - size_of::<RadixBase>() - fixed_header_size
}

/// `sal_art_ref::range_count`: dense nodes share their children per range of 16
/// branches.
pub const RANGE_COUNT: usize = 16;
/// `sal_art_ref::range_of`.
pub const fn range_of(byte: u8) -> usize {
    (byte as usize * RANGE_COUNT) >> 8
}

/// `sal_art_ref::range_ctrs`: the fixed header of the dense nodes (`large_radix`),
/// the handles of the per-range share counters in the `iref` files. The reader
/// does not use the counters.
#[derive(Clone, Copy)]
#[repr(C, packed)]
pub struct RangeCtrs {
    pub region: u16,
    pub off: [u16; RANGE_COUNT],
}
const _: () = assert!(size_of::<RangeCtrs>() == 2 + 2 * RANGE_COUNT); // static_assert

/// The fields of `radix_base` read out of a node of at least one cacheline.
#[derive(Clone, Copy, Debug)]
pub struct BaseFields {
    pub term_value: SmartAddress,
    pub prefix_length: usize,
    pub seg_presence: u8,
}
#[inline(always)]
pub fn read_base(node: &[u8]) -> Option<BaseFields> {
    let term_value = SmartAddress {
        raw: pod::u32_at(node, OFFSET_TERM_VALUE)?,
    };
    let word = pod::u16_at(node, OFFSET_PREFIX_WORD)?;
    Some(BaseFields {
        term_value,
        prefix_length: (word & 0x0FFF) as usize,
        seg_presence: (word >> 12) as u8,
    })
}
