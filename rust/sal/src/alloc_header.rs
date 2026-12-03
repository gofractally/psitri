//! `sal/alloc_header.hpp`: the 16 bytes every object begins with, and the sync
//! marker a segment carries between commits.

use crate::numbers::PtrAddress;
use crate::pod::{self, Pod};
use core::mem::{offset_of, size_of};

/// `sal::header_type`: the 7-bit type of an object. 0..=2 are SAL's own; an engine's
/// types start at [`HeaderType::START_USER_TYPE`].
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
#[repr(transparent)]
pub struct HeaderType(pub u8);
impl HeaderType {
    pub const UNDEFINED: HeaderType = HeaderType(0);
    pub const ALLOC_HEAD: HeaderType = HeaderType(1);
    pub const SYNC_HEAD: HeaderType = HeaderType(2);
    pub const START_USER_TYPE: HeaderType = HeaderType(3);
    pub const MAX_USER_TYPE: HeaderType = HeaderType((1 << 7) - 1);
}

/// `sal::version_t`: a 48-bit little-endian number.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(C)]
pub struct Version {
    pub bytes: [u8; 6],
}
impl Version {
    #[inline]
    pub const fn get(self) -> u64 {
        let b = self.bytes;
        b[0] as u64
            | (b[1] as u64) << 8
            | (b[2] as u64) << 16
            | (b[3] as u64) << 24
            | (b[4] as u64) << 32
            | (b[5] as u64) << 40
    }
}

/// `sal::ptr_address_seq` (`control_block_alloc.hpp`): an object's address and the
/// sequence number of its allocation. Packed: 4 + 6 bytes.
#[derive(Clone, Copy)]
#[repr(C, packed)]
pub struct PtrAddressSeq {
    pub address: PtrAddress,
    pub sequence: Version,
}
const _: () = assert!(size_of::<PtrAddressSeq>() == 10);

/// `sal::alloc_header`: the base of every allocated object.
///
/// ```text
/// offset 0   uint16_t        _checksum
/// offset 2   ptr_address_seq _address   {address:32, sequence:48}
/// offset 12  uint32_t        _size : 25;  _type : 7;
/// ```
///
/// Never referenced in place: [`AllocHeader::read`] copies it out of the mapping.
#[derive(Clone, Copy)]
#[repr(C, packed)]
pub struct AllocHeader {
    pub checksum: u16,
    pub address: PtrAddressSeq,
    /// `_size : 25` in the low bits, `_type : 7` above them.
    pub size_type: u32,
}
// SAFETY: integers and byte arrays only, packed, no padding.
unsafe impl Pod for AllocHeader {}

const _: () = assert!(size_of::<AllocHeader>() == 16); // static_assert + SAL_PIN_LAYOUT
const _: () = assert!(offset_of!(AllocHeader, checksum) == 0); // "MUST stay the first member"
const _: () = assert!(offset_of!(AllocHeader, address) == 2);
const _: () = assert!(offset_of!(AllocHeader, size_type) == 12);

impl AllocHeader {
    pub const SIZE_BITS: u32 = 25;
    pub const SIZE: usize = 16;

    #[inline(always)]
    pub fn read(bytes: &[u8]) -> Option<AllocHeader> {
        pod::read::<AllocHeader>(bytes, 0)
    }
    /// `alloc_header::size()`: bytes of the whole allocation, a multiple of 128.
    #[inline(always)]
    pub fn size(&self) -> u32 {
        self.size_type & ((1 << Self::SIZE_BITS) - 1)
    }
    /// `alloc_header::type()`.
    #[inline(always)]
    pub fn header_type(&self) -> HeaderType {
        HeaderType((self.size_type >> Self::SIZE_BITS) as u8)
    }
    #[inline(always)]
    pub fn address(&self) -> PtrAddress {
        self.address.address
    }
    #[inline]
    pub fn sequence(&self) -> u64 {
        let seq = self.address.sequence;
        seq.get()
    }
    #[inline]
    pub fn checksum(&self) -> u16 {
        self.checksum
    }
    #[inline]
    pub fn has_checksum(&self) -> bool {
        self.checksum != 0
    }
    /// Decodes the size/type word (for tests of the bitfield layout).
    pub const fn pack_size_type(size: u32, ty: u8) -> u32 {
        (size & ((1 << Self::SIZE_BITS) - 1)) | ((ty as u32) << Self::SIZE_BITS)
    }
}

