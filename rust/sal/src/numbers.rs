//! `sal/numbers.hpp`: the typed integers.

use crate::pod::Pod;
use std::fmt;

/// `sal::ptr_address`: the index of an object's control block. The stable identity
/// of an object; where its bytes are is in the control block.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(transparent)]
pub struct PtrAddress(pub u32);
// SAFETY: a transparent u32.
unsafe impl Pod for PtrAddress {}

/// `sal::null_ptr_address`.
pub const NULL_PTR_ADDRESS: PtrAddress = PtrAddress(u32::MAX);
/// `sal::reserved_ptr_address_count`: the top 2^16 addresses are never objects.
pub const RESERVED_PTR_ADDRESS_COUNT: u32 = 1 << 16;
/// `sal::first_reserved_ptr_address` (0xFFFF0000).
pub const FIRST_RESERVED_PTR_ADDRESS: PtrAddress =
    PtrAddress(u32::MAX - (RESERVED_PTR_ADDRESS_COUNT - 1));

impl PtrAddress {
    #[inline]
    pub const fn is_null(self) -> bool {
        self.0 == u32::MAX
    }
    /// `sal::is_reserved_ptr_address`.
    #[inline]
    pub const fn is_reserved(self) -> bool {
        self.0 >= FIRST_RESERVED_PTR_ADDRESS.0
    }
}
impl fmt::Debug for PtrAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_null() {
            write!(f, "ptr_address(null)")
        } else {
            write!(f, "ptr_address({})", self.0)
        }
    }
}

/// `sal::segment_number`.
pub type SegmentNumber = u32;
/// `sal::root_object_number`.
pub type RootObjectNumber = u32;

/// `sal::tree_id`: a root-object slot's packed word, root address in the low 32 bits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TreeId {
    pub root: PtrAddress,
}
impl TreeId {
    /// `tree_id::unpack`.
    #[inline]
    pub const fn unpack(packed: u64) -> Self {
        TreeId {
            root: PtrAddress(packed as u32),
        }
    }
    /// `tree_id::pack`.
    #[inline]
    pub const fn pack(self) -> u64 {
        self.root.0 as u64
    }
    #[inline]
    pub const fn is_valid(self) -> bool {
        !self.root.is_null()
    }
}

const _: () = assert!(FIRST_RESERVED_PTR_ADDRESS.0 == 0xFFFF_0000);
