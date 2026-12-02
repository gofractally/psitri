//! `sal_art_ref/leaf_page.hpp`, the write half: building pages, changing them in
//! place, and planning splits. [`crate::leaf_page`] is the read half.
//!
//! Every function here works on the bytes of one page (`&[u8]` to read,
//! `&mut [u8]` to build or change) and is a transcription of the C++ member of the
//! same name; the comments say where a name differs. A page the C++ built and a
//! page built here are the same bytes for the same sequence of operations, and the
//! C++ applies its in-place operations to verbatim copies of pages built here, so
//! the layout rules (capacity a multiple of 4, the prefix-width rule, the
//! cacheline index, the 16-slot address block, the dead-byte count) are kept
//! exactly.
//!
//! The functions index the page with checked slices: a page that is not what the
//! format says makes them panic, not read or write outside the page. The engine
//! validates a page ([`crate::leaf_page::LeafPage::new`]) before it hands it here.
//!
//! Not here: `compact_size` / `compact_to` (the compactor's rebuild) and the typed
//! value hooks (`fire_typed_retain` / `fire_typed_release`): a typed value is
//! copied and dropped as the bytes it is.

use crate::inline_value::{external_value, inline_payload, VT_EXTERN, VT_EXTERN_VAL, VT_SUBTREE};
use core::cmp::Ordering;
use sal::PtrAddress;

/// `leaf_page::head_bytes()`.
pub const HEAD: usize = 104;
/// `leaf_page::page_bytes()`: the size a page is allocated with. The C++ takes it
/// from `HEART_PAGE_BYTES` (default 2,048); this port writes the default only.
pub const PAGE_BYTES: usize = crate::leaf_page::DEFAULT_PAGE_BYTES;
pub const MAX_CBASES: usize = crate::leaf_page::MAX_CBASES;
pub const MAX_INLINE_ENTRY: usize = crate::leaf_page::MAX_INLINE_ENTRY;
pub const EXT_CODE_BASE: u16 = crate::leaf_page::EXT_CODE_BASE;
/// `leaf_page::max_suffix_len`.
pub const MAX_SUFFIX_LEN: usize = 255;
pub const EXT_FRAG_CAP: usize = crate::leaf_page::EXT_FRAG_CAP;
pub const MAX_KEY_BYTES: usize = crate::leaf_page::MAX_KEY_BYTES;
/// `sizeof(split_pos::div)`: a divider never exceeds a key of the greatest length
/// plus one byte.
pub const DIV_MAX: usize = 1056;

// header field offsets (leaf_page.rs asserts them against the struct)
const O_VERSION_HISTORY: usize = 16;
const O_HEAP: usize = 20;
const O_NKEYS: usize = 22;
const O_CAP: usize = 24;
const O_NCB_PFXW: usize = 26;
const O_RSV0: usize = 27;
const O_DEAD: usize = 28;
const O_CPFX_LEN: usize = 30;
const O_CPFX_POS: usize = 32;
const O_DIV_LEN: usize = 34;
const O_DIV_POS: usize = 36;
const O_CBASES_POS: usize = 38;
const O_CLIDX: usize = 40;

#[cold]
#[inline(never)]
fn page_fault(what: &str, detail: usize) -> ! {
    // C++ leaf_page::page_fault aborts: the callers decide fit beforehand, so
    // arriving here means one of them is wrong.
    panic!("sal_art_ref leaf_page: {what} ({detail})");
}

#[inline(always)]
fn r16(p: &[u8], o: usize) -> usize {
    u16::from_le_bytes([p[o], p[o + 1]]) as usize
}
#[inline(always)]
fn w16(p: &mut [u8], o: usize, v: usize) {
    debug_assert!(v <= u16::MAX as usize);
    p[o..o + 2].copy_from_slice(&(v as u16).to_le_bytes());
}
#[inline(always)]
fn r32(p: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([p[o], p[o + 1], p[o + 2], p[o + 3]])
}
#[inline(always)]
fn w32(p: &mut [u8], o: usize, v: u32) {
    p[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

/// The full key of the `key_val_node` at an address: what a compare needs when an
/// external record's fragment runs out (C++ `kv_resolver`).
pub trait KeyResolver {
    fn full_key(&self, addr: PtrAddress) -> &[u8];
}
/// For pages that can hold no external record with a key of its own.
pub struct NoResolver;
impl KeyResolver for NoResolver {
    fn full_key(&self, _: PtrAddress) -> &[u8] {
        page_fault("extern-fragment compare needs a kv_resolver", 0)
    }
}

/// `leaf_page::insert_op`.
#[derive(Clone, Copy)]
pub struct InsertOp<'a> {
    /// The full key.
    pub key: &'a [u8],
    /// The inline payload (`vt_bytes`, `vt_typed`) or a subtree's 4-byte root.
    pub value: &'a [u8],
    pub vtype: u8,
    /// The `key_val_node` of an external record.
    pub ext: PtrAddress,
}
/// `leaf_page::update_op`: a new value for the entry at `index`.
#[derive(Clone, Copy)]
pub struct UpdateOp<'a> {
    pub index: usize,
    pub value: &'a [u8],
    pub vtype: u8,
    pub ext: PtrAddress,
}

// ── accessors on the bytes of a page ───────────────────────────────────────────

#[inline(always)]
pub fn num_keys(p: &[u8]) -> usize {
    r16(p, O_NKEYS)
}
#[inline(always)]
pub fn capacity(p: &[u8]) -> usize {
    r16(p, O_CAP)
}
#[inline(always)]
pub fn num_cbases(p: &[u8]) -> usize {
    (p[O_NCB_PFXW] & 31) as usize
}
#[inline(always)]
pub fn prefix_width(p: &[u8]) -> usize {
    (p[O_NCB_PFXW] >> 5) as usize
}
#[inline(always)]
fn dead(p: &[u8]) -> usize {
    r16(p, O_DEAD)
}
#[inline(always)]
fn cpfx_len(p: &[u8]) -> usize {
    r16(p, O_CPFX_LEN)
}
#[inline(always)]
fn div_len(p: &[u8]) -> usize {
    r16(p, O_DIV_LEN)
}
#[inline(always)]
fn cbases_pos(p: &[u8]) -> usize {
    r16(p, O_CBASES_POS)
}
/// `paged::tail_used()`.
#[inline(always)]
pub fn tail_used(p: &[u8]) -> usize {
    r16(p, O_HEAP)
}
#[inline(always)]
fn head_size(p: &[u8]) -> usize {
    HEAD + (3 + prefix_width(p)) * capacity(p)
}
/// `free_bytes(cols_end())`: what lies between the columns and the tail heap.
#[inline(always)]
fn free_bytes(p: &[u8]) -> usize {
    (p.len() - tail_used(p)).saturating_sub(head_size(p))
}
#[inline(always)]
fn live_tail(p: &[u8]) -> usize {
    tail_used(p) - dead(p)
}
/// `common_prefix()`.
#[inline(always)]
pub fn common_prefix(p: &[u8]) -> &[u8] {
    let at = p.len() - r16(p, O_CPFX_POS);
    &p[at..at + cpfx_len(p)]
}
/// `divider()`.
#[inline(always)]
pub fn divider(p: &[u8]) -> &[u8] {
    let at = p.len() - r16(p, O_DIV_POS);
    &p[at..at + div_len(p)]
}
#[inline(always)]
fn fp_at(p: &[u8], i: usize) -> u8 {
    p[HEAD + i]
}
#[inline(always)]
fn pfx_get(p: &[u8], i: usize) -> u32 {
    let o = HEAD + capacity(p);
    match prefix_width(p) {
        1 => p[o + i] as u32,
        2 => r16(p, o + 2 * i) as u32,
        _ => r32(p, o + 4 * i),
    }
}
fn pfx_set(p: &mut [u8], i: usize, v: u32) {
    let o = HEAD + capacity(p);
    match prefix_width(p) {
        1 => p[o + i] = v as u8,
        2 => w16(p, o + 2 * i, (v & 0xFFFF) as usize),
        _ => w32(p, o + 4 * i, v),
    }
}
#[inline(always)]
fn vals_off(p: &[u8]) -> usize {
    HEAD + (1 + prefix_width(p)) * capacity(p)
}
#[inline(always)]
fn val(p: &[u8], i: usize) -> usize {
    r16(p, vals_off(p) + 2 * i)
}

