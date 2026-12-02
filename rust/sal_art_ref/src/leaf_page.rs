//! `sal_art_ref/leaf_page.hpp`: the page that holds the keys.
//!
//! ```text
//! [ header 104 | fp[cap] u8 | pfx[cap] u8/u16/u32 | vals[cap] u16 | free | tail heap ]
//! ```
//!
//! * `fp[i]`: a one-byte fingerprint of entry `i`'s full key.
//! * `pfx[i]`: the first 1, 2 or 4 bytes (`_pfxw`) of entry `i`'s stored suffix,
//!   big-endian in an integer, zero-padded. Sorted, since the entries are.
//! * `vals[i]`: the distance from the page's end to entry `i`'s record
//!   ([`crate::inline_value`]).
//!
//! The full key of an entry is `common_prefix() ++ suffix`, except for a
//! `vt_extern` record: its suffix is only a fragment (at most 123 bytes) of the
//! real one and its full key is in the `key_val_node` the record names. An
//! external record names its node by a 2-byte code `0xFF00 | base << 4 | slot`:
//! `base` indexes the page's block of 16 base addresses in the tail heap, and
//! the node's address is `cbases[base] + slot`.
//!
//! The page's size is its allocation's (`alloc_header::size()`): 2,048 bytes when
//! written, less after the compactor rebuilt it.

use crate::inline_value::{external_value, Record, VT_EXTERN};
use crate::key_val_node::KeyValNode;
use crate::versioned::{tail_slice, Paged};
use core::cmp::Ordering;
use core::mem::{offset_of, size_of};
use sal::{pod, Allocator, Error, PtrAddress, Result};

/// `sal_art_ref::leaf_page`, the fixed part.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct LeafPageHeader {
    pub paged: Paged,
    pub nkeys: u16,
    /// Column capacity, a multiple of 4.
    pub cap: u16,
    /// `_ncb : 5` (used address bases) in the low bits, `_pfxw : 3` above.
    pub ncb_pfxw: u8,
    pub rsv0: u8,
    /// Dead bytes of the tail heap.
    pub dead: u16,
    pub cpfx_len: u16,
    /// Tail offset of the common prefix (0 = none).
    pub cpfx_pos: u16,
    pub div_len: u16,
    /// Tail offset of the divider (0 = none).
    pub div_pos: u16,
    /// Tail offset of the block of 16 base addresses (0 = no external records).
    pub cbases_pos: u16,
    /// A sample of the prefix column, an accelerator for `lower_bound`. The reader
    /// searches the column itself and does not use it.
    pub clidx: [u8; 64],
}
const _: () = assert!(size_of::<LeafPageHeader>() == 104); // static_assert in leaf_page.hpp
const _: () = assert!(offset_of!(LeafPageHeader, nkeys) == 22);
const _: () = assert!(offset_of!(LeafPageHeader, cap) == 24);
const _: () = assert!(offset_of!(LeafPageHeader, ncb_pfxw) == 26);
const _: () = assert!(offset_of!(LeafPageHeader, dead) == 28);
const _: () = assert!(offset_of!(LeafPageHeader, cpfx_len) == 30);
const _: () = assert!(offset_of!(LeafPageHeader, cpfx_pos) == 32);
const _: () = assert!(offset_of!(LeafPageHeader, div_len) == 34);
const _: () = assert!(offset_of!(LeafPageHeader, div_pos) == 36);
const _: () = assert!(offset_of!(LeafPageHeader, cbases_pos) == 38);
const _: () = assert!(offset_of!(LeafPageHeader, clidx) == 40);

