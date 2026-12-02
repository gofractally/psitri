//! `sal_art_ref/radix_nodes.hpp`, `radix_c1.hpp`, `radix_bitset.hpp`,
//! `radix_full.hpp`, the write half: building router nodes of every encoding, and
//! the rules by which a router changes encoding as it gains and loses branches
//! (`radix_engine.hpp`: `grow_and_set`, `try_upgrade`, `try_upgrade_c1`,
//! `maybe_downgrade`).
//!
//! # How this differs from the C++ in method (not in format)
//!
//! The C++ changes a node with one small in-place operation per encoding
//! (`set_branch`, `remove_branch`, `reprefix`) and builds a wider or narrower node
//! by replaying those. Here a router is decoded into a [`RouterImage`] (prefix,
//! term value, branches in byte order), the image is changed, and the image is
//! encoded again, into the same node when the encoding stays and into a new one
//! when it changes. What is written is the layout the C++ reads and goes on
//! writing; which encoding is chosen follows the C++'s rules.
//!
//! Every slot of a router of the page model is the address of an object: this
//! writer never puts an inline value into a router's tail heap, and it refuses
//! ([`decode`]) a router that has one.
//!
//! # Share counters
//!
//! The dense encodings (`bitset_r2`, `bitset_r4`, `full_radix`) have, in C++, a
//! counter per range of 16 branches that says how many versions of the node share
//! that range's children ([`crate::radix_node::RangeCtrs`]). A node written here
//! has none (`region == no_region`): it owns each child directly, which the C++
//! supports everywhere ("un-countered" nodes: `clone`, `destroy`, the recovery
//! walk all fall back to one reference per child).

use crate::radix_node::{range_of, RANGE_COUNT};
use crate::radix_nodes::{
    c1_cap, BitsetC1, BitsetR2, BitsetR4, FullRadix, RouterOps, SetlistU8, BITSET_R2_SIZE,
    BITSET_R4_SIZE, BRANCH_OFFSET, FULL_RADIX_SIZE, LARGE_PREFIX_CAPACITY, SETLIST_VAR_CAPACITY,
};
use crate::radix_type_ids::{self, RadixKind};
use crate::smart_address::SmartAddress;
use sal::{Error, HeaderType, PtrAddress, Result};

/// `sal_art_ref::radix_node_headroom`: tail bytes a node is allocated beyond its
/// fixed part.
const HEADROOM: usize = crate::radix_node::RADIX_NODE_HEADROOM as usize;
/// `radix_tree::tail_reserve`: the tail bytes `make_node` sets aside.
const TAIL_RESERVE: u16 = 16;
/// `radix_tree::divider_prefix_cap`: the longest prefix a router of the page model
/// carries, so that it can always be re-encoded as any wider tier.
pub const DIVIDER_PREFIX_CAP: usize = LARGE_PREFIX_CAPACITY;
/// `range_ctrs::no_region`.
const NO_REGION: u16 = 0xFFFF;
const CL: usize = sal::CACHELINE_SIZE as usize;

// maybe_downgrade's thresholds: a tier is left for a smaller one only when the
// count sits well below where the smaller one would grow again.
const DN_SETLIST: usize = 14;
const DN_R2: usize = 40;
const DN_R4: usize = 87;

