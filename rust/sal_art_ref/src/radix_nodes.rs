//! `sal_art_ref/radix_nodes.hpp`, `radix_c1.hpp`, `radix_bitset.hpp`,
//! `radix_full.hpp`: the router nodes of the page model.
//!
//! | encoding | size | branches |
//! |---|---|---|
//! | `setlist_u8` | 128 | up to 19 sorted stem bytes, branches anchored at the end of the cacheline |
//! | `bitset_c1_{32,64,128}` | 128 | a presence mask over a window of bytes, rank-dense branches |
//! | `bitset_r2` | 384 | 2 segments of 128 byte values, each a bitset and rank-dense branches |
//! | `bitset_r4` | 640 | 4 segments of 64 |
//! | `full_radix` | 1152 | 256 branches indexed by the byte |
//!
//! Each view is a borrowed slice of the node's bytes; its constructor checks what
//! the accessors rely on, so no accessor reads outside the node. Every router of
//! the page model consumes one key byte per hop.
//!
//! Not read: `setlist_u16` and `setlist_u32` (multi-byte stems, produced only with
//! the engine's wide-stem option), and the pre-page terminals `leaf_node` and
//! `bucket_node`. [`crate::radix_engine`] reports a store that holds one as
//! unsupported.

use crate::bitset::Bitset;
use crate::flat_addresses;
use crate::radix_node::{prefix_capacity, read_base, BaseFields, RadixBase, RangeCtrs};
use crate::smart_address::SmartAddress;
use core::mem::size_of;
use sal::pod;

const CL: usize = sal::CACHELINE_SIZE as usize;

// ── setlist ────────────────────────────────────────────────────────────────────

/// `setlist_fixed`.
#[derive(Clone, Copy)]
#[repr(C, packed)]
pub struct SetlistFixed {
    pub nstems: u16,
}
const SETLIST_OFFSET_NSTEMS: usize = size_of::<RadixBase>();
const SETLIST_VAR: usize = size_of::<RadixBase>() + size_of::<SetlistFixed>();
/// `setlist_node<uint8_t>::var_capacity`: bytes for prefix, stems and branches.
pub const SETLIST_VAR_CAPACITY: usize = prefix_capacity(size_of::<SetlistFixed>());
const _: () = assert!(SETLIST_VAR == 31 && SETLIST_VAR_CAPACITY == 97);
const _: () = assert!(SETLIST_VAR + SETLIST_VAR_CAPACITY == 128); // sizeof(setlist_node<uint8_t>)

/// `setlist_node<uint8_t>`: prefix, then the sorted stems; branch `i` is at
/// `var_capacity - (i + 1) * 4` of the variable region.
#[derive(Clone, Copy)]
pub struct SetlistU8<'a> {
    var: &'a [u8; SETLIST_VAR_CAPACITY],
    base: BaseFields,
    nstems: usize,
}
impl<'a> SetlistU8<'a> {
    pub fn new(node: &'a [u8]) -> Option<Self> {
        let base = read_base(node)?;
        let nstems = pod::u16_at(node, SETLIST_OFFSET_NSTEMS)? as usize;
        let var: &[u8; SETLIST_VAR_CAPACITY] = node
            .get(SETLIST_VAR..SETLIST_VAR + SETLIST_VAR_CAPACITY)?
            .try_into()
            .ok()?;
        // room_for_one's invariant: prefix + stems + branches fit the region
        if base.prefix_length + nstems * 5 > SETLIST_VAR_CAPACITY {
            return None;
        }
        Some(SetlistU8 { var, base, nstems })
    }
    #[inline(always)]
    pub fn nstems(&self) -> usize {
        self.nstems
    }
    #[inline(always)]
    pub fn prefix(&self) -> &'a [u8] {
        &self.var[..self.base.prefix_length]
    }
    #[inline(always)]
    pub fn stems(&self) -> &'a [u8] {
        &self.var[self.base.prefix_length..self.base.prefix_length + self.nstems]
    }
    /// `branch_at(i)`; null for an index that is not a stem's.
    #[inline(always)]
    pub fn branch_at(&self, i: usize) -> SmartAddress {
        if i >= self.nstems {
            return SmartAddress::NULL;
        }
        let at = SETLIST_VAR_CAPACITY - (i + 1) * 4;
        SmartAddress {
            raw: u32::from_le_bytes([
                self.var[at],
                self.var[at + 1],
                self.var[at + 2],
                self.var[at + 3],
            ]),
        }
    }
    /// `lower_bound_index`: the first index whose stem is `>= s`.
    #[inline(always)]
    pub fn lower_bound_index(&self, s: u8) -> usize {
        self.stems().iter().filter(|&&x| x < s).count()
    }
}