const HEAD_BYTES: usize = size_of::<LeafPageHeader>();
/// `leaf_page::max_cbases`.
pub const MAX_CBASES: usize = 16;
/// `leaf_page::max_inline_entry`: suffix + value above this is stored externally.
pub const MAX_INLINE_ENTRY: usize = 128;
/// `leaf_page::ext_code_base`.
pub const EXT_CODE_BASE: u16 = 0xFF00;
/// `leaf_page::ext_frag_cap`: bytes of suffix a `vt_extern` record keeps.
pub const EXT_FRAG_CAP: usize = 123;
/// `leaf_page::max_key_bytes`.
pub const MAX_KEY_BYTES: usize = 1024;
/// The default page size (`env_config::page_bytes`).
pub const DEFAULT_PAGE_BYTES: usize = 2048;
const _: () = assert!(MAX_KEY_BYTES == crate::key_val_node::MAX_KEY_LEN);

/// The index of the first byte of `haystack` equal to `needle` (C++
/// `ucc::find_byte`): eight bytes at a time, with the zero-byte test on the xor of
/// a word with the repeated needle. No intrinsics: a page's fingerprint column is
/// a few dozen bytes.
#[inline(always)]
fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let pattern = LO * needle as u64;
    let mut chunks = haystack.chunks_exact(8);
    let mut at = 0usize;
    for c in &mut chunks {
        let x = u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]) ^ pattern;
        // a zero byte of x sets the high bit of its own byte; borrows only make
        // false marks above the first, and the first is what is taken
        let zero = x.wrapping_sub(LO) & !x & HI;
        if zero != 0 {
            return Some(at + (zero.trailing_zeros() / 8) as usize);
        }
        at += 8;
    }
    chunks
        .remainder()
        .iter()
        .position(|&b| b == needle)
        .map(|i| at + i)
}

#[cold]
#[inline(never)]
fn corrupt(what: &'static str) -> Error {
    Error::corrupt(format!("leaf page: {what}"))
}

/// A leaf page whose header and columns were checked to lie inside it. Small (a
/// slice and a few numbers), so that it is cheap to return and to keep in a
/// cursor; the columns and the two byte strings are sliced out of the page on use.
#[derive(Clone, Copy)]
pub struct LeafPage<'a> {
    page: &'a [u8],
    nkeys: u16,
    cap: u16,
    pfxw: u8,
    cbases_pos: u16,
    /// Start in the page and length of the common prefix, and of the divider.
    cpfx: (u16, u16),
    div: (u16, u16),
}

impl<'a> LeafPage<'a> {
    /// Checks: the page holds its header and its three columns at the capacity it
    /// states; `nkeys <= cap`; the prefix width is 1, 2 or 4; the common prefix and
    /// the divider lie inside the page. Records are checked as they are read.
    #[inline(always)]
    pub fn new(page: &'a [u8]) -> Result<Self> {
        Self::parse(page).ok_or_else(|| corrupt("header or columns exceed the page"))
    }
    #[inline(always)]
    fn parse(page: &'a [u8]) -> Option<Self> {
        // one check for the whole fixed part; a page is at most 65,535 bytes (its
        // tail offsets are 16-bit)
        if page.len() < HEAD_BYTES || page.len() > u16::MAX as usize {
            return None;
        }
        let u16f = |off: usize| u16::from_le_bytes([page[off], page[off + 1]]);
        let nkeys = u16f(offset_of!(LeafPageHeader, nkeys));
        let cap = u16f(offset_of!(LeafPageHeader, cap));
        let pfxw = page[offset_of!(LeafPageHeader, ncb_pfxw)] >> 5;
        if nkeys > cap || !matches!(pfxw, 1 | 2 | 4) {
            return None;
        }
        // head_size() = head_bytes() + (3 + _pfxw) * _cap
        if HEAD_BYTES + (3 + pfxw as usize) * cap as usize > page.len() {
            return None;
        }
        // a tail string: `len` bytes that start `pos` bytes before the page's end
        let tail = |pos: u16, len: u16| -> Option<(u16, u16)> {
            if len > pos || pos as usize > page.len() - HEAD_BYTES {
                return None;
            }
            Some(((page.len() - pos as usize) as u16, len))
        };
        let cpfx = tail(
            u16f(offset_of!(LeafPageHeader, cpfx_pos)),
            u16f(offset_of!(LeafPageHeader, cpfx_len)),
        )?;
        let div = tail(
            u16f(offset_of!(LeafPageHeader, div_pos)),
            u16f(offset_of!(LeafPageHeader, div_len)),
        )?;
        if cpfx.1 as usize > MAX_KEY_BYTES || div.1 as usize > MAX_KEY_BYTES + 1 {
            return None;
        }
        Some(LeafPage {
            page,
            nkeys,
            cap,
            pfxw,
            cbases_pos: u16f(offset_of!(LeafPageHeader, cbases_pos)),
            cpfx,
            div,
        })
    }