/// The encoding of a router.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tier {
    Setlist,
    /// `bitset_c1_{32,64,128}`, by window width.
    C1(u32),
    R2,
    R4,
    Full,
}
impl Tier {
    pub fn of(kind: RadixKind) -> Option<Tier> {
        Some(match kind {
            RadixKind::SetlistU8 => Tier::Setlist,
            RadixKind::C1_32 => Tier::C1(32),
            RadixKind::C1_64 => Tier::C1(64),
            RadixKind::C1_128 => Tier::C1(128),
            RadixKind::BitsetR2 => Tier::R2,
            RadixKind::BitsetR4 => Tier::R4,
            RadixKind::Full => Tier::Full,
            _ => return None,
        })
    }
    pub fn header_type(self) -> HeaderType {
        match self {
            Tier::Setlist => radix_type_ids::SETLIST_U8,
            Tier::C1(32) => radix_type_ids::BITSET_C1_32,
            Tier::C1(64) => radix_type_ids::BITSET_C1_64,
            Tier::C1(_) => radix_type_ids::BITSET_C1_128,
            Tier::R2 => radix_type_ids::BITSET_R2,
            Tier::R4 => radix_type_ids::BITSET_R4,
            Tier::Full => radix_type_ids::FULL_RADIX,
        }
    }
    /// `sizeof(N)`.
    fn head_size(self) -> usize {
        match self {
            Tier::Setlist | Tier::C1(_) => CL,
            Tier::R2 => BITSET_R2_SIZE,
            Tier::R4 => BITSET_R4_SIZE,
            Tier::Full => FULL_RADIX_SIZE,
        }
    }
    /// `N::alloc_size(prefix)`: the fixed part and the headroom, to the grain.
    pub fn alloc_size(self) -> usize {
        (self.head_size() + HEADROOM).next_multiple_of(CL)
    }
    /// `radix_node_type` as the node records it (`_rtype`).
    fn rtype(self) -> u8 {
        match self {
            Tier::Setlist => 2,          // setlist_u8
            Tier::C1(_) | Tier::R4 => 8, // bitset64
            Tier::R2 => 7,               // bitset128
            Tier::Full => 9,             // full256
        }
    }
    fn is_dense(self) -> bool {
        matches!(self, Tier::R2 | Tier::R4 | Tier::Full)
    }
}

/// A router as values: what [`decode`] reads and [`encode`] writes.
#[derive(Clone, Debug)]
pub struct RouterImage {
    pub tier: Tier,
    pub prefix: Vec<u8>,
    /// Where a key that ends at this node leads; null if nowhere.
    pub term: PtrAddress,
    /// The branches, by byte, ascending.
    pub branches: Vec<(u8, PtrAddress)>,
    /// `bitset_c1`: the first byte of the window.
    pub c1_base: u8,
    /// A dense node of the C++ with share counters: the counter of each range.
    pub counters: Option<[PtrAddress; RANGE_COUNT]>,
}