// ── bitset_c1 ──────────────────────────────────────────────────────────────────

/// `c1_cap(Width)`: branches of a `bitset_c1` node.
pub const fn c1_cap(width: usize) -> usize {
    (96 - width / 8) / 4
}
const _: () = assert!(c1_cap(32) == 23 && c1_cap(64) == 22 && c1_cap(128) == 20);
/// `sizeof(c1_fixed<Width>)`: base byte, mask, branches.
pub const fn c1_fixed_size(width: usize) -> usize {
    1 + width / 8 + c1_cap(width) * 4
}
// each c1 node is one cacheline with 2 bytes of (unused) prefix room
const _: () = assert!(prefix_capacity(c1_fixed_size(32)) == 2);
const _: () = assert!(prefix_capacity(c1_fixed_size(64)) == 2);
const _: () = assert!(prefix_capacity(c1_fixed_size(128)) == 2);
const C1_OFFSET_BASE: usize = size_of::<RadixBase>();
const C1_OFFSET_MASK: usize = C1_OFFSET_BASE + 1;

/// `bitset_c1_node<Width>`: a presence mask over the byte window
/// `[base, base + Width)` and a rank-dense branch array.
#[derive(Clone, Copy)]
pub struct BitsetC1<'a> {
    node: &'a [u8; CL],
    base: BaseFields,
    width: u32,
    window_base: u32,
    mask: u128,
}
impl<'a> BitsetC1<'a> {
    pub fn new(node: &'a [u8], width: u32) -> Option<Self> {
        debug_assert!(matches!(width, 32 | 64 | 128));
        let node: &[u8; CL] = node.get(..CL)?.try_into().ok()?;
        let base = read_base(node)?;
        let mut m = [0u8; 16];
        let n = width as usize / 8;
        m[..n].copy_from_slice(&node[C1_OFFSET_MASK..C1_OFFSET_MASK + n]);
        let mask = u128::from_le_bytes(m);
        if mask.count_ones() as usize > c1_cap(width as usize) {
            return None;
        }
        Some(BitsetC1 {
            node,
            base,
            width,
            window_base: node[C1_OFFSET_BASE] as u32,
            mask,
        })
    }
    #[inline]
    pub fn window_base(&self) -> u32 {
        self.window_base
    }
    #[inline]
    pub fn count(&self) -> u32 {
        self.mask.count_ones()
    }
    #[inline]
    pub fn prefix(&self) -> &'a [u8] {
        let at = C1_OFFSET_BASE + c1_fixed_size(self.width as usize);
        let cap = prefix_capacity(c1_fixed_size(self.width as usize));
        &self.node[at..at + self.base.prefix_length.min(cap)]
    }
    #[inline(always)]
    fn branch_slot(&self, pos: u32) -> SmartAddress {
        let at = C1_OFFSET_MASK + self.width as usize / 8 + pos as usize * 4;
        // pos < count() <= cap, so the slot is inside the fixed header
        match pod::u32_at(self.node, at) {
            Some(raw) if (pos as usize) < c1_cap(self.width as usize) => SmartAddress { raw },
            _ => SmartAddress::NULL,
        }
    }
    /// `find(b)`.
    #[inline(always)]
    pub fn find(&self, b: u32) -> SmartAddress {
        let d = b.wrapping_sub(self.window_base);
        if d >= self.width || (self.mask >> d) & 1 == 0 {
            return SmartAddress::NULL;
        }
        self.branch_slot((self.mask & ((1u128 << d) - 1)).count_ones())
    }
    /// Smallest present byte `>= b`, else 256.
    #[inline(always)]
    pub fn np(&self, b: i32) -> i32 {
        let d = (b - self.window_base as i32).max(0) as u32;
        if d >= self.width {
            return 256;
        }
        let m = self.mask & (!0u128 << d);
        let byte = self.window_base + m.trailing_zeros();
        if m == 0 || byte > 255 {
            256
        } else {
            byte as i32
        }
    }
    /// Largest present byte `<= b`, else -1.
    #[inline]
    pub fn pp(&self, b: i32) -> i32 {
        let d = b.min(255) - self.window_base as i32;
        if d < 0 {
            return -1;
        }
        let d = (d as u32).min(self.width - 1);
        let m = if d == 127 {
            self.mask
        } else {
            self.mask & ((1u128 << (d + 1)) - 1)
        };
        if m == 0 {
            -1
        } else {
            (self.window_base + 127 - m.leading_zeros()) as i32
        }
    }
}

