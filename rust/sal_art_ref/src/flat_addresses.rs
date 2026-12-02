//! `sal_art_ref/flat_addresses.hpp`: `[ _naddr | _pad | addr[0] addr[1] ... ]`, a
//! rank-dense array of 4-byte `smart_address`es in a fixed footprint.

/// Offset of the first address from the start of a `flat_addresses`.
pub const DATA_OFFSET: usize = 2;
/// `flat_addresses<ByteCapacity>::capacity`.
pub const fn capacity(byte_capacity: usize) -> usize {
    (byte_capacity - DATA_OFFSET) / 4
}
const _: () = assert!(capacity(112) == 27 && capacity(120) == 29);