impl RouterImage {
    /// A new `setlist_u8` (`make_node<setlist_u8>(prefix)`).
    pub fn setlist(prefix: &[u8]) -> RouterImage {
        debug_assert!(prefix.len() <= DIVIDER_PREFIX_CAP);
        RouterImage {
            tier: Tier::Setlist,
            prefix: prefix.to_vec(),
            term: sal::NULL_PTR_ADDRESS,
            branches: Vec::new(),
            c1_base: 0,
            counters: None,
        }
    }
    /// `find(b)`.
    pub fn find(&self, b: u8) -> Option<PtrAddress> {
        self.branches
            .binary_search_by_key(&b, |e| e.0)
            .ok()
            .map(|i| self.branches[i].1)
    }
    /// Sets (adds or replaces) the branch of `b`.
    pub fn set(&mut self, b: u8, child: PtrAddress) {
        match self.branches.binary_search_by_key(&b, |e| e.0) {
            Ok(i) => self.branches[i].1 = child,
            Err(i) => self.branches.insert(i, (b, child)),
        }
    }
    /// Removes the branch of `b`.
    pub fn remove(&mut self, b: u8) {
        if let Ok(i) = self.branches.binary_search_by_key(&b, |e| e.0) {
            self.branches.remove(i);
        }
    }
    /// The children as (slot, address): the term value is slot `None`.
    pub fn slots(&self) -> impl Iterator<Item = (Option<u8>, PtrAddress)> + '_ {
        (!self.term.is_null())
            .then_some((None, self.term))
            .into_iter()
            .chain(self.branches.iter().map(|&(b, c)| (Some(b), c)))
    }
    /// The child in `slot`.
    pub fn slot(&self, slot: Option<u8>) -> Option<PtrAddress> {
        match slot {
            None => (!self.term.is_null()).then_some(self.term),
            Some(b) => self.find(b),
        }
    }
    /// Addresses near which a new child's control block is best placed
    /// (`branch_hint`): the siblings.
    pub fn hint(&self) -> Vec<PtrAddress> {
        self.branches.iter().map(|e| e.1).take(32).collect()
    }
    fn fits(&self, tier: Tier, c1_base: u8) -> bool {
        fits(tier, self.prefix.len(), &self.branches, c1_base)
    }

    /// The encoding of this image after a branch was added to a node that was
    /// `self.tier` (`set_branch` in place, else `grow_and_set`'s chain): the same
    /// tier while it has room; from a setlist the narrowest one-cacheline window
    /// that fits, else `bitset_r2`, `bitset_r4`, `full_radix`; from a window or
    /// `bitset_r2`, `bitset_r4` then `full_radix`.
    pub fn retier_after_insert(&mut self) -> Result<()> {
        if self.fits(self.tier, self.c1_base) {
            return Ok(());
        }
        if self.prefix.len() > DIVIDER_PREFIX_CAP {
            return Err(Error::Unsupported(format!(
                "a router with a prefix of {} bytes cannot be widened (more than {DIVIDER_PREFIX_CAP})",
                self.prefix.len()
            )));
        }
        let lo = self.branches.first().map_or(0, |e| e.0);
        let chain: &[Tier] = match self.tier {
            Tier::Setlist => &[
                Tier::C1(32),
                Tier::C1(64),
                Tier::C1(128),
                Tier::R2,
                Tier::R4,
                Tier::Full,
            ],
            Tier::C1(_) | Tier::R2 => &[Tier::R4, Tier::Full],
            Tier::R4 | Tier::Full => &[Tier::Full],
        };
        for &t in chain {
            if self.fits(t, lo) {
                self.tier = t;
                self.c1_base = lo;
                return Ok(());
            }
        }
        Err(Error::corrupt("a router's branches fit no encoding"))
    }
    /// The encoding after a branch was removed (`maybe_downgrade`): a setlist when
    /// 14 or fewer branches fit one, `bitset_r2` at 40 or fewer (from `bitset_r4`
    /// or `full_radix`), `bitset_r4` at 87 or fewer (from `full_radix`).
    pub fn retier_after_remove(&mut self) {
        let n = self.branches.len();
        if self.tier == Tier::Setlist {
            return;
        }
        if n <= DN_SETLIST && self.fits(Tier::Setlist, 0) {
            self.tier = Tier::Setlist;
        } else if matches!(self.tier, Tier::Full | Tier::R4) && n <= DN_R2 && self.fits(Tier::R2, 0)
        {
            self.tier = Tier::R2;
        } else if self.tier == Tier::Full && n <= DN_R4 && self.fits(Tier::R4, 0) {
            self.tier = Tier::R4;
        }
    }
}

/// Whether `branches` under a prefix of `prefix_len` bytes fit a node of `tier`
/// (`room_for_one`, `can_set`).
pub fn fits(tier: Tier, prefix_len: usize, branches: &[(u8, PtrAddress)], c1_base: u8) -> bool {
    let n = branches.len();
    match tier {
        Tier::Setlist => prefix_len + n * 5 <= SETLIST_VAR_CAPACITY,
        Tier::C1(w) => {
            prefix_len == 0
                && n <= c1_cap(w as usize)
                && branches
                    .iter()
                    .all(|e| (e.0 as u32).wrapping_sub(c1_base as u32) < w && e.0 >= c1_base)
        }
        Tier::R2 | Tier::R4 => {
            let (shift, cap) = if tier == Tier::R2 { (7, 27) } else { (6, 29) };
            let mut count = [0usize; 4];
            for e in branches {
                count[(e.0 >> shift) as usize] += 1;
            }
            prefix_len <= LARGE_PREFIX_CAPACITY && count.iter().all(|&c| c <= cap)
        }
        Tier::Full => prefix_len <= LARGE_PREFIX_CAPACITY,
    }
}

/// The per-range share counters of a dense node, if it has them
/// (`large_radix::rc_has_ctrs`, `rc_ctr`).
pub fn range_counters(kind: RadixKind, node: &[u8]) -> Option<[PtrAddress; RANGE_COUNT]> {
    if !Tier::of(kind)?.is_dense() {
        return None;
    }
    let region = sal::pod::u16_at(node, 29)?;
    if region == NO_REGION {
        return None;
    }
    let mut out = [sal::NULL_PTR_ADDRESS; RANGE_COUNT];
    for (r, c) in out.iter_mut().enumerate() {
        let off = sal::pod::u16_at(node, 31 + 2 * r)?;
        *c = PtrAddress(((region as u32) << 16) | off as u32);
    }
    Some(out)
}