// ── bitset_r2 / bitset_r4 ──────────────────────────────────────────────────────

/// The dense nodes' first cacheline: `[ radix_base | range_ctrs | prefix ]`.
const LARGE_PREFIX_OFFSET: usize = size_of::<RadixBase>() + size_of::<RangeCtrs>();
/// `large_radix<...>::prefix_capacity`.
pub const LARGE_PREFIX_CAPACITY: usize = prefix_capacity(size_of::<RangeCtrs>());
const _: () = assert!(LARGE_PREFIX_OFFSET == 63 && LARGE_PREFIX_CAPACITY == 65);
/// `bitset_rN_node::branch_offset` and `full_radix_node::branch_offset`.
pub const BRANCH_OFFSET: usize = 128;

/// `bitset_rN_node<SegShift>`: `256 >> SegShift` segments of one cacheline each
/// from offset 128. A segment is `radix_bitset<seg_width, 128, flat_addresses>`:
/// a `bitset<seg_width>` of present bytes, then `_naddr`, a pad byte, and the
/// branches in rank order. `WORDS` is the bitset's size in 64-bit words.
#[derive(Clone, Copy)]
pub struct BitsetRN<'a, const SEG_SHIFT: u32, const WORDS: usize> {
    node: &'a [u8],
    base: BaseFields,
}
/// `bitset_r2_node`: 2 segments of 128.
pub type BitsetR2<'a> = BitsetRN<'a, 7, 2>;
/// `bitset_r4_node`: 4 segments of 64.
pub type BitsetR4<'a> = BitsetRN<'a, 6, 1>;
pub const BITSET_R2_SIZE: usize = 384;
pub const BITSET_R4_SIZE: usize = 640;

impl<'a, const SEG_SHIFT: u32, const WORDS: usize> BitsetRN<'a, SEG_SHIFT, WORDS> {
    pub const NSEG: usize = 256 >> SEG_SHIFT;
    pub const SEG_WIDTH: usize = 1 << SEG_SHIFT;
    pub const SEG_MASK: i32 = (1 << SEG_SHIFT) - 1;
    /// Bytes of the head: the header cacheline and the segments.
    pub const HEAD_SIZE: usize = BRANCH_OFFSET + Self::NSEG * CL;
    const PRESENT_BYTES: usize = WORDS * 8;
    const CAPACITY: usize = flat_addresses::capacity(CL - Self::PRESENT_BYTES);
    const LAYOUT_OK: () = assert!(WORDS * 64 == 1 << SEG_SHIFT);

