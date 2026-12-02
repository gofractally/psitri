//! `sal_art_ref/smart_address.hpp`.

use sal::PtrAddress;

/// `sal_art_ref::smart_address`: a branch slot. Either the address of a child
/// object, or the offset from the node's tail of a value stored in the node, or
/// null; told apart by value:
///
/// ```text
/// raw <  0xFFFF0000   a ptr_address
/// raw >= 0xFFFF0000   a tail offset, 0xFFFFFFFF - raw   (offset 0 is null)
/// ```
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(transparent)]
pub struct SmartAddress {
    pub raw: u32,
}

impl SmartAddress {
    /// `smart_address::tail_base`.
    pub const TAIL_BASE: u32 = 0xFFFF_0000;
    pub const NULL: SmartAddress = SmartAddress { raw: u32::MAX };

    #[inline(always)]
    pub const fn is_null(self) -> bool {
        self.raw == u32::MAX
    }
    #[inline(always)]
    pub const fn is_tail(self) -> bool {
        self.raw >= Self::TAIL_BASE && self.raw != u32::MAX
    }
    #[inline(always)]
    pub const fn is_pointer(self) -> bool {
        self.raw < Self::TAIL_BASE
    }
    #[inline(always)]
    pub const fn as_pointer(self) -> PtrAddress {
        PtrAddress(self.raw)
    }
    #[inline(always)]
    pub const fn tail_offset(self) -> u16 {
        (u32::MAX - self.raw) as u16
    }
}

const _: () = assert!(core::mem::size_of::<SmartAddress>() == 4);
const _: () = assert!(SmartAddress::TAIL_BASE >= sal::numbers::FIRST_RESERVED_PTR_ADDRESS.0);