/// `XXH3_64bits`, the hash of both checksums of the format.
#[inline]
pub fn xxh3_64(bytes: &[u8]) -> u64 {
    xxhash_rust::xxh3::xxh3_64(bytes)
}
/// `alloc_header::calculate_checksum()` of the object whose bytes (header first,
/// `size()` of them) are `object`: the low 16 bits of the XXH3 of everything
/// after the checksum field.
#[inline]
pub fn calculate_checksum(object: &[u8]) -> u16 {
    xxh3_64(&object[2..]) as u16
}
/// `alloc_header::verify_checksum()`: an object without a checksum (0) verifies.
#[inline]
pub fn verify_checksum(object: &[u8]) -> bool {
    let stored = u16::from_le_bytes([object[0], object[1]]);
    stored == 0 || stored == calculate_checksum(object)
}

/// `sal::copy_could_be_whole`: what a rebuild of the control blocks from the
/// segments can say, without knowing the type, about a copy of an object that
/// has another copy of the same sequence: whether these bytes can be what was
/// written.
///
/// * A copy that carries a checksum is whole exactly when the checksum matches.
/// * A copy without one whose bytes after the header are all zero is not an
///   object: it is a header in front of a place nothing was written to (what a
///   compactor that advanced the allocation position before it copied left when
///   it died). No engine stores an object like that.
/// * Any other copy without a checksum cannot be told from a whole one here.
pub fn copy_could_be_whole(object: &[u8]) -> bool {
    let stored = u16::from_le_bytes([object[0], object[1]]);
    if stored != 0 {
        return stored == calculate_checksum(object);
    }
    object[AllocHeader::SIZE..].iter().any(|b| *b != 0)
}

/// `sal::sync_header_user_data_capacity`.
pub const SYNC_HEADER_USER_DATA_CAPACITY: usize = 27;

/// `sal::sync_header`: written into a segment at each sync. The reader does not
/// interpret it (recovery does); it is here because its size is part of the pinned
/// layout.
#[derive(Clone, Copy)]
#[repr(C, packed)]
pub struct SyncHeader {
    pub header: AllocHeader,
    pub time_stamp_usec: u64,
    pub prev_aheader_pos: u32,
    pub start_checksum_pos: u32,
    pub user_data: [u8; SYNC_HEADER_USER_DATA_CAPACITY],
    pub user_data_size: u8,
    pub sync_checksum: u64,
}
const _: () = assert!(size_of::<SyncHeader>() == 68); // static_assert + SAL_PIN_LAYOUT

/// `sal::sync_root_info`, the user data of a commit's sync header.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct SyncRootInfo {
    pub root_index: u32,
    pub root_address: u32,
    pub version_address: u32,
    pub root_version: u64,
}
const _: () = assert!(size_of::<SyncRootInfo>() <= SYNC_HEADER_USER_DATA_CAPACITY);

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn size_and_type_share_a_word() {
        // _size is the first bitfield: the low 25 bits
        let mut raw = [0u8; 16];
        raw[2..6].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        raw[6..12].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        raw[12..16].copy_from_slice(&AllocHeader::pack_size_type(2048, 15).to_le_bytes());
        let h = AllocHeader::read(&raw).unwrap();
        assert_eq!(h.size(), 2048);
        assert_eq!(h.header_type(), HeaderType(15));
        assert_eq!(h.address(), PtrAddress(0xDEAD_BEEF));
        assert_eq!(h.sequence(), 0x0605_0403_0201);
        assert_eq!(AllocHeader::pack_size_type((1 << 25) - 128, 127) >> 25, 127);
        assert!(AllocHeader::read(&raw[..15]).is_none());
    }
}