    pub fn new(node: &'a [u8]) -> Option<Self> {
        #[allow(clippy::let_unit_value)]
        let _ = Self::LAYOUT_OK;
        let node = node.get(..Self::HEAD_SIZE)?;
        Some(BitsetRN {
            node,
            base: read_base(node)?,
        })
    }
    #[inline]
    pub fn prefix(&self) -> &'a [u8] {
        &self.node[LARGE_PREFIX_OFFSET
            ..LARGE_PREFIX_OFFSET + self.base.prefix_length.min(LARGE_PREFIX_CAPACITY)]
    }
    #[inline(always)]
    fn present(&self, s: usize) -> Bitset<WORDS> {
        // s < NSEG, and new() checked the node holds NSEG segments
        Bitset::read(self.node, BRANCH_OFFSET + s * CL).unwrap_or(Bitset { words: [0; WORDS] })
    }
    /// Branches in segment `s` (`flat_addresses::size`).
    pub fn seg_size(&self, s: usize) -> usize {
        self.node
            .get(BRANCH_OFFSET + s * CL + Self::PRESENT_BYTES)
            .copied()
            .unwrap_or(0) as usize
    }
    /// `find(b)`: null if the byte is absent (or its rank is beyond the segment's
    /// branches, which a well-formed node never has).
    #[inline(always)]
    pub fn find(&self, b: u32) -> SmartAddress {
        let s = (b >> SEG_SHIFT) as usize;
        if s >= Self::NSEG {
            return SmartAddress::NULL;
        }
        let lb = b as i32 & Self::SEG_MASK;
        let present = self.present(s);
        if !present.test(lb) {
            return SmartAddress::NULL;
        }
        let pos = present.rank(lb) as usize;
        if pos >= Self::CAPACITY.min(self.seg_size(s)) {
            return SmartAddress::NULL;
        }
        let at =
            BRANCH_OFFSET + s * CL + Self::PRESENT_BYTES + flat_addresses::DATA_OFFSET + pos * 4;
        pod::u32_at(self.node, at).map_or(SmartAddress::NULL, |raw| SmartAddress { raw })
    }
    /// Smallest present byte `>= b`, else 256.
    #[inline(always)]
    pub fn np(&self, b: i32) -> i32 {
        let b = b.max(0);
        let mut s = b >> SEG_SHIFT;
        while (s as usize) < Self::NSEG {
            let lo = if s == b >> SEG_SHIFT {
                b & Self::SEG_MASK
            } else {
                0
            };
            let nx = self.present(s as usize).next_set(lo);
            if nx >= 0 {
                return (s << SEG_SHIFT) + nx;
            }
            s += 1;
        }
        256
    }
    /// Largest present byte `<= b`, else -1.
    #[inline]
    pub fn pp(&self, b: i32) -> i32 {
        if b < 0 {
            return -1;
        }
        let b = b.min(255);
        let mut s = b >> SEG_SHIFT;
        while s >= 0 {
            let hi = if s == b >> SEG_SHIFT {
                b & Self::SEG_MASK
            } else {
                Self::SEG_MASK
            };
            let pv = self.present(s as usize).prev_set(hi);
            if pv >= 0 {
                return (s << SEG_SHIFT) + pv;
            }
            s -= 1;
        }
        -1
    }
}
const _: () = assert!(BitsetR2::HEAD_SIZE == BITSET_R2_SIZE); // sizeof(bitset_r2_node) == 384
const _: () = assert!(BitsetR4::HEAD_SIZE == BITSET_R4_SIZE); // sizeof(bitset_r4_node) == 640

// ── full_radix ─────────────────────────────────────────────────────────────────

/// `sizeof(full_radix_node)`: the header cacheline and `radix_full<256>`.
pub const FULL_RADIX_SIZE: usize = BRANCH_OFFSET + 256 * 4;
const _: () = assert!(FULL_RADIX_SIZE == 1152);

/// `full_radix_node`: `branches[byte]` at offset 128, null where there is none.
#[derive(Clone, Copy)]
pub struct FullRadix<'a> {
    node: &'a [u8],
    base: BaseFields,
}
impl<'a> FullRadix<'a> {
    pub fn new(node: &'a [u8]) -> Option<Self> {
        let node = node.get(..FULL_RADIX_SIZE)?;
        Some(FullRadix {
            node,
            base: read_base(node)?,
        })
    }
    #[inline]
    pub fn prefix(&self) -> &'a [u8] {
        &self.node[LARGE_PREFIX_OFFSET
            ..LARGE_PREFIX_OFFSET + self.base.prefix_length.min(LARGE_PREFIX_CAPACITY)]
    }
    #[inline(always)]
    pub fn find(&self, b: u32) -> SmartAddress {
        if b > 255 {
            return SmartAddress::NULL;
        }
        pod::u32_at(self.node, BRANCH_OFFSET + 4 * b as usize)
            .map_or(SmartAddress::NULL, |raw| SmartAddress { raw })
    }
    /// `radix_full::next_present`, as the engine's adaptor uses it: 256 if none.
    #[inline(always)]
    pub fn np(&self, b: i32) -> i32 {
        let mut i = b.max(0);
        while i < 256 {
            if !self.find(i as u32).is_null() {
                return i;
            }
            i += 1;
        }
        256
    }
    /// `radix_full::prev_present`: -1 if none.
    pub fn pp(&self, b: i32) -> i32 {
        let mut i = b.min(255);
        while i >= 0 {
            if !self.find(i as u32).is_null() {
                return i;
            }
            i -= 1;
        }
        -1
    }
}

// ── the uniform ordered interface (radix_engine.hpp: SLAd, C1Ad, BSAd, FullAd) ──