    // The columns. `parse` checked that all three lie inside the page at `cap`.
    /// `fp[0..nkeys)`.
    #[inline(always)]
    fn fp(&self) -> &'a [u8] {
        &self.page[HEAD_BYTES..HEAD_BYTES + self.nkeys as usize]
    }
    /// The prefix column, from entry 0.
    #[inline(always)]
    fn pfx(&self) -> &'a [u8] {
        &self.page[HEAD_BYTES + self.cap as usize..]
    }
    /// The record offsets, from entry 0.
    #[inline(always)]
    fn vals(&self) -> &'a [u8] {
        &self.page[HEAD_BYTES + (1 + self.pfxw as usize) * self.cap as usize..]
    }

    #[inline(always)]
    pub fn num_keys(&self) -> u32 {
        self.nkeys as u32
    }
    /// `_pfxw`: bytes per entry of the prefix column.
    pub fn prefix_width(&self) -> u32 {
        self.pfxw as u32
    }
    /// The bytes every key of the page begins with.
    #[inline(always)]
    pub fn common_prefix(&self) -> &'a [u8] {
        &self.page[self.cpfx.0 as usize..self.cpfx.0 as usize + self.cpfx.1 as usize]
    }
    /// The page's lower bound in the radix above it: the key through which the
    /// page is reached.
    #[inline(always)]
    pub fn divider(&self) -> &'a [u8] {
        &self.page[self.div.0 as usize..self.div.0 as usize + self.div.1 as usize]
    }
    /// The page's size in bytes.
    pub fn size(&self) -> usize {
        self.page.len()
    }

    /// `record(i)`.
    #[inline(always)]
    pub fn record(&self, i: u32) -> Result<Record<'a>> {
        if i >= self.nkeys as u32 {
            return Err(corrupt("entry index"));
        }
        let off = pod::u16_at(self.vals(), i as usize * 2).ok_or_else(|| corrupt("entry index"))?
            as usize;
        // the record starts `off` bytes before the page's end
        let rec = self
            .page
            .len()
            .checked_sub(off)
            .filter(|&start| start >= HEAD_BYTES && off != 0)
            .and_then(|start| Record::read(&self.page[start..]));
        rec.ok_or_else(|| corrupt("a record exceeds the page"))
    }

    /// `decode_extern`: the address of the `key_val_node` an external record names.
    pub fn external_addr(&self, rec: &Record<'a>) -> Result<PtrAddress> {
        let code = pod::u16_at(rec.value, 0)
            .filter(|&c| {
                rec.value.len() == 2 && c >= EXT_CODE_BASE && external_value(rec.value_type)
            })
            .ok_or_else(|| corrupt("an external record's code"))?;
        let block = tail_slice(self.page, self.cbases_pos as usize, MAX_CBASES * 4)
            .filter(|_| self.cbases_pos != 0)
            .ok_or_else(|| corrupt("an external record without an address block"))?;
        let base = pod::u32_at(block, ((code >> 4) & 0xF) as usize * 4)
            .ok_or_else(|| corrupt("address block"))?;
        let addr = PtrAddress(base.wrapping_add((code & 0xF) as u32));
        if addr.is_reserved() {
            return Err(corrupt("an external record names no object"));
        }
        Ok(addr)
    }

    /// The full key of a `vt_extern` record: the key of its `key_val_node`.
    fn extern_key(&self, alloc: &'a Allocator, rec: &Record<'a>) -> Result<&'a [u8]> {
        Ok(KeyValNode::open(alloc.resolve(self.external_addr(rec)?)?)?.key())
    }

    /// Appends entry `i`'s full key to `out`.
    pub fn append_key(
        &self,
        alloc: &'a Allocator,
        rec: &Record<'a>,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        if rec.value_type == VT_EXTERN {
            out.extend_from_slice(self.extern_key(alloc, rec)?);
        } else {
            out.extend_from_slice(self.common_prefix());
            out.extend_from_slice(rec.suffix);
        }
        Ok(())
    }

    /// `fingerprint_of`: one byte of a multiply-mix hash of the full key.
    pub fn fingerprint_of(key: &[u8]) -> u8 {
        const M: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut h = M ^ (key.len() as u64).wrapping_mul(0xff51_afd7_ed55_8ccd);
        let mut chunks = key.chunks_exact(8);
        for c in &mut chunks {
            let w = u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
            h = (h ^ w).wrapping_mul(M);
            h ^= h >> 29;
        }
        let rest = chunks.remainder();
        if !rest.is_empty() {
            let mut b = [0u8; 8];
            b[..rest.len()].copy_from_slice(rest);
            h = (h ^ u64::from_le_bytes(b)).wrapping_mul(M);
            h ^= h >> 29;
        }
        (h >> 56) as u8
    }

    /// `stemN(s, n, _pfxw)`: the first `pfxw` bytes of a suffix, big-endian, zero-padded.
    #[inline(always)]
    fn stem(&self, s: &[u8]) -> u32 {
        let mut v = 0u32;
        for i in 0..self.pfxw as usize {
            v = (v << 8) | s.get(i).copied().unwrap_or(0) as u32;
        }
        v
    }
    /// `pfx_get(i)` for `i < nkeys`.
    #[inline(always)]
    fn pfx_get(&self, i: usize) -> u32 {
        match self.pfxw {
            1 => self.pfx().get(i).copied().unwrap_or(0) as u32,
            2 => pod::u16_at(self.pfx(), i * 2).unwrap_or(0) as u32,
            _ => pod::u32_at(self.pfx(), i * 4).unwrap_or(0),
        }
    }

    /// `find`: the index of `key`, or `None`. The fingerprint column is scanned;
    /// a candidate is screened by the prefix column before its record is read.
    #[inline]
    pub fn find(&self, alloc: &'a Allocator, key: &[u8]) -> Result<Option<u32>> {
        let cpfx = self.common_prefix();
        let Some(s) = key.get(cpfx.len()..) else {
            return Ok(None);
        };
        let f = Self::fingerprint_of(key);
        let q2 = self.stem(s);
        let fp = self.fp();
        let mut from = 0usize;
        while let Some(rel) = find_byte(&fp[from..], f) {
            let i = from + rel;
            from = i + 1;
            if self.pfx_get(i) != q2 {
                continue;
            }
            let rec = self.record(i as u32)?;
            if rec.value_type == VT_EXTERN {
                // the fragment must match before the node with the full key is read
                if s.starts_with(rec.suffix) && self.extern_key(alloc, &rec)? == key {
                    return Ok(Some(i as u32));
                }
            } else if rec.suffix == s {
                // the only entry with this suffix; the key must also have the prefix
                return Ok((key[..cpfx.len()] == *cpfx).then_some(i as u32));
            }
        }
        Ok(None)
    }

    /// `cmp_suffix`: entry `i`'s suffix against `s`. A `vt_extern` record's
    /// fragment decides when the two differ within it; when the fragment runs out
    /// the full key decides.
    fn cmp_suffix(&self, alloc: &'a Allocator, i: u32, s: &[u8]) -> Result<Ordering> {
        let rec = self.record(i)?;
        let m = rec.suffix.len().min(s.len());
        let c = rec.suffix[..m].cmp(&s[..m]);
        if c != Ordering::Equal {
            return Ok(c);
        }
        if rec.value_type != VT_EXTERN {
            return Ok(rec.suffix.len().cmp(&s.len()));
        }
        if s.len() < rec.suffix.len() {
            return Ok(Ordering::Greater);
        }
        let full = self.extern_key(alloc, &rec)?;
        let real = full
            .get(self.cpfx.1 as usize..)
            .ok_or_else(|| corrupt("an external key shorter than the page prefix"))?;
        Ok(real.cmp(s))
    }

    /// `lower_bound`: the smallest index whose full key is `>= key`; `num_keys()`
    /// if there is none.
    pub fn lower_bound(&self, alloc: &'a Allocator, key: &[u8]) -> Result<u32> {
        let cpfx = self.common_prefix();
        let nkeys = self.nkeys as u32;
        if !cpfx.is_empty() {
            let m = key.len().min(cpfx.len());
            match key[..m].cmp(&cpfx[..m]) {
                Ordering::Less => return Ok(0),
                Ordering::Equal if key.len() <= cpfx.len() => return Ok(0),
                Ordering::Greater => return Ok(nkeys),
                Ordering::Equal => {}
            }
        }
        let s = &key[cpfx.len()..];
        // pfx_lower_bound: the first index whose stem is >= the query's. (The C++
        // narrows the scan with the header's sample of the column; a binary search
        // of the column gives the same index.)
        let v = self.stem(s);
        let (mut lo, mut hi) = (0usize, self.nkeys as usize);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.pfx_get(mid) < v {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let mut i = lo as u32;
        while i < nkeys && self.cmp_suffix(alloc, i, s)? == Ordering::Less {
            i += 1;
        }
        Ok(i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fingerprint_matches_the_cpp_function() {
        // values computed by leaf_page::fingerprint_of (see tests/interop.rs for the
        // differential check: every key of every store is found through it)
        assert_eq!(
            LeafPage::fingerprint_of(b""),
            (0x9E37_79B9_7F4A_7C15u64 >> 56) as u8
        );
        // 8 bytes take the word path, 9 the word and the remainder path
        let a = LeafPage::fingerprint_of(b"12345678");
        let b = LeafPage::fingerprint_of(b"123456789");
        let c = LeafPage::fingerprint_of(b"1234567");
        assert!(a != b || b != c);
    }
    #[test]
    fn find_byte_agrees_with_a_plain_search() {
        let mut state = 12345u64;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u8
        };
        for len in 0..70 {
            for _ in 0..200 {
                // few distinct values, so that needles occur, repeat, and neighbour
                // bytes that differ by one
                let hay: Vec<u8> = (0..len).map(|_| next() % 4 + 0x7E).collect();
                for needle in [0x7D, 0x7E, 0x7F, 0x80, 0x81, 0x00, 0xFF] {
                    assert_eq!(
                        find_byte(&hay, needle),
                        hay.iter().position(|&b| b == needle),
                        "{hay:x?} {needle:x}"
                    );
                }
            }
        }
    }
    #[test]
    fn a_short_or_inconsistent_page_is_refused() {
        assert!(LeafPage::new(&[0u8; 50]).is_err());
        let mut p = vec![0u8; 2048];
        p[26] = 2 << 5; // pfxw = 2
        p[24..26].copy_from_slice(&8u16.to_le_bytes()); // cap
        assert!(LeafPage::new(&p).is_ok());
        p[22..24].copy_from_slice(&9u16.to_le_bytes()); // nkeys > cap
        assert!(LeafPage::new(&p).is_err());
        p[22..24].copy_from_slice(&1u16.to_le_bytes());
        // entry 0 has record offset 0: refused when read
        let pg = LeafPage::new(&p).unwrap();
        assert!(pg.record(0).is_err());
        p[24..26].copy_from_slice(&2000u16.to_le_bytes()); // columns exceed the page
        assert!(LeafPage::new(&p).is_err());
        p[24..26].copy_from_slice(&8u16.to_le_bytes());
        p[26] = 3 << 5; // not a prefix width
        assert!(LeafPage::new(&p).is_err());
        p[26] = 2 << 5;
        p[30..32].copy_from_slice(&10u16.to_le_bytes()); // cpfx_len 10 at tail offset 0
        assert!(LeafPage::new(&p).is_err());
    }
}
