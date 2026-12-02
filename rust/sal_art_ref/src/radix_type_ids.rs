//! `sal_art_ref/radix_type_ids.hpp`: the SAL header type of every object kind.

use sal::HeaderType;

/// `radix_type_ids::base`: `sal::header_type::start_user_type`.
pub const BASE: u8 = HeaderType::START_USER_TYPE.0;

pub const LEAF: HeaderType = HeaderType(BASE);
pub const SETLIST_U8: HeaderType = HeaderType(BASE + 1);
pub const SETLIST_U16: HeaderType = HeaderType(BASE + 2);
pub const SETLIST_U32: HeaderType = HeaderType(BASE + 3);
/// Reserved: never produced.
pub const BITSET1: HeaderType = HeaderType(BASE + 4);
pub const BITSET_R2: HeaderType = HeaderType(BASE + 5);
pub const BITSET_R4: HeaderType = HeaderType(BASE + 6);
pub const FULL_RADIX: HeaderType = HeaderType(BASE + 7);
pub const BUCKET: HeaderType = HeaderType(BASE + 8);
pub const BITSET_C1_32: HeaderType = HeaderType(BASE + 9);
pub const BITSET_C1_64: HeaderType = HeaderType(BASE + 10);
pub const BITSET_C1_128: HeaderType = HeaderType(BASE + 11);
pub const LEAF_PAGE: HeaderType = HeaderType(BASE + 12);
pub const KEY_VAL: HeaderType = HeaderType(BASE + 13);
pub const VALUE_CHUNK: HeaderType = HeaderType(BASE + 14);

/// The types a Large Engine writer registers with SAL (`types.bin`): every id
/// above. A store whose `types.bin` names a type outside this set was written by
/// something this reader does not know.
pub const KNOWN_TYPES: u128 = {
    let mut bits = 0u128;
    let mut t = BASE;
    while t <= VALUE_CHUNK.0 {
        bits |= 1 << t;
        t += 1;
    }
    bits
};

/// `radix_type_ids::radix_kind`: the node taxonomy as an enum (enumerator order is
/// the header type's offset from `BASE`), extended by the two value object kinds
/// the C++ enum leaves out.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
#[repr(u8)]
pub enum RadixKind {
    Leaf = 0,
    SetlistU8,
    SetlistU16,
    SetlistU32,
    Bitset1,
    BitsetR2,
    BitsetR4,
    Full,
    Bucket,
    C1_32,
    C1_64,
    C1_128,
    Page,
    KeyVal,
    ValueChunk,
}
pub const RADIX_KIND_COUNT: usize = 15;

/// `radix_type_ids::kind_of`, validated: `None` for a header type that is not one
/// of the engine's.
pub const fn kind_of(t: HeaderType) -> Option<RadixKind> {
    Some(match t.0.wrapping_sub(BASE) {
        0 => RadixKind::Leaf,
        1 => RadixKind::SetlistU8,
        2 => RadixKind::SetlistU16,
        3 => RadixKind::SetlistU32,
        4 => RadixKind::Bitset1,
        5 => RadixKind::BitsetR2,
        6 => RadixKind::BitsetR4,
        7 => RadixKind::Full,
        8 => RadixKind::Bucket,
        9 => RadixKind::C1_32,
        10 => RadixKind::C1_64,
        11 => RadixKind::C1_128,
        12 => RadixKind::Page,
        13 => RadixKind::KeyVal,
        14 => RadixKind::ValueChunk,
        _ => return None,
    })
}

const _: () = assert!(BASE == 3);
const _: () = assert!(LEAF_PAGE.0 == 15 && KEY_VAL.0 == 16 && VALUE_CHUNK.0 == 17);
const _: () = assert!(KNOWN_TYPES == 0x3fff8);