/// A record of a page: where it starts and its three header bytes.
#[derive(Clone, Copy)]
pub struct Rec {
    at: usize,
    pub suffix_len: usize,
    pub value_len: usize,
    pub value_type: u8,
}
impl Rec {
    #[inline(always)]
    pub fn suffix<'a>(&self, p: &'a [u8]) -> &'a [u8] {
        &p[self.at + 3..self.at + 3 + self.suffix_len]
    }
    #[inline(always)]
    pub fn value<'a>(&self, p: &'a [u8]) -> &'a [u8] {
        let s = self.at + 3 + self.suffix_len;
        &p[s..s + self.value_len]
    }
    #[inline(always)]
    fn byte_size(&self) -> usize {
        3 + self.suffix_len + self.value_len
    }
    pub fn is_subtree(&self) -> bool {
        self.value_type == VT_SUBTREE
    }
    /// `inline_value::subtree_root`.
    pub fn subtree_root(&self, p: &[u8]) -> PtrAddress {
        PtrAddress(r32(p, self.at + 3 + self.suffix_len))
    }
}
/// `record(i)`.
#[inline(always)]
pub fn record(p: &[u8], i: usize) -> Rec {
    debug_assert!(i < num_keys(p));
    let at = p.len() - val(p, i);
    Rec {
        at,
        suffix_len: p[at] as usize,
        value_len: p[at + 1] as usize,
        value_type: p[at + 2],
    }
}
/// `decode_extern`.
pub fn decode_extern(p: &[u8], rec: &Rec) -> PtrAddress {
    debug_assert!(external_value(rec.value_type) && rec.value_len == 2);
    let code = r16(p, rec.at + 3 + rec.suffix_len);
    let cb = p.len() - cbases_pos(p);
    PtrAddress(r32(p, cb + 4 * ((code >> 4) & 0xF)).wrapping_add((code & 0xF) as u32))
}
/// `external_addr(i)`.
pub fn external_addr(p: &[u8], i: usize) -> PtrAddress {
    decode_extern(p, &record(p, i))
}
pub fn is_external(p: &[u8], i: usize) -> bool {
    external_value(record(p, i).value_type)
}

/// `for_each_child`: the objects a page owns a reference to (external value
/// objects and the roots of nested trees).
pub fn for_each_child(p: &[u8], mut f: impl FnMut(PtrAddress)) {
    for i in 0..num_keys(p) {
        let rec = record(p, i);
        if external_value(rec.value_type) {
            f(decode_extern(p, &rec));
        } else if rec.is_subtree() {
            let root = rec.subtree_root(p);
            if !root.is_null() {
                f(root);
            }
        }
    }
}

/// `stemN`: the first `w` bytes of a suffix, big-endian, zero-padded.
#[inline(always)]
fn stem_n(s: &[u8], w: usize) -> u32 {
    let mut v = 0u32;
    for i in 0..w {
        v = (v << 8) | s.get(i).copied().unwrap_or(0) as u32;
    }
    v
}
#[inline(always)]
fn stem(p: &[u8], s: &[u8]) -> u32 {
    stem_n(s, prefix_width(p))
}
/// `pick_pfx_width`: an upper bound on the width a rebuild picks.
fn pick_pfx_width(min_suffix: usize) -> usize {
    if min_suffix >= 4 {
        4
    } else if min_suffix >= 2 {
        2
    } else {
        1
    }
}
/// `width_from`: the width a rebuild picks.
fn width_from(min_suffix: usize, max_u16_run: usize) -> usize {
    if min_suffix < 2 {
        1
    } else if min_suffix < 4 || max_u16_run <= 3 {
        2
    } else {
        4
    }
}
#[inline]
fn shared_prefix(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}
/// `round_cap`.
fn round_cap(n: usize) -> usize {
    n.max(8).next_multiple_of(4)
}
/// `payload_bytes`.
fn payload_bytes(vlen: usize, vtype: u8) -> usize {
    if external_value(vtype) {
        2
    } else {
        vlen
    }
}
/// `record_bytes(sn, ins)`.
fn record_bytes(sn: usize, ins: &InsertOp) -> usize {
    match ins.vtype {
        VT_EXTERN => 3 + sn.min(EXT_FRAG_CAP) + 2,
        VT_EXTERN_VAL => 3 + sn + 2,
        _ => 3 + sn + payload_bytes(ins.value.len(), ins.vtype),
    }
}
/// `meta_aliases`: the common prefix and the divider are stored once when one is
/// a prefix of the other.
fn meta_aliases(cp: &[u8], dv: &[u8]) -> bool {
    let m = cp.len().min(dv.len());
    !cp.is_empty() && !dv.is_empty() && cp[..m] == dv[..m]
}
fn meta_bytes(cp: &[u8], dv: &[u8]) -> usize {
    if meta_aliases(cp, dv) {
        cp.len().max(dv.len())
    } else {
        cp.len() + dv.len()
    }
}
/// `meta_live()`: tail bytes the page spends on its prefix and divider.
fn meta_live(p: &[u8]) -> usize {
    let (cl, dl) = (cpfx_len(p), div_len(p));
    if cl != 0 && dl != 0 && r16(p, O_CPFX_POS) == r16(p, O_DIV_POS) {
        cl.max(dl)
    } else {
        cl + dl
    }
}

// ── search ─────────────────────────────────────────────────────────────────────

/// `fingerprint_of`.
pub fn fingerprint_of(key: &[u8]) -> u8 {
    crate::leaf_page::LeafPage::fingerprint_of(key)
}

/// `cmp_suffix`: entry `i`'s suffix against `s`.
fn cmp_suffix(p: &[u8], i: usize, s: &[u8], res: &dyn KeyResolver) -> Ordering {
    let rec = record(p, i);
    let frag = rec.suffix(p);
    let m = frag.len().min(s.len());
    let c = frag[..m].cmp(&s[..m]);
    if c != Ordering::Equal {
        return c;
    }
    if rec.value_type != VT_EXTERN {
        return frag.len().cmp(&s.len());
    }
    if s.len() < frag.len() {
        return Ordering::Greater;
    }
    let kk = res.full_key(decode_extern(p, &rec));
    kk.get(cpfx_len(p)..).unwrap_or(&[]).cmp(s)
}

