//! `sal_art_ref/inline_value.hpp`: a record of a leaf page.

use core::mem::size_of;

/// `sal_art_ref::inline_value`: the fixed part of a record,
/// `[ suffix_len | value_len | value_type | suffix[suffix_len] value[value_len] ]`.
#[derive(Clone, Copy)]
#[repr(C, packed)]
pub struct InlineValue {
    pub suffix_len: u8,
    pub value_len: u8,
    pub value_type: u8,
}
const _: () = assert!(size_of::<InlineValue>() == 3); // static_assert in inline_value.hpp

/// `inline_value::vt_*`: what the value bytes of a record mean.
pub const VT_BYTES: u8 = 0;
/// The value bytes are the 4-byte `ptr_address` of a nested tree's root.
pub const VT_SUBTREE: u8 = 1;
/// The value, and the full key, are in a `key_val_node`; the record keeps a
/// fragment of the suffix and a 2-byte code naming the node.
pub const VT_EXTERN: u8 = 2;
/// The value is in a `key_val_node` (whose key is empty); the record keeps the
/// whole suffix and the 2-byte code.
pub const VT_EXTERN_VAL: u8 = 3;
/// A typed value: the value bytes are `[u16 typenum][token]`.
pub const VT_TYPED: u8 = 4;

/// `inline_value::external_value`.
#[inline(always)]
pub const fn external_value(vt: u8) -> bool {
    vt == VT_EXTERN || vt == VT_EXTERN_VAL
}
/// `inline_value::inline_payload`.
#[inline(always)]
pub const fn inline_payload(vt: u8) -> bool {
    vt == VT_BYTES || vt == VT_TYPED
}

/// A record read out of a page: views of its suffix and value bytes, and its
/// value type as the integer stored (validated by the code that interprets it).
#[derive(Clone, Copy, Debug)]
pub struct Record<'a> {
    pub suffix: &'a [u8],
    pub value: &'a [u8],
    pub value_type: u8,
}
impl<'a> Record<'a> {
    /// Decodes the record that starts at the beginning of `bytes`; `None` if its
    /// lengths run past the end.
    #[inline(always)]
    pub fn read(bytes: &'a [u8]) -> Option<Record<'a>> {
        let suffix_len = *bytes.first()? as usize;
        let value_len = *bytes.get(1)? as usize;
        let value_type = *bytes.get(2)?;
        let suffix = bytes.get(3..3 + suffix_len)?;
        let value = bytes.get(3 + suffix_len..3 + suffix_len + value_len)?;
        Some(Record {
            suffix,
            value,
            value_type,
        })
    }
    #[inline]
    pub fn is_subtree(&self) -> bool {
        self.value_type == VT_SUBTREE
    }
    /// `inline_value::subtree_root`, for a `VT_SUBTREE` record.
    pub fn subtree_root(&self) -> Option<sal::PtrAddress> {
        sal::pod::u32_at(self.value, 0).map(sal::PtrAddress)
    }
}

/// `kRawType` (`value_hooks.hpp`): the type number of plain bytes.
pub const RAW_TYPE: u16 = 0;
/// `typed_typenum` / `typed_token`: the two parts of a typed value's stored bytes.
pub fn split_typed(stored: &[u8]) -> (u16, &[u8]) {
    match sal::pod::u16_at(stored, 0) {
        Some(t) => (t, &stored[2..]),
        None => (RAW_TYPE, &[]),
    }
}