/// The interface the engine's descent uses on a router of any encoding: an ordered
/// cursor `c` over the node's branches (`first`/`next`/`last`/`prev`), the key
/// byte of a position (`cell`) and its branch.
///
/// A position is an entry index for a setlist and a byte value for the others;
/// "no position" is `valid(c) == false` going up and a negative value going down.
///
/// The descent is written once, generic over this trait, and instantiated per
/// node type (the C++ passes a per-type adaptor to a generic lambda): the node's
/// type is switched on once per hop, not once per call.
pub trait RouterOps<'a>: Copy {
    fn prefix(&self) -> &'a [u8];
    /// `term_value()`: where a key that ends at this node leads; null if nowhere.
    fn term(&self) -> SmartAddress;
    fn first(&self) -> i32;
    fn valid(&self, c: i32) -> bool;
    fn next(&self, c: i32) -> i32;
    /// The last position, or -1 if the node has no branch.
    fn last(&self) -> i32;
    /// The position before `c`, or -1.
    fn prev(&self, c: i32) -> i32;
    /// The key byte of position `c` (which must be valid).
    fn cell(&self, c: i32) -> u32;
    fn branch(&self, c: i32) -> SmartAddress;
    /// The first position whose key byte is `>= byte` (not valid if there is none).
    fn lower(&self, byte: u8) -> i32;
}

impl<'a> RouterOps<'a> for SetlistU8<'a> {
    #[inline(always)]
    fn prefix(&self) -> &'a [u8] {
        SetlistU8::prefix(self)
    }
    #[inline(always)]
    fn term(&self) -> SmartAddress {
        self.base.term_value
    }
    #[inline(always)]
    fn first(&self) -> i32 {
        0
    }
    #[inline(always)]
    fn valid(&self, c: i32) -> bool {
        c >= 0 && (c as usize) < self.nstems
    }
    #[inline(always)]
    fn next(&self, c: i32) -> i32 {
        c + 1
    }
    #[inline(always)]
    fn last(&self) -> i32 {
        self.nstems as i32 - 1
    }
    #[inline(always)]
    fn prev(&self, c: i32) -> i32 {
        c - 1
    }
    #[inline(always)]
    fn cell(&self, c: i32) -> u32 {
        self.stems().get(c as usize).copied().unwrap_or(0) as u32
    }
    #[inline(always)]
    fn branch(&self, c: i32) -> SmartAddress {
        if c < 0 {
            return SmartAddress::NULL;
        }
        self.branch_at(c as usize)
    }
    #[inline(always)]
    fn lower(&self, byte: u8) -> i32 {
        self.lower_bound_index(byte) as i32
    }
}

/// The three byte-indexed encodings differ only in `np`, `pp` and `find`.
macro_rules! byte_indexed_router {
    ($(impl[$($gen:tt)*] for $ty:ty;)*) => {$(
        impl<'a, $($gen)*> RouterOps<'a> for $ty {
            #[inline(always)]
            fn prefix(&self) -> &'a [u8] {
                <$ty>::prefix(self)
            }
            #[inline(always)]
            fn term(&self) -> SmartAddress {
                self.base.term_value
            }
            #[inline(always)]
            fn first(&self) -> i32 {
                self.np(0)
            }
            #[inline(always)]
            fn valid(&self, c: i32) -> bool {
                (0..256).contains(&c)
            }
            #[inline(always)]
            fn next(&self, c: i32) -> i32 {
                self.np(c + 1)
            }
            #[inline(always)]
            fn last(&self) -> i32 {
                self.pp(255)
            }
            #[inline(always)]
            fn prev(&self, c: i32) -> i32 {
                self.pp(c - 1)
            }
            #[inline(always)]
            fn cell(&self, c: i32) -> u32 {
                c as u32
            }
            #[inline(always)]
            fn branch(&self, c: i32) -> SmartAddress {
                if c < 0 {
                    return SmartAddress::NULL;
                }
                self.find(c as u32)
            }
            #[inline(always)]
            fn lower(&self, byte: u8) -> i32 {
                self.np(byte as i32)
            }
        }
    )*};
}
byte_indexed_router! {
    impl[] for BitsetC1<'a>;
    impl[const SEG_SHIFT: u32, const WORDS: usize] for BitsetRN<'a, SEG_SHIFT, WORDS>;
    impl[] for FullRadix<'a>;
}