fn child_of(sa: SmartAddress) -> Result<PtrAddress> {
    if sa.is_pointer() {
        Ok(sa.as_pointer())
    } else {
        Err(Error::Unsupported(
            "a router slot holds an inline value (the byte-radix layout that predates leaf pages)"
                .into(),
        ))
    }
}

fn image_of<'a, R: RouterOps<'a>>(tier: Tier, r: &R) -> Result<RouterImage> {
    let term = r.term();
    let mut branches = Vec::new();
    let mut c = r.first();
    while r.valid(c) {
        branches.push((r.cell(c) as u8, child_of(r.branch(c))?));
        c = r.next(c);
    }
    Ok(RouterImage {
        tier,
        prefix: r.prefix().to_vec(),
        term: if term.is_null() {
            sal::NULL_PTR_ADDRESS
        } else {
            child_of(term)?
        },
        branches,
        c1_base: 0,
        counters: None,
    })
}

/// Reads the router `node` of kind `kind`.
pub fn decode(kind: RadixKind, node: &[u8]) -> Result<RouterImage> {
    let short = || Error::corrupt("a router node is smaller than its layout");
    let tier = Tier::of(kind).ok_or_else(|| {
        Error::Unsupported(format!("a {kind:?} node is not a router of the page model"))
    })?;
    let mut image = match tier {
        Tier::Setlist => image_of(tier, &SetlistU8::new(node).ok_or_else(short)?)?,
        Tier::C1(w) => {
            let n = BitsetC1::new(node, w).ok_or_else(short)?;
            let mut image = image_of(tier, &n)?;
            image.c1_base = n.window_base() as u8;
            image
        }
        Tier::R2 => image_of(tier, &BitsetR2::new(node).ok_or_else(short)?)?,
        Tier::R4 => image_of(tier, &BitsetR4::new(node).ok_or_else(short)?)?,
        Tier::Full => image_of(tier, &FullRadix::new(node).ok_or_else(short)?)?,
    };
    image.counters = range_counters(kind, node);
    Ok(image)
}

