//! Unaligned reads of plain data out of mapped bytes.
//!
//! The node formats are packed: fields lie at odd offsets. No reference to such a
//! field is ever made; a value is copied out with an unaligned load, which costs
//! nothing on x86-64 and arm64.

/// A type every bit pattern of which is a valid value and which has no padding
/// that would be read as a field: integers, arrays of them, and `repr(C)` structs
/// of them. Enum and `bool` fields of the C++ structs are declared as `u8` in the
/// Rust mirrors and validated by their accessors, so the mirrors qualify.
///
/// # Safety
/// The implementor must be `Copy`, contain no references, pointers, `bool`s, enums
/// or other types with invalid bit patterns, and be valid when read from arbitrary
/// bytes.
pub unsafe trait Pod: Copy + 'static {}

// SAFETY: integers and byte arrays are valid for every bit pattern.
unsafe impl Pod for u8 {}
unsafe impl Pod for u16 {}
unsafe impl Pod for u32 {}
unsafe impl Pod for u64 {}
unsafe impl Pod for i64 {}
unsafe impl<const N: usize> Pod for [u8; N] {}

/// Copies a `T` out of `bytes` at `offset`, or `None` if it does not lie within.
#[inline(always)]
pub fn read<T: Pod>(bytes: &[u8], offset: usize) -> Option<T> {
    let end = offset.checked_add(core::mem::size_of::<T>())?;
    if end > bytes.len() {
        return None;
    }
    // SAFETY: [offset, offset + size_of::<T>()) was just checked to lie inside
    // `bytes`; `T: Pod` is valid for any bit pattern; the read is unaligned.
    Some(unsafe { core::ptr::read_unaligned(bytes.as_ptr().add(offset) as *const T) })
}

#[inline(always)]
pub fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    read::<u16>(bytes, offset)
}
#[inline(always)]
pub fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    read::<u32>(bytes, offset)
}
#[inline(always)]
pub fn u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    read::<u64>(bytes, offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_are_bounded() {
        let b = [1u8, 2, 3, 4, 5];
        assert_eq!(u16_at(&b, 1), Some(0x0302));
        assert_eq!(u32_at(&b, 1), Some(0x05040302));
        assert_eq!(u32_at(&b, 2), None);
        assert_eq!(u16_at(&b, usize::MAX), None);
        assert_eq!(read::<[u8; 2]>(&b, 3), Some([4, 5]));
    }
}