/// A router node of any encoding.
#[derive(Clone, Copy)]
pub enum Router<'a> {
    Setlist(SetlistU8<'a>),
    C1(BitsetC1<'a>),
    R2(BitsetR2<'a>),
    R4(BitsetR4<'a>),
    Full(FullRadix<'a>),
}

/// Evaluates `$body` with `$n` bound to the node of whichever encoding `$router`
/// is: the one switch on the node type of a hop.
#[macro_export]
macro_rules! with_router {
    ($router:expr, |$n:ident| $body:expr) => {
        match $router {
            $crate::radix_nodes::Router::Setlist($n) => $body,
            $crate::radix_nodes::Router::C1($n) => $body,
            $crate::radix_nodes::Router::R2($n) => $body,
            $crate::radix_nodes::Router::R4($n) => $body,
            $crate::radix_nodes::Router::Full($n) => $body,
        }
    };
}

/// The same interface on the enum, for code that makes one call per node (the
/// cursor's steps between pages, the tree walk).
impl<'a> RouterOps<'a> for Router<'a> {
    #[inline]
    fn prefix(&self) -> &'a [u8] {
        with_router!(self, |n| n.prefix())
    }
    #[inline]
    fn term(&self) -> SmartAddress {
        with_router!(self, |n| n.term())
    }
    #[inline]
    fn first(&self) -> i32 {
        with_router!(self, |n| n.first())
    }
    #[inline]
    fn valid(&self, c: i32) -> bool {
        with_router!(self, |n| n.valid(c))
    }
    #[inline]
    fn next(&self, c: i32) -> i32 {
        with_router!(self, |n| n.next(c))
    }
    #[inline]
    fn last(&self) -> i32 {
        with_router!(self, |n| n.last())
    }
    #[inline]
    fn prev(&self, c: i32) -> i32 {
        with_router!(self, |n| n.prev(c))
    }
    #[inline]
    fn cell(&self, c: i32) -> u32 {
        with_router!(self, |n| n.cell(c))
    }
    #[inline]
    fn branch(&self, c: i32) -> SmartAddress {
        with_router!(self, |n| n.branch(c))
    }
    #[inline]
    fn lower(&self, byte: u8) -> i32 {
        with_router!(self, |n| n.lower(byte))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(node: &mut [u8], term: u32, prefix_len: u16) {
        node[23..27].copy_from_slice(&term.to_le_bytes());
        node[27..29].copy_from_slice(&prefix_len.to_le_bytes());
    }

    #[test]
    fn setlist_layout() {
        let mut n = vec![0u8; 256];
        base(&mut n, 77, 3);
        n[29..31].copy_from_slice(&3u16.to_le_bytes());
        n[31..34].copy_from_slice(b"abc");
        n[34..37].copy_from_slice(&[10, 20, 200]);
        for (i, a) in [1000u32, 2000, 3000].iter().enumerate() {
            let at = 31 + 97 - (i + 1) * 4;
            n[at..at + 4].copy_from_slice(&a.to_le_bytes());
        }
        let s = SetlistU8::new(&n).unwrap();
        assert_eq!(s.prefix(), b"abc");
        assert_eq!(s.stems(), &[10, 20, 200]);
        assert_eq!(s.branch_at(0).raw, 1000);
        assert_eq!(s.branch_at(2).raw, 3000);
        assert!(s.branch_at(3).is_null());
        assert_eq!(s.lower_bound_index(0), 0);
        assert_eq!(s.lower_bound_index(20), 1);
        assert_eq!(s.lower_bound_index(21), 2);
        assert_eq!(s.lower_bound_index(255), 3);
        let r = Router::Setlist(s);
        assert_eq!(r.term().raw, 77);
        assert_eq!((r.lower(20), r.cell(1), r.branch(1).raw), (1, 20, 2000));
        assert_eq!((r.lower(21), r.cell(2)), (2, 200));
        assert_eq!((r.first(), r.last(), r.prev(0)), (0, 2, -1));
        assert!(!r.valid(3) && r.branch(-1).is_null());
        // a stem count that does not fit the cacheline is refused
        n[29..31].copy_from_slice(&19u16.to_le_bytes());
        assert!(SetlistU8::new(&n).is_none());
        assert!(SetlistU8::new(&n[..127]).is_none());
    }

    #[test]
    fn c1_window() {
        for width in [32u32, 64, 128] {
            let mut n = vec![0u8; 128];
            base(&mut n, u32::MAX, 0);
            let window = 100u8;
            n[29] = window;
            let present = [0u32, 3, width - 1];
            for &d in &present {
                n[30 + (d / 8) as usize] |= 1 << (d % 8);
            }
            for (i, _) in present.iter().enumerate() {
                let at = 30 + width as usize / 8 + i * 4;
                n[at..at + 4].copy_from_slice(&(500 + i as u32).to_le_bytes());
            }
            let c = BitsetC1::new(&n, width).unwrap();
            assert_eq!(c.count(), 3);
            assert_eq!(c.find(100).raw, 500);
            assert_eq!(c.find(103).raw, 501);
            assert_eq!(c.find(100 + width - 1).raw, 502);
            assert!(c.find(99).is_null() && c.find(101).is_null());
            assert!(c.find(100 + width).is_null());
            assert_eq!(c.np(0), 100);
            assert_eq!(c.np(101), 103);
            assert_eq!(c.np(104), (100 + width - 1) as i32);
            assert_eq!(c.np((100 + width) as i32), 256);
            assert_eq!(c.pp(255), (100 + width - 1) as i32);
            assert_eq!(c.pp(102), 100);
            assert_eq!(c.pp(99), -1);
            assert_eq!(c.pp(-1), -1);
        }
    }

    #[test]
    fn bitset_and_full() {
        let mut n = vec![0u8; 640];
        base(&mut n, u32::MAX, 0);
        // r4: bytes 5 and 60 in segment 0, 200 in segment 3 (200 = 3*64 + 8)
        let seg0 = 128;
        n[seg0..seg0 + 8].copy_from_slice(&((1u64 << 5) | (1u64 << 60)).to_le_bytes());
        n[seg0 + 8] = 2;
        n[seg0 + 10..seg0 + 14].copy_from_slice(&11u32.to_le_bytes());
        n[seg0 + 14..seg0 + 18].copy_from_slice(&22u32.to_le_bytes());
        let seg3 = 128 + 3 * 128;
        n[seg3..seg3 + 8].copy_from_slice(&(1u64 << 8).to_le_bytes());
        n[seg3 + 8] = 1;
        n[seg3 + 10..seg3 + 14].copy_from_slice(&33u32.to_le_bytes());
        let r = BitsetR4::new(&n).unwrap();
        assert_eq!(r.find(5).raw, 11);
        assert_eq!(r.find(60).raw, 22);
        assert_eq!(r.find(200).raw, 33);
        assert!(r.find(6).is_null());
        assert_eq!((r.np(0), r.np(6), r.np(61), r.np(201)), (5, 60, 200, 256));
        assert_eq!((r.pp(255), r.pp(199), r.pp(59), r.pp(4)), (200, 60, 5, -1));
        assert!(BitsetR4::new(&n[..639]).is_none());

        // r2: byte 130 = segment 1, bit 2; 127 = segment 0, bit 127
        let mut n = vec![0u8; 384];
        base(&mut n, u32::MAX, 0);
        n[128 + 8..128 + 16].copy_from_slice(&(1u64 << 63).to_le_bytes());
        n[128 + 16] = 1;
        n[128 + 18..128 + 22].copy_from_slice(&7u32.to_le_bytes());
        n[256..256 + 8].copy_from_slice(&(1u64 << 2).to_le_bytes());
        n[256 + 16] = 1;
        n[256 + 18..256 + 22].copy_from_slice(&8u32.to_le_bytes());
        let r = BitsetR2::new(&n).unwrap();
        assert_eq!((r.find(127).raw, r.find(130).raw), (7, 8));
        assert_eq!(
            (r.np(0), r.np(128), r.pp(129), r.pp(126)),
            (127, 130, 127, -1)
        );

        let mut n = vec![0xFFu8; 1152];
        base(&mut n, u32::MAX, 0);
        n[128 + 4 * 9..128 + 4 * 9 + 4].copy_from_slice(&99u32.to_le_bytes());
        let f = FullRadix::new(&n).unwrap();
        assert_eq!(f.find(9).raw, 99);
        assert_eq!((f.np(0), f.np(10), f.pp(255), f.pp(8)), (9, 256, 9, -1));
    }
}