fn put32(dst: &mut [u8], at: usize, v: u32) {
    dst[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

/// Writes `image` into `dst`, an allocation of at least
/// `image.tier.alloc_size()` bytes whose `alloc_header` is in place: everything
/// behind the header, as the node's constructor, `make_node` and one
/// `set_branch` per branch leave it. A dense node gets no share counters.
pub fn encode(image: &RouterImage, dst: &mut [u8]) {
    let tier = image.tier;
    assert!(dst.len() >= tier.alloc_size() && image.fits(tier, image.c1_base));
    dst[16..].fill(0);
    // versioned / paged / radix_base
    put32(dst, 16, u32::MAX); // _version_history: none
    dst[20..22].copy_from_slice(&TAIL_RESERVE.to_le_bytes()); // heap_alloc_pos
    dst[22] = tier.rtype();
    put32(dst, 23, image.term.0); // null is the null smart_address
    dst[27..29].copy_from_slice(&(image.prefix.len() as u16).to_le_bytes()); // _seg_presence 0
    let n = image.branches.len();
    match tier {
        Tier::Setlist => {
            dst[29..31].copy_from_slice(&(n as u16).to_le_bytes());
            let var = 31;
            let pl = image.prefix.len();
            dst[var..var + pl].copy_from_slice(&image.prefix);
            for (i, &(b, c)) in image.branches.iter().enumerate() {
                dst[var + pl + i] = b;
                put32(dst, var + SETLIST_VAR_CAPACITY - (i + 1) * 4, c.0);
            }
        }
        Tier::C1(w) => {
            dst[29] = image.c1_base;
            let mask_at = 30;
            let branches_at = mask_at + w as usize / 8;
            for (i, &(b, c)) in image.branches.iter().enumerate() {
                let d = (b - image.c1_base) as usize;
                dst[mask_at + d / 8] |= 1 << (d % 8);
                put32(dst, branches_at + i * 4, c.0);
            }
        }
        Tier::R2 | Tier::R4 | Tier::Full => {
            dst[29..31].copy_from_slice(&NO_REGION.to_le_bytes());
            dst[63..63 + image.prefix.len()].copy_from_slice(&image.prefix);
            if tier == Tier::Full {
                dst[BRANCH_OFFSET..FULL_RADIX_SIZE].fill(0xFF);
                for &(b, c) in &image.branches {
                    put32(dst, BRANCH_OFFSET + 4 * b as usize, c.0);
                }
            } else {
                let (shift, present_bytes) = if tier == Tier::R2 { (7, 16) } else { (6, 8) };
                let mask = (1usize << shift) - 1;
                let mut in_seg = [0usize; 4];
                for &(b, c) in &image.branches {
                    let s = (b >> shift) as usize;
                    let seg = BRANCH_OFFSET + s * CL;
                    let lb = b as usize & mask;
                    dst[seg + lb / 8] |= 1 << (lb % 8);
                    put32(dst, seg + present_bytes + 2 + in_seg[s] * 4, c.0);
                    in_seg[s] += 1;
                    dst[seg + present_bytes] = in_seg[s] as u8; // _naddr
                }
            }
        }
    }
}

/// Where the slot of branch `b` lies in `node`, if the node has that branch.
fn slot_offset(tier: Tier, node: &[u8], b: u8) -> Option<usize> {
    match tier {
        Tier::Setlist => {
            let n = SetlistU8::new(node)?;
            let i = n.stems().iter().position(|&s| s == b)?;
            Some(31 + SETLIST_VAR_CAPACITY - (i + 1) * 4)
        }
        Tier::C1(w) => {
            let base = node[29];
            let d = (b as u32).wrapping_sub(base as u32);
            if b < base || d >= w {
                return None;
            }
            let mut m = [0u8; 16];
            m[..w as usize / 8].copy_from_slice(&node[30..30 + w as usize / 8]);
            let mask = u128::from_le_bytes(m);
            if (mask >> d) & 1 == 0 {
                return None;
            }
            let rank = (mask & ((1u128 << d) - 1)).count_ones() as usize;
            Some(30 + w as usize / 8 + rank * 4)
        }
        Tier::R2 | Tier::R4 => {
            let (shift, present_bytes) = if tier == Tier::R2 {
                (7usize, 16usize)
            } else {
                (6, 8)
            };
            let seg = BRANCH_OFFSET + (b as usize >> shift) * CL;
            let lb = b as usize & ((1 << shift) - 1);
            let present = node.get(seg..seg + present_bytes)?;
            if present[lb / 8] >> (lb % 8) & 1 == 0 {
                return None;
            }
            let mut rank = 0usize;
            for (i, &byte) in present.iter().enumerate() {
                if i < lb / 8 {
                    rank += byte.count_ones() as usize;
                } else if i == lb / 8 {
                    rank += (byte & ((1u8 << (lb % 8)) - 1)).count_ones() as usize;
                }
            }
            Some(seg + present_bytes + 2 + rank * 4)
        }
        Tier::Full => {
            let at = BRANCH_OFFSET + 4 * b as usize;
            (sal::pod::u32_at(node, at)? != u32::MAX).then_some(at)
        }
    }
}

/// Points an existing slot of `node` (the term value, or the branch of a byte the
/// node has) at `child`, in place. False when the node has no such slot.
pub fn repoint(kind: RadixKind, node: &mut [u8], slot: Option<u8>, child: PtrAddress) -> bool {
    let Some(tier) = Tier::of(kind) else {
        return false;
    };
    if node.len() < tier.head_size() {
        return false;
    }
    let at = match slot {
        None => 23,
        Some(b) => match slot_offset(tier, node, b) {
            Some(at) => at,
            None => return false,
        },
    };
    put32(node, at, child.0);
    true
}

/// `for_each_child`: the term value and every branch.
pub fn for_each_child(image: &RouterImage, mut f: impl FnMut(PtrAddress)) {
    for (_, c) in image.slots() {
        f(c);
    }
}
/// The branches of range `r` (`range_of(byte) == r`).
pub fn for_each_in_range(image: &RouterImage, r: usize, mut f: impl FnMut(PtrAddress)) {
    for &(b, c) in &image.branches {
        if range_of(b) == r {
            f(c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::radix_type_ids::kind_of;

    fn node(image: &RouterImage) -> Vec<u8> {
        let mut bytes = vec![0xA5u8; image.tier.alloc_size()];
        bytes[..16].fill(0);
        encode(image, &mut bytes);
        bytes
    }
    fn round_trip(image: &RouterImage) {
        let bytes = node(image);
        let kind = kind_of(image.tier.header_type()).unwrap();
        let back = decode(kind, &bytes).unwrap();
        assert_eq!(back.tier, image.tier);
        assert_eq!(back.prefix, image.prefix);
        assert_eq!(back.term, image.term);
        assert_eq!(back.branches, image.branches);
        assert!(back.counters.is_none());
        // every slot can be repointed where it is
        let mut bytes = bytes;
        for &(b, c) in &image.branches {
            assert!(repoint(
                kind,
                &mut bytes,
                Some(b),
                PtrAddress(c.0 + 1_000_000)
            ));
        }
        assert!(repoint(kind, &mut bytes, None, PtrAddress(77)));
        let moved = decode(kind, &bytes).unwrap();
        assert_eq!(moved.term, PtrAddress(77));
        for (a, b) in moved.branches.iter().zip(&image.branches) {
            assert_eq!((a.0, a.1 .0), (b.0, b.1 .0 + 1_000_000));
        }
        let absent = (0..=255u8).find(|b| image.find(*b).is_none());
        if let Some(b) = absent {
            assert!(!repoint(kind, &mut bytes, Some(b), PtrAddress(1)));
        }
    }

    #[test]
    fn every_tier_round_trips_and_grows_by_the_rules() {
        // adjacent bytes: setlist until 19, then the 32-wide window, then wider
        let mut image = RouterImage::setlist(b"");
        image.term = PtrAddress(5);
        let mut seen = Vec::new();
        for i in 0..=255u8 {
            image.set(i, PtrAddress(1000 + i as u32));
            image.retier_after_insert().unwrap();
            if seen.last() != Some(&image.tier) {
                seen.push(image.tier);
            }
            round_trip(&image);
        }
        assert_eq!(seen, [Tier::Setlist, Tier::C1(32), Tier::R4, Tier::Full]);
        // and back down as branches go (in a scattered order, so that what is
        // left stays spread over the segments)
        let mut down = Vec::new();
        for i in 0..=255u8 {
            image.remove(i.wrapping_mul(37));
            image.retier_after_remove();
            if down.last() != Some(&image.tier) {
                down.push(image.tier);
            }
            round_trip(&image);
        }
        assert_eq!(down, [Tier::Full, Tier::R4, Tier::R2, Tier::Setlist]);

        // spread bytes: no window fits 20 of them, so bitset_r2
        let mut image = RouterImage::setlist(b"prefix");
        for i in 0..40u8 {
            image.set(i.wrapping_mul(6), PtrAddress(i as u32));
            image.retier_after_insert().unwrap();
            round_trip(&image);
        }
        assert_eq!(image.tier, Tier::R2);
        // a window of 64 and one of 128
        for (stride, tier) in [(3u8, Tier::C1(64)), (6, Tier::C1(128))] {
            let mut image = RouterImage::setlist(b"");
            for i in 0..20u8 {
                image.set(10 + i * stride, PtrAddress(i as u32));
                image.retier_after_insert().unwrap();
            }
            assert_eq!(image.tier, tier);
            round_trip(&image);
            // a byte outside the window does not fit: bitset_r4
            image.set(255, PtrAddress(9));
            image.retier_after_insert().unwrap();
            assert_eq!(image.tier, Tier::R4);
            round_trip(&image);
        }
        // a prefix does not go into a window node
        let mut image = RouterImage::setlist(&[7u8; 65]);
        for i in 0..7u8 {
            image.set(i, PtrAddress(i as u32));
            image.retier_after_insert().unwrap();
            round_trip(&image);
        }
        assert_eq!(image.tier, Tier::R2);
    }
}