/// `pfx_lower_bound`: the first index whose stem is `>= v`. (A binary search of
/// the column; the C++ narrows a SIMD scan with the header's sample. Same index.)
fn pfx_lower_bound(p: &[u8], v: u32) -> usize {
    let (mut lo, mut hi) = (0usize, num_keys(p));
    while lo < hi {
        let mid = (lo + hi) / 2;
        if pfx_get(p, mid) < v {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

/// `lower_bound`: the smallest index whose full key is `>= key`.
pub fn lower_bound(p: &[u8], key: &[u8], res: &dyn KeyResolver) -> usize {
    let cp = common_prefix(p);
    let n = num_keys(p);
    if !cp.is_empty() {
        let m = key.len().min(cp.len());
        match key[..m].cmp(&cp[..m]) {
            Ordering::Less => return 0,
            Ordering::Equal if key.len() <= cp.len() => return 0,
            Ordering::Greater => return n,
            Ordering::Equal => {}
        }
    }
    let s = &key[cp.len()..];
    let mut i = pfx_lower_bound(p, stem(p, s));
    while i < n && cmp_suffix(p, i, s, res) == Ordering::Less {
        i += 1;
    }
    i
}

/// `find`: the index of `key`, or `None`.
pub fn find(p: &[u8], key: &[u8], res: &dyn KeyResolver) -> Option<usize> {
    let cp = common_prefix(p);
    let s = key.get(cp.len()..)?;
    let f = fingerprint_of(key);
    let q2 = stem(p, s);
    for i in 0..num_keys(p) {
        if fp_at(p, i) != f || pfx_get(p, i) != q2 {
            continue;
        }
        let rec = record(p, i);
        if rec.value_type == VT_EXTERN {
            if s.starts_with(rec.suffix(p)) && res.full_key(decode_extern(p, &rec)) == key {
                return Some(i);
            }
        } else if rec.suffix(p) == s {
            return (key[..cp.len()] == *cp).then_some(i);
        }
    }
    None
}

/// `real_key`: entry `i`'s whole key.
pub fn real_key(p: &[u8], i: usize, res: &dyn KeyResolver, out: &mut Vec<u8>) {
    out.clear();
    let rec = record(p, i);
    if rec.value_type == VT_EXTERN {
        out.extend_from_slice(res.full_key(decode_extern(p, &rec)));
    } else {
        out.extend_from_slice(common_prefix(p));
        out.extend_from_slice(rec.suffix(p));
    }
}

// ── tail heap and columns ──────────────────────────────────────────────────────

/// `leaf_page::alloc_tail`: `n` more bytes of the tail heap; returns where they
/// start in the page.
fn alloc_tail(p: &mut [u8], n: usize) -> usize {
    let tu = tail_used(p);
    if head_size(p) + tu + n > p.len() {
        page_fault("content does not fit the page", n);
    }
    w16(p, O_HEAP, tu + n);
    p.len() - (tu + n)
}

fn cl_entries(p: &[u8]) -> usize {
    64 / prefix_width(p)
}
fn cl_stride(p: &[u8]) -> usize {
    let col_cls = (capacity(p) * prefix_width(p)).div_ceil(64);
    col_cls.div_ceil(cl_entries(p))
}
fn use_clidx(p: &[u8]) -> bool {
    num_keys(p) * prefix_width(p) > 128
}
/// `rebuild_clidx`: the header's sample of the prefix column.
fn rebuild_clidx(p: &mut [u8]) {
    p[O_CLIDX..O_CLIDX + 64].fill(0xFF);
    if !use_clidx(p) {
        return;
    }
    let block = cl_stride(p) * cl_entries(p);
    let nsamp = num_keys(p).div_ceil(block);
    let w = prefix_width(p);
    for j in 0..nsamp {
        let v = pfx_get(p, j * block);
        match w {
            1 => p[O_CLIDX + j] = v as u8,
            2 => w16(p, O_CLIDX + 2 * j, v as usize),
            _ => w32(p, O_CLIDX + 4 * j, v),
        }
    }
}

fn set_nkeys(p: &mut [u8], n: usize) {
    w16(p, O_NKEYS, n);
}
fn set_cap(p: &mut [u8], n: usize) {
    w16(p, O_CAP, n);
}
fn set_ncb_pfxw(p: &mut [u8], ncb: usize, w: usize) {
    p[O_NCB_PFXW] = (ncb as u8 & 31) | ((w as u8) << 5);
}
fn add_dead(p: &mut [u8], n: usize) {
    let d = dead(p) + n;
    w16(p, O_DEAD, d);
}

/// `encode_extern`: the 2-byte code of `addr`, adding its base to the page's
/// address block (which is made on the first external record).
fn encode_extern(p: &mut [u8], addr: PtrAddress) -> u16 {
    if cbases_pos(p) == 0 {
        let at = alloc_tail(p, 4 * MAX_CBASES);
        p[at..at + 4 * MAX_CBASES].fill(0xFF);
        let tu = tail_used(p);
        w16(p, O_CBASES_POS, tu);
    }
    let cb = p.len() - cbases_pos(p);
    let base = addr.0 & !0xF;
    let mut idx = (0..MAX_CBASES)
        .find(|&i| r32(p, cb + 4 * i) == base)
        .unwrap_or(MAX_CBASES);
    if idx == MAX_CBASES {
        let ncb = num_cbases(p);
        if ncb >= MAX_CBASES {
            page_fault("a 17th address base", ncb);
        }
        idx = ncb;
        w32(p, cb + 4 * ncb, base);
        let w = prefix_width(p);
        set_ncb_pfxw(p, ncb + 1, w);
    }
    EXT_CODE_BASE | ((idx as u16) << 4) | (addr.0 & 0xF) as u16
}

/// `write_payload`: the value bytes of a record at `at`.
fn write_payload(p: &mut [u8], at: usize, value: &[u8], vtype: u8, ext: PtrAddress) {
    if external_value(vtype) {
        let code = encode_extern(p, ext);
        p[at..at + 2].copy_from_slice(&code.to_le_bytes());
    } else {
        p[at..at + value.len()].copy_from_slice(value);
    }
}

/// `alloc_record`: a new record for `ins` with suffix `s`; returns its tail offset.
fn alloc_record(p: &mut [u8], s: &[u8], ins: &InsertOp) -> usize {
    let mut sn = s.len();
    if ins.vtype == VT_EXTERN && sn > EXT_FRAG_CAP {
        sn = EXT_FRAG_CAP;
    }
    if sn > MAX_SUFFIX_LEN {
        page_fault("suffix too long for a page record", sn);
    }
    let at = alloc_tail(p, record_bytes(sn, ins));
    // the record's offset, taken before write_payload may allocate the address block
    let off = tail_used(p);
    p[at] = sn as u8;
    p[at + 1] = payload_bytes(ins.value.len(), ins.vtype) as u8;
    p[at + 2] = ins.vtype;
    p[at + 3..at + 3 + sn].copy_from_slice(&s[..sn]);
    write_payload(p, at + 3 + sn, ins.value, ins.vtype, ins.ext);
    off
}

fn open_gap(p: &mut [u8], pos: usize) {
    let (n, w, cap) = (num_keys(p), prefix_width(p), capacity(p));
    debug_assert!(n < cap);
    p.copy_within(HEAD + pos..HEAD + n, HEAD + pos + 1);
    let po = HEAD + cap;
    p.copy_within(po + pos * w..po + n * w, po + (pos + 1) * w);
    let vo = HEAD + (1 + w) * cap;
    p.copy_within(vo + pos * 2..vo + n * 2, vo + (pos + 1) * 2);
}
fn close_gap(p: &mut [u8], pos: usize) {
    let (n, w, cap) = (num_keys(p), prefix_width(p), capacity(p));
    p.copy_within(HEAD + pos + 1..HEAD + n, HEAD + pos);
    let po = HEAD + cap;
    p.copy_within(po + (pos + 1) * w..po + n * w, po + pos * w);
    let vo = HEAD + (1 + w) * cap;
    p.copy_within(vo + (pos + 1) * 2..vo + n * 2, vo + pos * 2);
}
/// `grow_cap`: four more entries of column capacity, taken from the free middle.
fn grow_cap(p: &mut [u8]) {
    let (n, w, cap) = (num_keys(p), prefix_width(p), capacity(p));
    let nc = cap + 4;
    debug_assert!(HEAD + (3 + w) * nc <= p.len() - tail_used(p));
    p.copy_within(
        HEAD + (1 + w) * cap..HEAD + (1 + w) * cap + 2 * n,
        HEAD + (1 + w) * nc,
    );
    p.copy_within(HEAD + cap..HEAD + cap + w * n, HEAD + nc);
    set_cap(p, nc);
    rebuild_clidx(p);
}

/// `paged::init_page` after SAL wrote the object header: no version history, an
/// empty tail heap.
fn init_page(p: &mut [u8]) {
    w32(p, O_VERSION_HISTORY, u32::MAX);
    w16(p, O_HEAP, 0);
}
fn init_empty(p: &mut [u8]) {
    w16(p, O_HEAP, 0);
    set_nkeys(p, 0);
    set_cap(p, round_cap(0));
    set_ncb_pfxw(p, 0, 2);
    p[O_RSV0] = 0;
    w16(p, O_DEAD, 0);
    w16(p, O_CPFX_LEN, 0);
    w16(p, O_CPFX_POS, 0);
    w16(p, O_DIV_LEN, 0);
    w16(p, O_DIV_POS, 0);
    w16(p, O_CBASES_POS, 0);
    p[O_CLIDX..O_CLIDX + 64].fill(0xFF);
}

// ── construction ───────────────────────────────────────────────────────────────

/// `leaf_page(asize, seq)` and `leaf_page(asize, seq, empty_op)`: an empty page
/// reached through `div` (empty for the leftmost page).
pub fn build_empty(dst: &mut [u8], div: &[u8]) {
    init_page(dst);
    init_empty(dst);
    w16(dst, O_DIV_LEN, div.len());
    if !div.is_empty() {
        let at = alloc_tail(dst, div.len());
        dst[at..at + div.len()].copy_from_slice(div);
        let tu = tail_used(dst);
        w16(dst, O_DIV_POS, tu);
    }
}

/// `leaf_page(asize, seq, clone_op)`: a verbatim copy (`blit_head_tail`): the head
/// and the used tail, keeping the layout, the capacity and the dead bytes. `dst`
/// may be larger than `src`.
pub fn build_clone(dst: &mut [u8], src: &[u8]) {
    debug_assert!(dst.len() >= src.len());
    let hs = head_size(src);
    dst[16..hs].copy_from_slice(&src[16..hs]);
    let tu = tail_used(src);
    let (dl, sl) = (dst.len(), src.len());
    dst[dl - tu..].copy_from_slice(&src[sl - tu..]);
    dst[0] = 0; // clear_checksum
    dst[1] = 0;
}

/// `leaf_page(asize, seq, clone_insert_op)`: a rebuild of `src` with `ins` added.
/// The common prefix shrinks to admit a key that leaves it.
pub fn build_clone_insert(dst: &mut [u8], src: &[u8], ins: &InsertOp, res: &dyn KeyResolver) {
    init_page(dst);
    let ncp = shared_prefix(ins.key, common_prefix(src));
    let div = divider(src).to_vec();
    init_from(
        dst,
        src,
        0,
        num_keys(src),
        ncp,
        &[],
        Some(ins),
        None,
        None,
        4,
        res,
        &div,
    );
}
/// `leaf_page(asize, seq, clone_update_op)`.
pub fn build_clone_update(dst: &mut [u8], src: &[u8], upd: &UpdateOp, res: &dyn KeyResolver) {
    init_page(dst);
    let div = divider(src).to_vec();
    init_from(
        dst,
        src,
        0,
        num_keys(src),
        cpfx_len(src),
        &[],
        None,
        Some(upd),
        None,
        4,
        res,
        &div,
    );
}
/// `leaf_page(asize, seq, clone_remove_op)`.
pub fn build_clone_remove(dst: &mut [u8], src: &[u8], index: usize, res: &dyn KeyResolver) {
    init_page(dst);
    let div = divider(src).to_vec();
    init_from(
        dst,
        src,
        0,
        num_keys(src),
        cpfx_len(src),
        &[],
        None,
        None,
        Some(index),
        4,
        res,
        &div,
    );
}
/// `leaf_page(asize, seq, split_op)`: entries `[lo, hi)` of `src` under common
/// prefix length `ncp` and divider `div`, as [`plan_split`] chose them.
#[allow(clippy::too_many_arguments)]
pub fn build_split(
    dst: &mut [u8],
    src: &[u8],
    lo: usize,
    hi: usize,
    ncp: usize,
    max_w: usize,
    div: &[u8],
    res: &dyn KeyResolver,
) {
    init_page(dst);
    assert!(lo < hi && hi <= num_keys(src));
    if ncp < cpfx_len(src) || ncp > natural_cpfx(src, lo, hi) {
        page_fault("split with a common prefix the half does not have", ncp);
    }
    let extra = record(src, lo).suffix(src)[..ncp - cpfx_len(src)].to_vec();
    init_from(
        dst, src, lo, hi, ncp, &extra, None, None, None, max_w, res, div,
    );
}
/// `leaf_page(asize, seq, redivide_op)`: the same entries under another divider.
pub fn build_redivide(dst: &mut [u8], src: &[u8], div: &[u8]) {
    init_page(dst);
    init_from(
        dst,
        src,
        0,
        num_keys(src),
        cpfx_len(src),
        &[],
        None,
        None,
        None,
        prefix_width(src),
        &NoResolver,
        div,
    );
}

std::thread_local! {
    /// The page [`compact_size`] last rebuilt on this thread, and which bytes it
    /// was rebuilt from (their address and length), so that the [`compact_to`]
    /// that follows for the same page does not rebuild it again. The compactor
    /// asks for the size and then for the copy, of one object at a time.
    static COMPACTED: core::cell::RefCell<(usize, usize, Vec<u8>)> =
        const { core::cell::RefCell::new((0, 0, Vec::new())) };
}

/// The page `src` rebuilt as the compactor leaves it (`compact_to`), into `image`
/// (made `src`'s size, where the rebuild always fits: a rebuild of the same
/// content never needs more than the page it came from): the same entries,
/// common prefix and divider, without dead tail bytes and unused address bases,
/// with column capacity for exactly its entries and a prefix width no wider than
/// it had. False for bytes that are not a page.
fn compact_image(src: &[u8], image: &mut Vec<u8>) -> bool {
    // only a page whose structure checks out is rebuilt; anything else is copied
    if crate::leaf_page::LeafPage::new(src).is_err() {
        return false;
    }
    image.clear();
    image.resize(src.len(), 0);
    image[..16].copy_from_slice(&src[..16]);
    // (compaction never changes the common prefix, so record fragments copy
    // verbatim and no other object is read: no resolver)
    let mut div = [0u8; DIV_MAX];
    let d = divider(src);
    div[..d.len()].copy_from_slice(d);
    build_redivide(image, src, &div[..d.len()]);
    true
}
/// `leaf_page::compact_size()`: the bytes the compactor's copy of the page needs,
/// a multiple of the allocation grain, never more than the page has. `None` for
/// bytes that are not a page this code would rebuild (they are copied as they are).
///
/// The C++ predicts the size from the page's counts; here the page is rebuilt and
/// measured, so that the size and [`compact_to`] cannot disagree.
pub fn compact_size(src: &[u8]) -> Option<u32> {
    COMPACTED.with(|cell| {
        let mut cached = cell.borrow_mut();
        cached.0 = 0; // (nothing is remembered if the rebuild stops half way)
        if !compact_image(src, &mut cached.2) {
            return None;
        }
        let need = (head_size(&cached.2) + tail_used(&cached.2)).next_multiple_of(128);
        (cached.0, cached.1) = (src.as_ptr() as usize, src.len());
        Some(need.min(src.len()) as u32)
    })
}
/// `leaf_page::compact_to(dst)`: writes the rebuilt page into `dst`, whose length
/// is [`compact_size`] and whose first 16 bytes (its `alloc_header`) are kept.
/// False, with `dst` untouched, when `src` is not a page this code rebuilds or the
/// rebuild does not fit `dst`.
pub fn compact_to(src: &[u8], dst: &mut [u8]) -> bool {
    COMPACTED.with(|cell| {
        let mut cached = cell.borrow_mut();
        // The image of these very bytes, if `compact_size` has just made it. (The
        // bytes of an object the compactor is copying do not change: an address
        // and a length name the same content. Used once, so that the image of an
        // object cannot be taken for another's that later lies at the address.)
        let fresh = (cached.0, cached.1) == (src.as_ptr() as usize, src.len());
        cached.0 = 0;
        if !fresh && !compact_image(src, &mut cached.2) {
            return false;
        }
        let image = &cached.2;
        let (hs, tu) = (head_size(image), tail_used(image));
        if hs + tu > dst.len() || dst.len() > image.len() {
            return false;
        }
        // blit_head_tail: the head, and the used tail at the end (tail offsets are
        // relative to the end of the page, so they hold in a page of another size)
        dst[16..hs].copy_from_slice(&image[16..hs]);
        let (dl, il) = (dst.len(), image.len());
        dst[hs..dl - tu].fill(0);
        dst[dl - tu..].copy_from_slice(&image[il - tu..]);
        true
    })
}

/// `init_from`: the one rebuild. Copies entries `[lo, hi)` of `src` under a common
/// prefix of length `ncp` (`extra` = the bytes appended to `src`'s when it grows;
/// shorter than `src`'s means the suffixes re-expand), with at most one insert,
/// one update or one removal. Dead tail bytes and unused address bases do not
/// survive.
#[allow(clippy::too_many_arguments)]
fn init_from(
    dst: &mut [u8],
    src: &[u8],
    lo: usize,
    hi: usize,
    ncp: usize,
    extra: &[u8],
    ins: Option<&InsertOp>,
    upd: Option<&UpdateOp>,
    drop: Option<usize>,
    max_w: usize,
    res: &dyn KeyResolver,
    div: &[u8],
) {
    init_empty(dst);
    let vh = r32(src, O_VERSION_HISTORY);
    w32(dst, O_VERSION_HISTORY, vh);
    let cnt = (hi - lo) + ins.is_some() as usize - drop.is_some() as usize;
    set_cap(dst, round_cap(cnt));
    let src_cl = cpfx_len(src);
    let src_cp = common_prefix(src);
    // > 0: the suffixes re-expand by that many bytes; < 0: they are stripped
    let prepend = src_cl as isize - ncp as isize;

    // the prefix width: 1 when a short suffix forces it, 4 only when the 2-byte
    // stems of the transformed suffixes leave long equal runs, else 2
    {
        let tstem = |rec: &Rec| -> u32 {
            let mut b = [0u8; 2];
            let mut got = 0usize;
            let sfx = rec.suffix(src);
            if prepend > 0 {
                let pre = &src_cp[ncp..];
                while got < 2 && got < prepend as usize {
                    b[got] = pre[got];
                    got += 1;
                }
                let mut j = 0;
                while got < 2 && j < sfx.len() {
                    b[got] = sfx[j];
                    got += 1;
                    j += 1;
                }
            } else {
                let strip = (-prepend) as usize;
                let rest = sfx.get(strip..).unwrap_or(&[]);
                while got < 2 && got < rest.len() {
                    b[got] = rest[got];
                    got += 1;
                }
            }
            stem_n(&b[..got], 2)
        };
        let (mut min_sfx, mut run, mut max_run, mut prev) = (usize::MAX, 1usize, 0usize, 0u32);
        let mut have_prev = false;
        for si in lo..hi {
            if Some(si) == drop {
                continue;
            }
            let rec = record(src, si);
            let sl = (rec.suffix_len as isize + prepend).max(0) as usize;
            min_sfx = min_sfx.min(sl);
            let s2 = tstem(&rec);
            if have_prev && s2 == prev {
                run += 1;
                max_run = max_run.max(run);
            } else {
                run = 1;
            }
            prev = s2;
            have_prev = true;
        }
        if let Some(ins) = ins {
            min_sfx = min_sfx.min(ins.key.len() - ncp);
        }
        let w = width_from(if min_sfx == usize::MAX { 2 } else { min_sfx }, max_run).min(max_w);
        set_ncb_pfxw(dst, 0, w);
    }
    if HEAD + (3 + prefix_width(dst)) * capacity(dst) > dst.len() {
        page_fault("columns do not fit the page", cnt);
    }
    if ncp > DIV_MAX || div.len() > DIV_MAX {
        page_fault("prefix or divider longer than a key", ncp);
    }

    // the new common prefix: src's, truncated or extended
    let mut cp = [0u8; DIV_MAX];
    {
        let keep = ncp.min(src_cl);
        cp[..keep].copy_from_slice(&src_cp[..keep]);
        if ncp > src_cl {
            assert!(extra.len() == ncp - src_cl);
            cp[keep..ncp].copy_from_slice(extra);
        }
    }
    let cp = &cp[..ncp];
    w16(dst, O_CPFX_LEN, ncp);
    w16(dst, O_DIV_LEN, div.len());
    if meta_aliases(cp, div) {
        let longer = if div.len() > ncp { div } else { cp };
        let at = alloc_tail(dst, longer.len());
        dst[at..at + longer.len()].copy_from_slice(longer);
        let tu = tail_used(dst);
        w16(dst, O_CPFX_POS, tu);
        w16(dst, O_DIV_POS, tu);
    } else {
        if ncp != 0 {
            let at = alloc_tail(dst, ncp);
            dst[at..at + ncp].copy_from_slice(cp);
            let tu = tail_used(dst);
            w16(dst, O_CPFX_POS, tu);
        }
        if !div.is_empty() {
            let at = alloc_tail(dst, div.len());
            dst[at..at + div.len()].copy_from_slice(div);
            let tu = tail_used(dst);
            w16(dst, O_DIV_POS, tu);
        }
    }

    let mut w = 0usize;
    // the insert's place, in src's index space
    let ipos = match ins {
        Some(ins) => {
            debug_assert!(find(src, ins.key, res).is_none());
            lower_bound(src, ins.key, res).clamp(lo, hi)
        }
        None => hi,
    };
    for si in lo..hi {
        if let (Some(ins), true) = (ins, si == ipos) {
            emit_insert(dst, ins, w);
            w += 1;
        }
        if Some(si) == drop {
            continue;
        }
        // emit_src
        let rec = record(src, si);
        let this_upd = upd.filter(|u| u.index == si);
        let mut sn = (rec.suffix_len as isize + prepend).max(0) as usize;
        let is_ext = match this_upd {
            Some(u) => u.vtype == VT_EXTERN,
            None => rec.value_type == VT_EXTERN,
        };
        // An external record's fragment is always the most the page keeps of the
        // real suffix in the current prefix space; when the space changes it is
        // taken again from the full key.
        let mut ext_src: Option<&[u8]> = None;
        if is_ext {
            if prepend != 0 && rec.value_type == VT_EXTERN {
                let kk = res.full_key(decode_extern(src, &rec));
                let real = kk.get(ncp..).unwrap_or(&[]);
                sn = real.len();
                ext_src = Some(real);
            }
            sn = sn.min(EXT_FRAG_CAP);
        }
        let pay = match this_upd {
            Some(u) => payload_bytes(u.value.len(), u.vtype),
            None => rec.value_len,
        };
        if sn > MAX_SUFFIX_LEN {
            page_fault("suffix too long for a page record", sn);
        }
        let at = alloc_tail(dst, 3 + sn + pay);
        let off = tail_used(dst); // before encode_extern may allocate the address block
        dst[at] = sn as u8;
        dst[at + 1] = pay as u8;
        let sfx = rec.suffix(src);
        if let Some(real) = ext_src {
            dst[at + 3..at + 3 + sn].copy_from_slice(&real[..sn]);
        } else if prepend > 0 {
            let a = (prepend as usize).min(sn);
            dst[at + 3..at + 3 + a].copy_from_slice(&src_cp[ncp..ncp + a]);
            if sn > a {
                dst[at + 3 + a..at + 3 + sn].copy_from_slice(&sfx[..sn - a]);
            }
        } else {
            let strip = (-prepend) as usize;
            dst[at + 3..at + 3 + sn].copy_from_slice(&sfx[strip..strip + sn]);
        }
        if let Some(u) = this_upd {
            dst[at + 2] = u.vtype;
            write_payload(dst, at + 3 + sn, u.value, u.vtype, u.ext);
        } else if external_value(rec.value_type) {
            dst[at + 2] = rec.value_type;
            let code = encode_extern(dst, decode_extern(src, &rec));
            dst[at + 3 + sn..at + 5 + sn].copy_from_slice(&code.to_le_bytes());
        } else {
            dst[at + 2] = rec.value_type;
            dst[at + 3 + sn..at + 3 + sn + pay].copy_from_slice(rec.value(src));
        }
        dst[HEAD + w] = fp_at(src, si); // a full key's fingerprint survives any refactoring
        let st = stem_n(&dst[at + 3..at + 3 + sn], prefix_width(dst));
        pfx_set(dst, w, st);
        let vo = vals_off(dst);
        w16(dst, vo + 2 * w, off);
        w += 1;
    }
    if let (Some(ins), true) = (ins, ipos == hi) {
        emit_insert(dst, ins, w);
        w += 1;
    }
    set_nkeys(dst, w);
    if w != cnt || head_size(dst) + tail_used(dst) > dst.len() {
        page_fault("rebuilt page is inconsistent", w);
    }
    rebuild_clidx(dst);
    dst[0] = 0; // clear_checksum
    dst[1] = 0;
}

/// `emit_insert`: `ins` as entry `w` of a page being rebuilt.
fn emit_insert(dst: &mut [u8], ins: &InsertOp, w: usize) {
    let cl = cpfx_len(dst);
    debug_assert!(ins.key.len() >= cl && ins.key[..cl] == *common_prefix(dst));
    let s = &ins.key[cl..];
    let off = alloc_record(dst, s, ins);
    let vo = vals_off(dst);
    w16(dst, vo + 2 * w, off);
    dst[HEAD + w] = fingerprint_of(ins.key);
    let st = stem(dst, s);
    pfx_set(dst, w, st);
}

// ── in-place mutation ──────────────────────────────────────────────────────────

/// `can_add_address`.
pub fn can_add_address(p: &[u8], addr: PtrAddress) -> bool {
    if cbases_pos(p) == 0 {
        return num_cbases(p) < MAX_CBASES;
    }
    let cb = p.len() - cbases_pos(p);
    let base = addr.0 & !0xF;
    (0..MAX_CBASES).any(|i| r32(p, cb + 4 * i) == base) || num_cbases(p) < MAX_CBASES
}

/// `can_apply(insert_op)`: whether `ins` (a key the page does not hold) can be
/// added in place. `any_address`: the answer for whatever address the external
/// record will have.
pub fn can_apply_insert(p: &[u8], ins: &InsertOp, any_address: bool) -> bool {
    let n = ins.key.len();
    let cp = common_prefix(p);
    if n < cp.len() || ins.key[..cp.len()] != *cp {
        return false; // leaves the common prefix: a rebuild
    }
    let sn = n - cp.len();
    if ins.vtype != VT_EXTERN && sn > MAX_SUFFIX_LEN {
        return false;
    }
    if inline_payload(ins.vtype) && sn + ins.value.len() > MAX_INLINE_ENTRY {
        return false;
    }
    let ext = external_value(ins.vtype);
    if ext
        && !(if any_address {
            num_cbases(p) < MAX_CBASES
        } else {
            can_add_address(p, ins.ext)
        })
    {
        return false;
    }
    let cb_need = if ext && cbases_pos(p) == 0 { 64 } else { 0 };
    let need = record_bytes(sn, ins)
        + if num_keys(p) == capacity(p) {
            (3 + prefix_width(p)) * 4
        } else {
            0
        }
        + cb_need;
    free_bytes(p) >= need
}

/// `apply(insert_op)`. Precondition: [`can_apply_insert`], and the key is absent.
/// Returns the index the entry landed at.
pub fn apply_insert(p: &mut [u8], ins: &InsertOp, res: &dyn KeyResolver) -> usize {
    if num_keys(p) == capacity(p) {
        grow_cap(p);
    }
    let cl = cpfx_len(p);
    let s = &ins.key[cl..];
    let off = alloc_record(p, s, ins);
    let pos = lower_bound(p, ins.key, res);
    open_gap(p, pos);
    p[HEAD + pos] = fingerprint_of(ins.key);
    let st = stem(p, s);
    pfx_set(p, pos, st);
    let vo = vals_off(p);
    w16(p, vo + 2 * pos, off);
    let n = num_keys(p) + 1;
    set_nkeys(p, n);
    rebuild_clidx(p);
    pos
}

/// `can_apply(update_op)`.
pub fn can_apply_update(p: &[u8], upd: &UpdateOp, any_address: bool) -> bool {
    let rec = record(p, upd.index);
    if inline_payload(upd.vtype) && rec.suffix_len + upd.value.len() > MAX_INLINE_ENTRY {
        return false;
    }
    let ext = external_value(upd.vtype);
    if ext
        && !(if any_address {
            num_cbases(p) < MAX_CBASES
        } else {
            can_add_address(p, upd.ext)
        })
    {
        return false;
    }
    let cb_need = if ext && cbases_pos(p) == 0 { 64 } else { 0 };
    let npay = payload_bytes(upd.value.len(), upd.vtype);
    if npay <= rec.value_len {
        return free_bytes(p) >= cb_need;
    }
    free_bytes(p) >= 3 + rec.suffix_len + npay + cb_need
}

/// `apply(update_op)`. Precondition: [`can_apply_update`].
pub fn apply_update(p: &mut [u8], upd: &UpdateOp) {
    let rec = record(p, upd.index);
    let npay = payload_bytes(upd.value.len(), upd.vtype);
    if npay <= rec.value_len {
        add_dead(p, rec.value_len - npay);
        p[rec.at + 1] = npay as u8;
        p[rec.at + 2] = upd.vtype;
        write_payload(
            p,
            rec.at + 3 + rec.suffix_len,
            upd.value,
            upd.vtype,
            upd.ext,
        );
        return;
    }
    add_dead(p, rec.byte_size());
    let at = alloc_tail(p, 3 + rec.suffix_len + npay);
    let off = tail_used(p);
    p[at] = rec.suffix_len as u8;
    p[at + 1] = npay as u8;
    p[at + 2] = upd.vtype;
    p.copy_within(rec.at + 3..rec.at + 3 + rec.suffix_len, at + 3);
    write_payload(p, at + 3 + rec.suffix_len, upd.value, upd.vtype, upd.ext);
    let vo = vals_off(p);
    w16(p, vo + 2 * upd.index, off);
}

/// `apply(remove_op)`: always possible. The caller releases an external child,
/// whose address it reads before the call.
pub fn apply_remove(p: &mut [u8], index: usize) {
    let bytes = record(p, index).byte_size();
    add_dead(p, bytes);
    close_gap(p, index);
    let n = num_keys(p) - 1;
    set_nkeys(p, n);
    rebuild_clidx(p);
}

// ── rebuild-fit checks ─────────────────────────────────────────────────────────

/// `max_live_suffix`: the longest suffix a record keeps whole; `None` if none does.
fn max_live_suffix(p: &[u8]) -> Option<usize> {
    (0..num_keys(p))
        .map(|i| record(p, i))
        .filter(|r| r.value_type != VT_EXTERN)
        .map(|r| r.suffix_len)
        .max()
}
fn live_min_suffix(p: &[u8]) -> usize {
    (0..num_keys(p))
        .map(|i| record(p, i).suffix_len)
        .min()
        .unwrap_or(usize::MAX)
}
/// `live_cbase_count`: address bases the page's external records use.
fn live_cbase_count(p: &[u8]) -> usize {
    let mut bases = [u32::MAX; MAX_CBASES];
    let mut n = 0;
    for i in 0..num_keys(p) {
        if n >= MAX_CBASES {
            break;
        }
        let rec = record(p, i);
        if !external_value(rec.value_type) {
            continue;
        }
        let base = decode_extern(p, &rec).0 & !0xF;
        if !bases.contains(&base) {
            bases[n] = base;
            n += 1;
        }
    }
    n
}

/// `rebuilt_fits(insert_op)`: whether a rebuild of the page with `ins` fits a page.
pub fn rebuilt_fits_insert(p: &[u8], ins: &InsertOp) -> bool {
    let n = ins.key.len();
    let cp = common_prefix(p);
    let ncp = shared_prefix(ins.key, cp);
    let sn = n - ncp;
    if ins.vtype != VT_EXTERN && sn > MAX_SUFFIX_LEN {
        return false;
    }
    if let Some(mls) = max_live_suffix(p) {
        if cp.len() - ncp + mls > MAX_SUFFIX_LEN {
            return false;
        }
    }
    let mut cb = live_cbase_count(p);
    if external_value(ins.vtype) {
        cb += 1;
    }
    if cb > MAX_CBASES {
        return false;
    }
    let wb = pick_pfx_width(sn);
    let nk = num_keys(p);
    let new_meta = meta_bytes(&cp[..ncp], divider(p));
    let content = HEAD
        + (3 + wb) * round_cap(nk + 1)
        + new_meta
        + (live_tail(p) - meta_live(p))
        + (cp.len() - ncp) * nk
        + record_bytes(sn, ins)
        + if cb > 0 && cbases_pos(p) == 0 { 64 } else { 0 };
    content <= PAGE_BYTES
}

/// `rebuilt_fits(update_op)`.
pub fn rebuilt_fits_update(p: &[u8], upd: &UpdateOp) -> bool {
    let rec = record(p, upd.index);
    let npay = payload_bytes(upd.value.len(), upd.vtype);
    if inline_payload(upd.vtype) && rec.suffix_len + npay > MAX_INLINE_ENTRY {
        return false;
    }
    let ext = external_value(upd.vtype);
    if ext && live_cbase_count(p) + 1 > MAX_CBASES {
        return false;
    }
    let wb = pick_pfx_width(live_min_suffix(p));
    let content = (HEAD + (3 + wb) * round_cap(num_keys(p)) + live_tail(p) + npay) as isize
        - rec.value_len as isize
        + if ext && cbases_pos(p) == 0 { 64 } else { 0 };
    content <= PAGE_BYTES as isize
}

// ── split planning ─────────────────────────────────────────────────────────────

/// `leaf_page::split_pos`: where a page is cut and the divider of what follows.
#[derive(Clone)]
pub struct SplitPos {
    /// The right half is `[index, nkeys)`.
    pub index: usize,
    div_len: usize,
    div: [u8; DIV_MAX],
}
impl SplitPos {
    pub fn divider(&self) -> &[u8] {
        &self.div[..self.div_len]
    }
    fn new() -> Self {
        SplitPos {
            index: 0,
            div_len: 0,
            div: [0; DIV_MAX],
        }
    }
}

/// The last byte of a separator: the greatest `v <= hi` above `lo_excl` with the
/// most trailing zero bits (`snap`), or `hi` itself.
fn snap_byte(hi: u8, lo_excl: i32, snap: bool) -> u8 {
    if snap {
        for z in (1..=8u32).rev() {
            let cand = (hi as u32 & !((1u32 << z) - 1)) as u8;
            if cand as i32 > lo_excl {
                return cand;
            }
        }
    }
    hi
}

/// `separator`: the shortest separator between entries `ia < ib`: their shared
/// prefix and one byte. The split index is its lower bound, in `(ia, ib]`.
fn separator(p: &[u8], ia: usize, ib: usize, res: &dyn KeyResolver, snap: bool) -> SplitPos {
    debug_assert!(ia < ib && ib < num_keys(p));
    let cl = cpfx_len(p);
    let real_suffix = |i: usize| -> &[u8] {
        let rec = record(p, i);
        if rec.value_type != VT_EXTERN {
            return rec.suffix(p);
        }
        res.full_key(decode_extern(p, &rec))
            .get(cl..)
            .unwrap_or(&[])
    };
    let (a, b) = (real_suffix(ia), real_suffix(ib));
    let sp = shared_prefix(a, b);
    if sp >= b.len() {
        page_fault("entries out of order", ib);
    }
    let lo_excl = a.get(sp).map_or(-1, |&x| x as i32);
    let v = snap_byte(b[sp], lo_excl, snap);
    let mut r = SplitPos::new();
    r.div[..cl].copy_from_slice(common_prefix(p));
    r.div[cl..cl + sp].copy_from_slice(&b[..sp]);
    r.div[cl + sp] = v;
    r.div_len = cl + sp + 1;
    let idx = lower_bound(p, r.divider(), res);
    if idx <= ia || idx > ib {
        page_fault("divider does not separate its entries", idx);
    }
    r.index = idx;
    r
}
/// `get_split_pos`: the balanced choice, probes at 40% and 60% of the page.
fn get_split_pos(p: &[u8], res: &dyn KeyResolver) -> SplitPos {
    let n = num_keys(p);
    debug_assert!(n >= 2);
    let mut ia = (n * 2) / 5;
    let mut ib = (n * 3) / 5;
    if ib >= n {
        ib = n - 1;
    }
    if ib < 1 {
        ib = 1;
    }
    if ia >= ib {
        ia = ib - 1;
    }
    separator(p, ia, ib, res, true)
}

/// `natural_cpfx`: the longest common prefix a rebuild of entries `[lo, hi)` can
/// factor out.
fn natural_cpfx(p: &[u8], lo: usize, hi: usize) -> usize {
    let a = record(p, lo);
    let b = record(p, hi - 1);
    cpfx_len(p) + shared_prefix(a.suffix(p), b.suffix(p))
}

/// `half_bytes`: an upper bound on the bytes a page of entries `[lo, hi)` needs
/// under prefix length `ncp`, divider `div` and columns of at most `max_w`.
/// Returns (bytes, bytes of prefix and divider).
fn half_bytes(
    p: &[u8],
    lo: usize,
    hi: usize,
    ncp: usize,
    div: &[u8],
    max_w: usize,
    res: &dyn KeyResolver,
) -> (usize, usize) {
    let cl = cpfx_len(p);
    let mut cp = [0u8; DIV_MAX];
    cp[..cl].copy_from_slice(common_prefix(p));
    cp[cl..ncp].copy_from_slice(&record(p, lo).suffix(p)[..ncp - cl]);
    let strip = ncp - cl;
    let meta = meta_bytes(&cp[..ncp], div);
    let mut total = HEAD + (3 + max_w) * round_cap(hi - lo) + meta;
    let mut ext = false;
    for si in lo..hi {
        let rec = record(p, si);
        ext |= external_value(rec.value_type);
        let sn = if rec.value_type == VT_EXTERN && strip != 0 {
            let real = res
                .full_key(decode_extern(p, &rec))
                .len()
                .saturating_sub(ncp);
            real.min(EXT_FRAG_CAP)
        } else if rec.value_type == VT_EXTERN {
            rec.suffix_len
        } else {
            rec.suffix_len - strip
        };
        total += 3 + sn + rec.value_len;
    }
    (total + if ext { 64 } else { 0 }, meta)
}
#[allow(clippy::too_many_arguments)]
fn half_fits(
    p: &[u8],
    lo: usize,
    hi: usize,
    ncp: usize,
    div: &[u8],
    max_w: usize,
    res: &dyn KeyResolver,
    bound_meta: bool,
) -> bool {
    let (bytes, meta) = half_bytes(p, lo, hi, ncp, div, max_w, res);
    bytes <= PAGE_BYTES && (!bound_meta || meta <= MAX_KEY_BYTES)
}

/// `leaf_page::split_plan`: a split both halves of which are known to fit.
pub struct SplitPlan {
    pub ok: bool,
    pub pos: SplitPos,
    pub left_cp: usize,
    pub right_cp: usize,
    pub left_w: usize,
    pub right_w: usize,
}

/// `plan_split`. The balanced split first; if a half does not fit under its
/// divider and prefix, the prefix is tightened less, and then the split point
/// moves right until the right half fits.
pub fn plan_split(p: &[u8], res: &dyn KeyResolver) -> SplitPlan {
    let n = num_keys(p);
    let mut pl = SplitPlan {
        ok: false,
        pos: SplitPos::new(),
        left_cp: 0,
        right_cp: 0,
        left_w: 4,
        right_w: 4,
    };
    if n < 2 {
        return pl;
    }
    pl.pos = get_split_pos(p, res);
    let (cl, pw) = (cpfx_len(p), prefix_width(p));
    loop {
        let i = pl.pos.index;
        let nl = natural_cpfx(p, 0, i);
        let mut l_ok = true;
        if half_fits(p, 0, i, nl, divider(p), 4, res, true) {
            pl.left_cp = nl;
            pl.left_w = 4;
        } else if half_fits(p, 0, i, cl, divider(p), pw, res, false) {
            pl.left_cp = cl;
            pl.left_w = pw;
        } else {
            l_ok = false;
        }
        let nr = natural_cpfx(p, i, n);
        let within = (pl.pos.div_len - 1).min(nr);
        let mut r_ok = false;
        'outer: for w in [4, pw] {
            for cp in [nr, within] {
                if half_fits(p, i, n, cp, pl.pos.divider(), w, res, true) {
                    pl.right_cp = cp;
                    pl.right_w = w;
                    r_ok = true;
                    break 'outer;
                }
            }
        }
        if l_ok && r_ok {
            pl.ok = true;
            return pl;
        }
        if i + 1 >= n {
            return pl;
        }
        pl.pos = separator(p, i, i + 1, res, true);
    }
}

/// `divider_above`: the divider of a new page that holds only `key`, a key above
/// every entry of this page.
pub fn divider_above(p: &[u8], key: &[u8], res: &dyn KeyResolver) -> SplitPos {
    let mut last = Vec::new();
    real_key(p, num_keys(p) - 1, res, &mut last);
    let sp = shared_prefix(&last, key);
    if sp >= key.len() {
        page_fault("key is not above the page", key.len());
    }
    let lo_excl = last.get(sp).map_or(-1, |&x| x as i32);
    let v = snap_byte(key[sp], lo_excl, true);
    let mut r = SplitPos::new();
    r.div[..sp].copy_from_slice(&key[..sp]);
    r.div[sp] = v;
    r.div_len = sp + 1;
    r.index = num_keys(p);
    r
}
/// `divider_below`: this page's divider once a new page holding only `key`, a key
/// below every entry here, is put in front of it.
pub fn divider_below(p: &[u8], key: &[u8], res: &dyn KeyResolver) -> SplitPos {
    let mut first = Vec::new();
    real_key(p, 0, res, &mut first);
    let sp = shared_prefix(key, &first);
    if sp >= first.len() {
        page_fault("key is not below the page", key.len());
    }
    let mut r = SplitPos::new();
    r.div[..sp + 1].copy_from_slice(&first[..sp + 1]);
    r.div_len = sp + 1;
    r.index = 0;
    r
}
/// `redivided_fits`: would this page's entries fit under `div`?
pub fn redivided_fits(p: &[u8], div: &[u8]) -> bool {
    let meta = meta_bytes(common_prefix(p), div);
    HEAD + (3 + prefix_width(p)) * round_cap(num_keys(p)) + meta + (live_tail(p) - meta_live(p))
        <= PAGE_BYTES
}

// ── diagnostics ────────────────────────────────────────────────────────────────

/// `validate_invariants`: what every page keeps true, as far as the page alone
/// shows it.
pub fn validate_invariants(p: &[u8]) -> bool {
    let (nk, cap, w) = (num_keys(p), capacity(p), prefix_width(p));
    if cap % 4 != 0 || nk > cap || num_cbases(p) > MAX_CBASES || !matches!(w, 1 | 2 | 4) {
        return false;
    }
    if head_size(p) + tail_used(p) > p.len() {
        return false;
    }
    let mut live = meta_live(p) + if cbases_pos(p) != 0 { 64 } else { 0 };
    let cp = common_prefix(p);
    let mut prev: Option<(Vec<u8>, bool)> = None;
    for i in 0..nk {
        let v = val(p, i);
        if v == 0 || v > tail_used(p) || v >= EXT_CODE_BASE as usize {
            return false;
        }
        let rec = record(p, i);
        live += rec.byte_size();
        if pfx_get(p, i) != stem(p, rec.suffix(p)) {
            return false;
        }
        if use_clidx(p) {
            let block = cl_stride(p) * cl_entries(p);
            if i % block == 0 {
                let j = i / block;
                let sv = match w {
                    1 => p[O_CLIDX + j] as u32,
                    2 => r16(p, O_CLIDX + 2 * j) as u32,
                    _ => r32(p, O_CLIDX + 4 * j),
                };
                if sv != pfx_get(p, i) {
                    return false;
                }
            }
        }
        let mut key = cp.to_vec();
        key.extend_from_slice(rec.suffix(p));
        let ext = rec.value_type == VT_EXTERN;
        if !ext && fp_at(p, i) != fingerprint_of(&key) {
            return false;
        }
        if let Some((pk, pext)) = &prev {
            let c = pk.as_slice().cmp(key.as_slice());
            let bad = if ext || *pext {
                c == Ordering::Greater
            } else {
                c != Ordering::Less
            };
            if bad {
                return false;
            }
        }
        prev = Some((key, ext));
        if external_value(rec.value_type) {
            if rec.value_len != 2 {
                return false;
            }
            let code = r16(p, rec.at + 3 + rec.suffix_len);
            if code < EXT_CODE_BASE as usize || ((code >> 4) & 0xF) >= num_cbases(p) {
                return false;
            }
        }
    }
    live + dead(p) == tail_used(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inline_value::VT_BYTES;
    use crate::leaf_page::LeafPage;

    fn page() -> Vec<u8> {
        let mut p = vec![0xA5u8; PAGE_BYTES];
        p[..16].fill(0);
        build_empty(&mut p, &[]);
        p
    }
    fn ins<'a>(key: &'a [u8], value: &'a [u8]) -> InsertOp<'a> {
        InsertOp {
            key,
            value,
            vtype: VT_BYTES,
            ext: sal::NULL_PTR_ADDRESS,
        }
    }
    fn keys_of(p: &[u8]) -> Vec<Vec<u8>> {
        (0..num_keys(p))
            .map(|i| {
                let mut k = Vec::new();
                real_key(p, i, &NoResolver, &mut k);
                k
            })
            .collect()
    }

    /// The compactor's copy of a page: smaller when the page has dead bytes or
    /// spare capacity, with the same entries, prefix and divider, and exactly as
    /// large as `compact_size` says.
    #[test]
    fn a_compacted_page_is_smaller_and_holds_the_same() {
        let mut p = page();
        let mut state = 99u64;
        let mut rnd = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as usize
        };
        let mut sizes = std::collections::BTreeSet::new();
        for round in 0..300 {
            let mut key = b"shared/prefix/".to_vec();
            key.extend((0..1 + rnd() % 5).map(|_| (rnd() % 7) as u8 + b'a'));
            let value: Vec<u8> = (0..rnd() % 24).map(|_| rnd() as u8).collect();
            match find(&p, &key, &NoResolver) {
                Some(i) => apply_remove(&mut p, i), // leaves dead bytes
                None => {
                    let op = ins(&key, &value);
                    if can_apply_insert(&p, &op, false) {
                        apply_insert(&mut p, &op, &NoResolver);
                    }
                }
            }
            if round % 7 != 0 {
                continue;
            }
            let size = compact_size(&p).expect("a page") as usize;
            assert!(size % 128 == 0 && size >= 128 && size <= p.len());
            sizes.insert(size);
            let mut q = vec![0xEEu8; size];
            q[..16].copy_from_slice(&p[..16]);
            if size == p.len() {
                continue; // (the caller copies such a page as it is)
            }
            assert!(compact_to(&p, &mut q));
            assert!(LeafPage::new(&q).is_ok());
            assert!(validate_invariants(&q), "round {round}");
            assert_eq!(keys_of(&q), keys_of(&p));
            assert_eq!(common_prefix(&q), common_prefix(&p));
            assert_eq!(divider(&q), divider(&p));
            for i in 0..num_keys(&p) {
                assert_eq!(record(&q, i).value(&q), record(&p, i).value(&p));
            }
            assert_eq!(dead(&q), 0);
            // a compacted page compacts to itself
            assert_eq!(compact_size(&q), Some(size as u32));
            // too small a destination is refused, and left alone
            let mut small = vec![7u8; size - 128];
            assert!(!compact_to(&p, &mut small) || size == 128);
        }
        assert!(sizes.len() > 3 && *sizes.iter().next().unwrap() < PAGE_BYTES);
        // what is not a page is not rebuilt
        assert_eq!(compact_size(&[0u8; 256]), None);
    }

    #[test]
    fn in_place_inserts_updates_and_removes_keep_the_invariants() {
        let mut p = page();
        let mut model = std::collections::BTreeMap::new();
        let mut state = 7u64;
        let mut rnd = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as usize
        };
        for _ in 0..400 {
            let key: Vec<u8> = (0..rnd() % 6).map(|_| (rnd() % 5) as u8 + b'a').collect();
            let value: Vec<u8> = (0..rnd() % 20).map(|_| rnd() as u8).collect();
            match find(&p, &key, &NoResolver) {
                Some(i) => {
                    if rnd() % 3 == 0 {
                        apply_remove(&mut p, i);
                        model.remove(&key);
                    } else {
                        let u = UpdateOp {
                            index: i,
                            value: &value,
                            vtype: VT_BYTES,
                            ext: sal::NULL_PTR_ADDRESS,
                        };
                        if can_apply_update(&p, &u, false) {
                            apply_update(&mut p, &u);
                            model.insert(key.clone(), value.clone());
                        }
                    }
                }
                None => {
                    let op = ins(&key, &value);
                    if can_apply_insert(&p, &op, false) {
                        apply_insert(&mut p, &op, &NoResolver);
                        model.insert(key.clone(), value.clone());
                    } else if rebuilt_fits_insert(&p, &op) {
                        let mut q = vec![0u8; PAGE_BYTES];
                        build_clone_insert(&mut q, &p, &op, &NoResolver);
                        p = q;
                        model.insert(key.clone(), value.clone());
                    }
                }
            }
            assert!(validate_invariants(&p));
            assert!(LeafPage::new(&p).is_ok());
        }
        let want: Vec<Vec<u8>> = model.keys().cloned().collect();
        assert_eq!(keys_of(&p), want);
        for (i, (_, v)) in model.iter().enumerate() {
            assert_eq!(record(&p, i).value(&p), v.as_slice());
        }
    }

    #[test]
    fn a_split_gives_two_valid_halves() {
        let mut p = page();
        let mut n = 0u32;
        loop {
            let key = format!("user/{:06}", n * 7919 % 100_000).into_bytes();
            let op = ins(&key, b"0123456789");
            if find(&p, &key, &NoResolver).is_some() {
                n += 1;
                continue;
            }
            if can_apply_insert(&p, &op, false) {
                apply_insert(&mut p, &op, &NoResolver);
            } else if rebuilt_fits_insert(&p, &op) {
                let mut q = vec![0u8; PAGE_BYTES];
                build_clone_insert(&mut q, &p, &op, &NoResolver);
                p = q;
            } else {
                break;
            }
            n += 1;
        }
        assert!(validate_invariants(&p));
        let all = keys_of(&p);
        let plan = plan_split(&p, &NoResolver);
        assert!(plan.ok);
        let i = plan.pos.index;
        assert!(i > 0 && i < all.len());
        let (mut l, mut r) = (vec![0u8; PAGE_BYTES], vec![0u8; PAGE_BYTES]);
        let div = divider(&p).to_vec();
        build_split(
            &mut l,
            &p,
            0,
            i,
            plan.left_cp,
            plan.left_w,
            &div,
            &NoResolver,
        );
        build_split(
            &mut r,
            &p,
            i,
            all.len(),
            plan.right_cp,
            plan.right_w,
            plan.pos.divider(),
            &NoResolver,
        );
        assert!(validate_invariants(&l) && validate_invariants(&r));
        assert_eq!(keys_of(&l), all[..i]);
        assert_eq!(keys_of(&r), all[i..]);
        assert_eq!(divider(&r), plan.pos.divider());
        assert!(all[i - 1].as_slice() < plan.pos.divider());
        assert!(plan.pos.divider() <= all[i].as_slice());
        // a verbatim copy is the same page
        let mut c = vec![0u8; PAGE_BYTES];
        build_clone(&mut c, &r);
        assert_eq!(keys_of(&c), all[i..]);
        assert!(validate_invariants(&c));
    }
}
