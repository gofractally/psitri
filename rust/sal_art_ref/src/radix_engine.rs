//! `sal_art_ref/radix_engine.hpp`, the read side of the page model: routing a key
//! to its page, point reads, the ordered cursor, and the database a reader opens.
//!
//! # The tree
//!
//! Keys live in leaf pages ([`crate::leaf_page`]), whole: a page's entries do not
//! depend on the path that led to the page. Above the pages is a radix of
//! *dividers*. A divider is the lower bound of one page: the page holds the keys
//! from its divider up to the next divider. A divider's bytes are spelled by the
//! path to the page (node prefixes and one branch byte per router), ending either
//! at a router's `term_value` (the divider ends at that node) or at a branch whose
//! child is the page; in the second case the page may carry more divider bytes
//! than the path spells (`leaf_page::_div`), and a lookup compares the rest of the
//! key with them on arrival.
//!
//! So a key belongs to the page of the **largest divider not above it**
//! (`route_to_page`), and the pages in key order are the in-order walk of the
//! radix: at each router its `term_value` first, then its branches by byte.
//!
//! A root is null (empty), a single page, or a router.
//!
//! # What a reader relies on
//!
//! Everything here reads through a [`sal::Reader`], and what it hands out
//! (pages, keys, values) is borrowed for the reader's lifetime:
//!
//! * In a store opened read-only nothing writes (see `sal`'s crate
//!   documentation): the reader lives as long as the [`Database`], no reference
//!   count is taken and no read lock is held.
//! * In a store opened for writing the reader comes from a session
//!   ([`ReadSession`], [`crate::WriteSession`]), which holds its read lock for as
//!   long as anything read through it is borrowed, and which reads only trees it
//!   holds a reference to (a snapshot, or a transaction's working tree). Keys
//!   and values are not copied (except a value stored in several allocations):
//!   **the caller holds the lock by holding the borrow.**

use crate::inline_value::{
    split_typed, Record, VT_BYTES, VT_EXTERN, VT_EXTERN_VAL, VT_SUBTREE, VT_TYPED,
};
use crate::key_val_node::KeyValNode;
use crate::large_value::read_chunked;
use crate::leaf_page::LeafPage;
use crate::radix_nodes::{BitsetC1, BitsetR2, BitsetR4, FullRadix, Router, RouterOps, SetlistU8};
use crate::radix_type_ids::{self, kind_of, RadixKind, RADIX_KIND_COUNT};
use crate::smart_address::SmartAddress;
use crate::with_router;
use sal::{Allocator, AllocatorSession, Error, PtrAddress, Reader, Result, NULL_PTR_ADDRESS};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

// Byte-range reads, an addition for the public interface (rust/psitri).
mod value_range;
pub use value_range::{value_slice, READ_ALL};

/// A bound on the routers between a root and a page. Every router on the path of
/// a divider consumes at least one of its bytes and a divider is at most one byte
/// longer than a key, so a longer path is not a tree the engine built (and a cycle
/// in a damaged file is caught here instead of looping).
const MAX_DEPTH: usize = crate::key_val_node::MAX_KEY_LEN + 8;

#[cold]
#[inline(never)]
fn corrupt(what: &'static str) -> Error {
    Error::corrupt(what)
}

/// What an address in the radix resolves to.
enum Node<'a> {
    Page(LeafPage<'a>),
    Router(Router<'a>),
}

/// Resolves `addr` and classifies the object by its SAL header type (the C++
/// `dispatch_hdr`).
#[inline(always)]
fn open_node<'a>(alloc: Reader<'a>, addr: PtrAddress) -> Result<Node<'a>> {
    let obj = alloc.resolve(addr)?;
    let bytes = obj.bytes();
    let router = match kind_of(obj.header_type()) {
        Some(RadixKind::Page) => return LeafPage::new(bytes).map(Node::Page),
        Some(RadixKind::SetlistU8) => SetlistU8::new(bytes).map(Router::Setlist),
        Some(RadixKind::C1_32) => BitsetC1::new(bytes, 32).map(Router::C1),
        Some(RadixKind::C1_64) => BitsetC1::new(bytes, 64).map(Router::C1),
        Some(RadixKind::C1_128) => BitsetC1::new(bytes, 128).map(Router::C1),
        Some(RadixKind::BitsetR2) => BitsetR2::new(bytes).map(Router::R2),
        Some(RadixKind::BitsetR4) => BitsetR4::new(bytes).map(Router::R4),
        Some(RadixKind::Full) => FullRadix::new(bytes).map(Router::Full),
        Some(k @ (RadixKind::SetlistU16 | RadixKind::SetlistU32)) => {
            return Err(Error::Unsupported(format!(
                "a {k:?} router (multi-byte stems, the engine's wide-stem option)"
            )))
        }
        Some(k @ (RadixKind::Leaf | RadixKind::Bucket | RadixKind::Bitset1)) => {
            return Err(Error::Unsupported(format!(
                "a {k:?} node (the byte-radix layout that predates leaf pages)"
            )))
        }
        Some(RadixKind::KeyVal | RadixKind::ValueChunk) | None => {
            return Err(corrupt(
                "an object in the tree is not a node the engine can route",
            ))
        }
    };
    router
        .map(Node::Router)
        .ok_or_else(|| corrupt("a router node is smaller than its layout"))
}

/// The router at `addr`, or `None` when the object there is a leaf page: for tools
/// that walk the radix themselves (the reader's own walks are [`Tree::stats`] and
/// the cursor).
pub fn open_router<'a>(
    alloc: Reader<'a>,
    addr: PtrAddress,
) -> Result<Option<(RadixKind, Router<'a>)>> {
    let kind = kind_of(alloc.resolve(addr)?.header_type());
    Ok(match (open_node(alloc, addr)?, kind) {
        (Node::Router(r), Some(k)) => Some((k, r)),
        _ => None,
    })
}

/// A branch or term slot followed as a child. In the page model every slot of a
/// router is an object address ("no inline terminals exist anywhere in a
/// page-model radix").
#[inline(always)]
fn child(sa: SmartAddress) -> Result<PtrAddress> {
    if sa.is_pointer() {
        Ok(sa.as_pointer())
    } else {
        Err(corrupt(
            "a router slot that is followed does not hold an object address",
        ))
    }
}

/// The page a `term_value` leads to.
fn page_at<'a>(alloc: Reader<'a>, sa: SmartAddress) -> Result<LeafPage<'a>> {
    match open_node(alloc, child(sa)?)? {
        Node::Page(pg) => Ok(pg),
        Node::Router(_) => Err(corrupt("a router's term value does not lead to a page")),
    }
}

/// C++ `max_page`: the last page under `addr`.
fn max_page<'a>(alloc: Reader<'a>, mut addr: PtrAddress) -> Result<LeafPage<'a>> {
    for _ in 0..MAX_DEPTH {
        match open_node(alloc, addr)? {
            Node::Page(pg) => return Ok(pg),
            Node::Router(r) => {
                let c = r.last();
                addr = child(if c >= 0 { r.branch(c) } else { r.term() })?;
            }
        }
    }
    Err(corrupt("a path in the radix is longer than any key"))
}

/// How the rest of a key compares with a node prefix or a page divider tail: as
/// bytes, a key that ends inside the other being below it.
#[inline(always)]
fn cmp_path(rem: &[u8], path: &[u8]) -> Ordering {
    let m = rem.len().min(path.len());
    match rem[..m].cmp(&path[..m]) {
        Ordering::Equal if rem.len() < path.len() => Ordering::Less,
        c => c,
    }
}

/// What a descent does at one router, given the key (C++ `route_to_page`'s lambda).
enum Step {
    /// The node has the branch of the key's next byte, at position `li`: go down.
    /// `has_fallback`: this node has a term value or a lesser branch, so it is now
    /// the deepest node from which "the page before" can be reached.
    Descend {
        child: SmartAddress,
        depth: usize,
        li: i32,
        has_fallback: bool,
    },
    /// The key ends at this node, or is above its term and below its first branch.
    TermPage(SmartAddress),
    /// The key lies between two branches: the last page under the lesser one, at
    /// position `pos`.
    MaxUnder { child: SmartAddress, pos: i32 },
    /// The key is above the node's prefix: the last page of this subtree.
    MaxHere,
    /// The key is below everything under this node: the page before this subtree.
    Fallback,
}

/// One hop of the lower-bound route, for a node of one encoding.
///
/// The key below the node's prefix leads to the page before this subtree; above
/// it, to the subtree's last page; equal, to the branch of the next key byte if
/// there is one, else to the last page under the nearest lesser branch, else to
/// the node's term page, else to the page before this subtree.
#[inline(always)]
fn route_step<'a, R: RouterOps<'a>>(r: &R, key: &[u8], depth: usize) -> Step {
    let prefix = r.prefix();
    match cmp_path(&key[depth..], prefix) {
        Ordering::Less => return Step::Fallback,
        Ordering::Greater => return Step::MaxHere,
        Ordering::Equal => {}
    }
    let d2 = depth + prefix.len();
    let term = r.term();
    if d2 == key.len() {
        // the key is exactly this path: its own divider, or the page before
        return if term.is_null() {
            Step::Fallback
        } else {
            Step::TermPage(term)
        };
    }
    let byte = key[d2];
    let li = r.lower(byte);
    if r.valid(li) && r.cell(li) == byte as u32 {
        return Step::Descend {
            child: r.branch(li),
            depth: d2 + 1,
            li,
            has_fallback: !term.is_null() || r.prev(li) >= 0,
        };
    }
    let less = r.prev(li);
    if less >= 0 {
        Step::MaxUnder {
            child: r.branch(less),
            pos: less,
        }
    } else if !term.is_null() {
        Step::TermPage(term)
    } else {
        Step::Fallback
    }
}

/// C++ `route_to_page`: the page that owns `key`, the page of the largest divider
/// `<= key`.
///
/// "The page before this subtree" (the fallback) is the term page or the last
/// page under the nearest lesser branch of the deepest node on the exact path
/// that has one; it is remembered as (node, position) and resolved only if needed.
#[inline]
fn route_to_page<'a>(alloc: Reader<'a>, root: PtrAddress, key: &[u8]) -> Result<LeafPage<'a>> {
    let mut addr = root;
    let mut depth = 0usize;
    let mut fallback: Option<(Router<'a>, i32)> = None;
    for _ in 0..MAX_DEPTH {
        let r = match open_node(alloc, addr)? {
            Node::Page(pg) => {
                // A page under a branch byte carries its own divider; the path
                // spelled its first `depth` bytes.
                let dtail = pg.divider().get(depth..).unwrap_or(&[]);
                if cmp_path(&key[depth.min(key.len())..], dtail) == Ordering::Less
                    && fallback.is_some()
                {
                    return take_fallback(alloc, fallback);
                }
                return Ok(pg); // owns the key, or is the leftmost page
            }
            Node::Router(r) => r,
        };
        match with_router!(&r, |n| route_step(n, key, depth)) {
            Step::Descend {
                child: next,
                depth: d,
                li,
                has_fallback,
            } => {
                if has_fallback {
                    fallback = Some((r, li));
                }
                addr = child(next)?;
                depth = d;
            }
            Step::TermPage(term) => return page_at(alloc, term),
            Step::MaxUnder { child: under, .. } => return max_page(alloc, child(under)?),
            Step::MaxHere => return max_page(alloc, addr),
            Step::Fallback => return take_fallback(alloc, fallback),
        }
    }
    Err(corrupt("a path in the radix is longer than any key"))
}

/// C++ `route_to_page`'s captured divider: the path that leads to the page that
/// owns `key` under the router `root`, as the routers spell it (node prefixes and
/// branch bytes; what a directly attached page carries beyond its branch byte is
/// not part of it). The currency of the mutating descents.
pub(crate) fn route_divider(alloc: Reader<'_>, root: PtrAddress, key: &[u8]) -> Result<Vec<u8>> {
    fn max_path(alloc: Reader<'_>, mut addr: PtrAddress, mut div: Vec<u8>) -> Result<Vec<u8>> {
        for _ in 0..MAX_DEPTH {
            match open_node(alloc, addr)? {
                Node::Page(_) => return Ok(div),
                Node::Router(r) => {
                    div.extend_from_slice(r.prefix());
                    let c = r.last();
                    if c >= 0 {
                        div.push(r.cell(c) as u8);
                        addr = child(r.branch(c))?;
                    } else {
                        addr = child(r.term())?;
                    }
                }
            }
        }
        Err(corrupt("a path in the radix is longer than any key"))
    }
    let mut div = Vec::new();
    let mut addr = root;
    let mut depth = 0usize;
    // the deepest node on the exact path with a divider below the key under it:
    // (node, position, length of the path up to and including its prefix)
    let mut fallback: Option<(Router<'_>, i32, usize)> = None;
    let take = |fallback: Option<(Router<'_>, i32, usize)>, mut div: Vec<u8>| {
        let Some((r, li, dlen)) = fallback else {
            return Err(corrupt(
                "no fallback: the radix root must hold the \"\" divider",
            ));
        };
        div.truncate(dlen);
        let less = r.prev(li);
        if less < 0 {
            return Ok(div); // the node's term page
        }
        div.push(r.cell(less) as u8);
        max_path(alloc, child(r.branch(less))?, div)
    };
    for _ in 0..MAX_DEPTH {
        let r = match open_node(alloc, addr)? {
            Node::Page(pg) => {
                let dtail = pg.divider().get(depth..).unwrap_or(&[]);
                if cmp_path(&key[depth.min(key.len())..], dtail) == Ordering::Less
                    && fallback.is_some()
                {
                    return take(fallback, div);
                }
                return Ok(div);
            }
            Node::Router(r) => r,
        };
        match with_router!(&r, |n| route_step(n, key, depth)) {
            Step::Descend {
                child: next,
                depth: d,
                li,
                has_fallback,
            } => {
                div.extend_from_slice(r.prefix());
                if has_fallback {
                    fallback = Some((r, li, div.len()));
                }
                div.push(r.cell(li) as u8);
                addr = child(next)?;
                depth = d;
            }
            Step::TermPage(_) => {
                div.extend_from_slice(r.prefix());
                return Ok(div);
            }
            Step::MaxUnder { child: under, pos } => {
                div.extend_from_slice(r.prefix());
                div.push(r.cell(pos) as u8);
                return max_path(alloc, child(under)?, div);
            }
            Step::MaxHere => return max_path(alloc, addr, div),
            Step::Fallback => return take(fallback, div),
        }
    }
    Err(corrupt("a path in the radix is longer than any key"))
}

#[cold]
fn take_fallback<'a>(
    alloc: Reader<'a>,
    fallback: Option<(Router<'a>, i32)>,
) -> Result<LeafPage<'a>> {
    let Some((r, li)) = fallback else {
        return Err(corrupt(
            "no fallback: the radix root must hold the \"\" divider",
        ));
    };
    let less = r.prev(li);
    if less < 0 {
        page_at(alloc, r.term())
    } else {
        max_page(alloc, child(r.branch(less))?)
    }
}

/// A value as it is stored.
#[derive(Clone, Debug)]
pub enum Value<'a> {
    /// Plain bytes: borrowed from the mapping, or assembled when the value is
    /// stored in more than one allocation.
    Bytes(Cow<'a, [u8]>),
    /// A typed value (`value_hooks.hpp`): a type number and a small token.
    Typed { typenum: u16, token: &'a [u8] },
    /// A nested tree.
    Subtree(Tree<'a>),
}

/// C++ `page_value` / `value_detail::from_external`: the value of a record.
fn stored_value<'a>(alloc: Reader<'a>, pg: &LeafPage<'a>, rec: &Record<'a>) -> Result<Value<'a>> {
    let typed = |stored: &'a [u8]| {
        let (typenum, token) = split_typed(stored);
        Value::Typed { typenum, token }
    };
    let subtree = |root: Option<PtrAddress>| {
        root.map(|root| Value::Subtree(Tree { alloc, root }))
            .ok_or_else(|| corrupt("a subtree value shorter than an address"))
    };
    match rec.value_type {
        VT_BYTES => Ok(Value::Bytes(Cow::Borrowed(rec.value))),
        VT_TYPED => Ok(typed(rec.value)),
        VT_SUBTREE => subtree(rec.subtree_root()),
        VT_EXTERN | VT_EXTERN_VAL => {
            let addr = pg.external_addr(rec)?;
            let kv = KeyValNode::open(alloc.resolve(addr)?)?;
            if kv.chunked() {
                // "never typed/subtree": a chunked value is plain bytes
                if kv.value_type() != VT_BYTES {
                    return Err(corrupt("a chunked value that is not plain bytes"));
                }
                return Ok(Value::Bytes(Cow::Owned(read_chunked(alloc, &kv, addr)?)));
            }
            match kv.value_type() {
                VT_BYTES => Ok(Value::Bytes(Cow::Borrowed(kv.first_bytes()))),
                VT_TYPED => Ok(typed(kv.first_bytes())),
                VT_SUBTREE => subtree(kv.subtree_root()),
                _ => Err(corrupt("an external record of unknown value type")),
            }
        }
        _ => Err(corrupt("a page record of unknown value type")),
    }
}

/// Plain bytes or nothing: what `get` and `value` return (a subtree is not a
/// value; a typed value read as bytes is an error, as in C++).
fn bytes_only(v: Value<'_>) -> Result<Option<Cow<'_, [u8]>>> {
    match v {
        Value::Bytes(b) => Ok(Some(b)),
        Value::Subtree(_) => Ok(None),
        Value::Typed { typenum, .. } => Err(Error::InvalidType { stored: typenum }),
    }
}

/// A tree: a root of the database or a subtree stored as a value. The C++ `tree`
/// / `read_handle`, without the reference it holds there: the reference is the
/// snapshot's, the transaction's, or (in a store opened read-only) not needed.
/// Copyable; valid for as long as the borrow it was made with (see the module
/// documentation).
#[derive(Clone, Copy)]
pub struct Tree<'a> {
    alloc: Reader<'a>,
    root: PtrAddress,
}

impl std::fmt::Debug for Tree<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Tree({:?})", self.root)
    }
}

impl<'a> Tree<'a> {
    /// The tree whose root node is at `root` (null: the empty tree).
    pub(crate) fn new(alloc: Reader<'a>, root: PtrAddress) -> Self {
        Tree { alloc, root }
    }
    /// The address of the root node; null for the empty tree.
    pub fn root_address(&self) -> PtrAddress {
        self.root
    }
    /// Whether the tree has no root node. (A tree with a root can still hold no
    /// key: the engine keeps an emptied leftmost page while other pages remain.)
    pub fn is_null(&self) -> bool {
        self.root.is_null()
    }

    fn find(&self, key: &[u8]) -> Result<Option<Value<'a>>> {
        if self.root.is_null() {
            return Ok(None);
        }
        let pg = route_to_page(self.alloc, self.root, key)?;
        match pg.find(self.alloc, key)? {
            Some(idx) => stored_value(self.alloc, &pg, &pg.record(idx)?).map(Some),
            None => Ok(None),
        }
    }

    /// The value of `key`: `None` if the key is absent or its value is a subtree
    /// (C++ `get<std::string>`); [`Error::InvalidType`] if it is a typed value.
    /// Borrowed from the mapping, except a value stored in several allocations,
    /// which is assembled.
    pub fn get(&self, key: &[u8]) -> Result<Option<Cow<'a, [u8]>>> {
        match self.find(key)? {
            Some(v) => bytes_only(v),
            None => Ok(None),
        }
    }
    /// The value of `key` of whatever kind (C++ `get_any`, and for a subtree
    /// `get_subtree`).
    pub fn get_any(&self, key: &[u8]) -> Result<Option<Value<'a>>> {
        self.find(key)
    }
    /// C++ `is_subtree(key)`.
    pub fn is_subtree(&self, key: &[u8]) -> Result<bool> {
        Ok(matches!(self.find(key)?, Some(Value::Subtree(_))))
    }
    /// C++ `get_subtree(key)`: the nested tree stored under `key`, if its value
    /// is one.
    pub fn get_subtree(&self, key: &[u8]) -> Result<Option<Tree<'a>>> {
        Ok(match self.find(key)? {
            Some(Value::Subtree(t)) => Some(t),
            _ => None,
        })
    }
    /// A cursor over the tree, positioned nowhere (C++ `snapshot_cursor`).
    pub fn cursor(&self) -> Cursor<'a> {
        Cursor::new(self.alloc, self.root)
    }

    /// Walks every object the tree reaches (subtrees included) and counts them by
    /// kind. Each object is checked as the reader checks it when it is read, so
    /// this is also a structural check of the whole tree.
    pub fn stats(&self) -> Result<TreeStats> {
        let mut st = TreeStats::default();
        let mut seen = HashSet::new();
        let mut todo = vec![(self.root, 0usize)];
        while let Some((addr, depth)) = todo.pop() {
            if addr.is_null() || !seen.insert(addr.0) {
                continue;
            }
            if depth > MAX_DEPTH {
                return Err(corrupt("a path in the radix is longer than any key"));
            }
            st.max_depth = st.max_depth.max(depth);
            let kind = kind_of(self.alloc.resolve(addr)?.header_type());
            if let Some(k) = kind {
                st.objects[k as usize] += 1;
            }
            match open_node(self.alloc, addr)? {
                Node::Router(r) => {
                    if !r.term().is_null() {
                        todo.push((child(r.term())?, depth + 1));
                    }
                    let mut c = r.first();
                    let mut branches = 0u16;
                    while r.valid(c) {
                        todo.push((child(r.branch(c))?, depth + 1));
                        c = r.next(c);
                        branches += 1;
                    }
                    if let Some(k) = kind {
                        *st.fanout.entry((k as u8, branches)).or_default() += 1;
                    }
                }
                Node::Page(pg) => {
                    st.keys += pg.num_keys() as u64;
                    if pg.num_keys() == 0 {
                        st.empty_pages += 1;
                    }
                    for i in 0..pg.num_keys() {
                        let rec = pg.record(i)?;
                        st.records[(rec.value_type as usize).min(5)] += 1;
                        if rec.value_type == VT_EXTERN || rec.value_type == VT_EXTERN_VAL {
                            let ext = pg.external_addr(&rec)?;
                            let kv = KeyValNode::open(self.alloc.resolve(ext)?)?;
                            if seen.insert(ext.0) {
                                st.objects[RadixKind::KeyVal as usize] += 1;
                                st.objects[RadixKind::ValueChunk as usize] +=
                                    kv.continuation_count() as u64;
                            }
                            if kv.chunked() {
                                st.chunked_values += 1;
                            }
                            if kv.is_subtree() {
                                st.subtrees += 1;
                                if let Some(root) = kv.subtree_root() {
                                    todo.push((root, 0));
                                }
                            }
                        } else if rec.value_type == VT_SUBTREE {
                            st.subtrees += 1;
                            if let Some(root) = rec.subtree_root() {
                                todo.push((root, 0));
                            }
                        }
                    }
                }
            }
        }
        Ok(st)
    }
}

/// What [`Tree::stats`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TreeStats {
    /// Objects by [`RadixKind`] (index = the kind's number).
    pub objects: [u64; RADIX_KIND_COUNT],
    /// Keys in all pages, subtrees' keys included.
    pub keys: u64,
    pub empty_pages: u64,
    /// Page records by `inline_value::vt_*` (index 5 = unknown).
    pub records: [u64; 6],
    pub chunked_values: u64,
    pub subtrees: u64,
    /// Routers between the root and the deepest page.
    pub max_depth: usize,
    /// Routers by (kind number, number of branches).
    pub fanout: std::collections::BTreeMap<(u8, u16), u64>,
}
impl TreeStats {
    pub fn count(&self, kind: RadixKind) -> u64 {
        self.objects[kind as usize]
    }
}

/// A router on a cursor's path and where the path leaves it.
#[derive(Clone, Copy)]
struct Frame<'a> {
    router: Router<'a>,
    /// A branch position of `router`, or [`TERM`].
    pos: i32,
}
/// The path leaves the router through its `term_value`.
const TERM: i32 = -1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Position {
    /// On an entry.
    Valid,
    /// After the last key (also: never positioned, or a failed seek).
    End,
    /// Before the first key.
    Rend,
}

/// The ordered cursor (C++ `radix_tree::cursor`).
///
/// Positioning returns `Ok(true)` when the cursor is left on an entry. [`key`]
/// is valid until the next positioning call.
///
/// [`key`]: Cursor::key
pub struct Cursor<'a> {
    alloc: Reader<'a>,
    root: PtrAddress,
    /// The routers from the root to the current page.
    stack: Vec<Frame<'a>>,
    page: Option<LeafPage<'a>>,
    index: u32,
    record: Option<Record<'a>>,
    key: Vec<u8>,
    position: Position,
}

impl<'a> Cursor<'a> {
    fn new(alloc: Reader<'a>, root: PtrAddress) -> Self {
        Cursor {
            alloc,
            root,
            stack: Vec::new(),
            page: None,
            index: 0,
            record: None,
            key: Vec::new(),
            position: Position::End,
        }
    }

    fn reset(&mut self, position: Position) {
        self.stack.clear();
        self.page = None;
        self.record = None;
        self.key.clear();
        self.position = position;
    }
    /// Runs a positioning step; an error leaves the cursor at end.
    fn guarded(&mut self, f: impl FnOnce(&mut Self) -> Result<bool>) -> Result<bool> {
        let r = f(self);
        if r.is_err() {
            self.reset(Position::End);
        }
        r
    }

    fn push(&mut self, router: Router<'a>, pos: i32) -> Result<()> {
        if self.stack.len() >= MAX_DEPTH {
            return Err(corrupt("a path in the radix is longer than any key"));
        }
        self.stack.push(Frame { router, pos });
        Ok(())
    }

    /// The first page under `addr`, the path to it pushed on the stack: at each
    /// router the term page if there is one, else the first branch.
    fn descend_min(&mut self, mut addr: PtrAddress) -> Result<LeafPage<'a>> {
        loop {
            match open_node(self.alloc, addr)? {
                Node::Page(pg) => return Ok(pg),
                Node::Router(r) => {
                    let term = r.term();
                    if !term.is_null() {
                        self.push(r, TERM)?;
                        addr = child(term)?;
                    } else {
                        let c = r.first();
                        if !r.valid(c) {
                            return Err(corrupt("a router with neither branches nor a term value"));
                        }
                        self.push(r, c)?;
                        addr = child(r.branch(c))?;
                    }
                }
            }
        }
    }
    /// The last page under `addr`: at each router the last branch, else the term.
    fn descend_max(&mut self, mut addr: PtrAddress) -> Result<LeafPage<'a>> {
        loop {
            match open_node(self.alloc, addr)? {
                Node::Page(pg) => return Ok(pg),
                Node::Router(r) => {
                    let c = r.last();
                    if c >= 0 {
                        self.push(r, c)?;
                        addr = child(r.branch(c))?;
                    } else {
                        self.push(r, TERM)?;
                        addr = child(r.term())?;
                    }
                }
            }
        }
    }
    /// The page after the one the stack leads to, or `None` (the stack is then empty).
    fn next_page(&mut self) -> Result<Option<LeafPage<'a>>> {
        while let Some(top) = self.stack.last_mut() {
            let r = top.router;
            let next = if top.pos == TERM {
                r.first()
            } else {
                r.next(top.pos)
            };
            if r.valid(next) {
                top.pos = next;
                return self.descend_min(child(r.branch(next))?).map(Some);
            }
            self.stack.pop();
        }
        Ok(None)
    }
    /// The page before the one the stack leads to, or `None` (the stack is then empty).
    fn prev_page(&mut self) -> Result<Option<LeafPage<'a>>> {
        while let Some(top) = self.stack.last_mut() {
            if top.pos != TERM {
                let r = top.router;
                let prev = r.prev(top.pos);
                if prev >= 0 {
                    top.pos = prev;
                    return self.descend_max(child(r.branch(prev))?).map(Some);
                }
                if !r.term().is_null() {
                    top.pos = TERM;
                    return self.descend_max(child(r.term())?).map(Some);
                }
            }
            self.stack.pop();
        }
        Ok(None)
    }

    fn set_position(&mut self, pg: LeafPage<'a>, index: u32) -> Result<bool> {
        let rec = pg.record(index)?;
        self.key.clear();
        pg.append_key(self.alloc, &rec, &mut self.key)?;
        self.page = Some(pg);
        self.index = index;
        self.record = Some(rec);
        self.position = Position::Valid;
        Ok(true)
    }
    /// Positions at entry `index` of `pg`, or at the first entry of the pages after
    /// it when the page has no such entry (empty pages are passed over).
    fn settle_forward(&mut self, mut pg: LeafPage<'a>, mut index: u32) -> Result<bool> {
        while index >= pg.num_keys() {
            match self.next_page()? {
                Some(next) => {
                    pg = next;
                    index = 0;
                }
                None => {
                    self.reset(Position::End);
                    return Ok(false);
                }
            }
        }
        self.set_position(pg, index)
    }
    /// Positions at the last entry of `pg`, or of the nearest page before it that
    /// has one.
    fn settle_backward(&mut self, mut pg: LeafPage<'a>) -> Result<bool> {
        while pg.num_keys() == 0 {
            match self.prev_page()? {
                Some(prev) => pg = prev,
                None => {
                    self.reset(Position::Rend);
                    return Ok(false);
                }
            }
        }
        self.set_position(pg, pg.num_keys() - 1)
    }

    /// The page that owns `key` ([`route_to_page`]), with the path to it on the
    /// stack. "The page before this subtree" is the in-order predecessor of where
    /// the descent stands; if there is none the key is below every divider and the
    /// tree's first page is returned.
    fn route(&mut self, key: &[u8]) -> Result<LeafPage<'a>> {
        self.stack.clear();
        let mut addr = self.root;
        let mut depth = 0usize;
        loop {
            let r = match open_node(self.alloc, addr)? {
                Node::Page(pg) => {
                    let dtail = pg.divider().get(depth..).unwrap_or(&[]);
                    if cmp_path(&key[depth.min(key.len())..], dtail) == Ordering::Less {
                        return self.page_before();
                    }
                    return Ok(pg);
                }
                Node::Router(r) => r,
            };
            match with_router!(&r, |n| route_step(n, key, depth)) {
                Step::Descend {
                    child: next,
                    depth: d,
                    li,
                    ..
                } => {
                    self.push(r, li)?;
                    addr = child(next)?;
                    depth = d;
                }
                Step::TermPage(term) => {
                    self.push(r, TERM)?;
                    return page_at(self.alloc, term);
                }
                Step::MaxUnder { child: under, pos } => {
                    self.push(r, pos)?;
                    return self.descend_max(child(under)?);
                }
                Step::MaxHere => return self.descend_max(addr),
                Step::Fallback => return self.page_before(),
            }
        }
    }
    fn page_before(&mut self) -> Result<LeafPage<'a>> {
        match self.prev_page()? {
            Some(pg) => Ok(pg),
            None => self.descend_min(self.root),
        }
    }

    /// Positions at the first key. `Ok(false)` if the tree holds none.
    pub fn seek_begin(&mut self) -> Result<bool> {
        self.guarded(|c| {
            c.reset(Position::End);
            if c.root.is_null() {
                return Ok(false);
            }
            let pg = c.descend_min(c.root)?;
            c.settle_forward(pg, 0)
        })
    }
    /// Positions at the last key. `Ok(false)` (and the cursor before the first
    /// key) if the tree holds none.
    pub fn seek_last(&mut self) -> Result<bool> {
        self.guarded(|c| {
            c.reset(Position::Rend);
            if c.root.is_null() {
                return Ok(false);
            }
            let pg = c.descend_max(c.root)?;
            c.settle_backward(pg)
        })
    }
    /// Positions at the first key `>= key`. `Ok(false)` (cursor at end) if there
    /// is none.
    pub fn lower_bound(&mut self, key: &[u8]) -> Result<bool> {
        self.guarded(|c| {
            c.reset(Position::End);
            if c.root.is_null() {
                return Ok(false);
            }
            let pg = c.route(key)?;
            let index = pg.lower_bound(c.alloc, key)?;
            c.settle_forward(pg, index)
        })
    }
    /// Positions at the last key `<= key`: a floor lookup, **not**
    /// `std::map::upper_bound` (`docs/api/reference.md`). `Ok(false)` if there is
    /// none.
    pub fn upper_bound(&mut self, key: &[u8]) -> Result<bool> {
        if self.lower_bound(key)? {
            if self.key == key {
                return Ok(true);
            }
            return self.prev();
        }
        self.seek_last()
    }
    /// Positions at `key` if it is present (C++ `find`); otherwise leaves the
    /// cursor at end.
    pub fn find(&mut self, key: &[u8]) -> Result<bool> {
        if self.lower_bound(key)? && self.key == key {
            return Ok(true);
        }
        self.reset(Position::End);
        Ok(false)
    }
    /// Advances to the next key. From before the first key this is `seek_begin`;
    /// at end it stays there.
    // Named as the C++ cursor's method; it is fallible and lends its key, so it
    // cannot be `Iterator::next`.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<bool> {
        match self.position {
            Position::End => Ok(false),
            Position::Rend => self.seek_begin(),
            Position::Valid => self.guarded(|c| {
                let pg = c.page.ok_or_else(|| corrupt("cursor without a page"))?;
                c.settle_forward(pg, c.index + 1)
            }),
        }
    }
    /// Retreats to the previous key. From the end this is `seek_last`; before the
    /// first key it stays there.
    pub fn prev(&mut self) -> Result<bool> {
        match self.position {
            Position::Rend => Ok(false),
            Position::End => self.seek_last(),
            Position::Valid => self.guarded(|c| {
                let pg = c.page.ok_or_else(|| corrupt("cursor without a page"))?;
                if c.index > 0 {
                    return c.set_position(pg, c.index - 1);
                }
                match c.prev_page()? {
                    Some(prev) => c.settle_backward(prev),
                    None => {
                        c.reset(Position::Rend);
                        Ok(false)
                    }
                }
            }),
        }
    }
    /// Leaves the cursor after the last key.
    pub fn seek_end(&mut self) {
        self.reset(Position::End);
    }
    /// Leaves the cursor before the first key.
    pub fn seek_rend(&mut self) {
        self.reset(Position::Rend);
    }

    /// Whether the cursor is on an entry.
    pub fn is_valid(&self) -> bool {
        self.position == Position::Valid
    }
    pub fn is_end(&self) -> bool {
        self.position == Position::End
    }
    pub fn is_rend(&self) -> bool {
        self.position == Position::Rend
    }
    /// The key of the entry the cursor is on; empty when it is on none.
    pub fn key(&self) -> &[u8] {
        &self.key
    }

    fn current(&self) -> Result<Option<Value<'a>>> {
        match (&self.page, &self.record) {
            (Some(pg), Some(rec)) if self.position == Position::Valid => {
                stored_value(self.alloc, pg, rec).map(Some)
            }
            _ => Ok(None),
        }
    }
    /// The value of the entry the cursor is on: `None` when it is on none or the
    /// value is a subtree; [`Error::InvalidType`] for a typed value.
    pub fn value(&self) -> Result<Option<Cow<'a, [u8]>>> {
        match self.current()? {
            Some(v) => bytes_only(v),
            None => Ok(None),
        }
    }
    /// The value of whatever kind (C++ `value_any`, `subtree`).
    pub fn value_any(&self) -> Result<Option<Value<'a>>> {
        self.current()
    }
    /// Whether the entry's value is a subtree.
    pub fn is_subtree(&self) -> Result<bool> {
        Ok(matches!(self.current()?, Some(Value::Subtree(_))))
    }
    /// The nested tree, when the entry's value is one.
    pub fn subtree(&self) -> Result<Option<Tree<'a>>> {
        Ok(match self.current()? {
            Some(Value::Subtree(t)) => Some(t),
            _ => None,
        })
    }
    /// A point read through the cursor's tree; does not move the cursor (C++
    /// `cursor::get`).
    pub fn get(&self, key: &[u8]) -> Result<Option<Cow<'a, [u8]>>> {
        Tree {
            alloc: self.alloc,
            root: self.root,
        }
        .get(key)
    }
}

/// A Large Engine database (C++ `sal_art_ref::radix::database`): opened
/// read-only ([`Database::open_read_only`]) or for writing
/// ([`Database::open`], in [`crate::radix_engine_mut`]).
///
/// # Threads
///
/// A database opened for writing is shared by reference between threads
/// (`&Database` is `Send`: the database is `Sync`). Each thread has its own
/// session: [`Database::start_write_session`] for a writer,
/// [`Database::start_read_session`] for a reader that takes snapshots of roots
/// while writers commit. The compactor runs on a thread of its own, started at
/// open and joined at [`Database::close`] and on drop.
pub struct Database {
    pub(crate) alloc: Arc<Allocator>,
    /// The compactor thread of a database opened for writing.
    pub(crate) threads: Option<sal::BackgroundThreads>,
    /// The sync mode of a database opened for writing (see
    /// [`crate::radix_engine_mut`]); `None` when it is open read-only.
    writer: Option<sal::SyncType>,
    /// What the open found and did about it.
    pub(crate) recovered: crate::radix_engine_mut::RecoveryMode,
    closed: bool,
}

impl Database {
    /// Opens the database in `dir`, which a writer created and closed. Nothing
    /// in the directory is modified. Errors: see [`Allocator::open_read_only`];
    /// and [`Error::Unsupported`] when the store's `types.bin` names an object
    /// type that is not the Large Engine's.
    pub fn open_read_only(dir: impl AsRef<Path>) -> Result<Database> {
        let alloc = Allocator::open_read_only(dir)?;
        if let Some(types) = alloc.registered_types() {
            let unknown = types & !radix_type_ids::KNOWN_TYPES & !0b111;
            if unknown != 0 {
                return Err(Error::Unsupported(format!(
                    "the store was written with object types this reader does not know \
                     (type bits {unknown:#x}); it is not a Large Engine store of this format"
                )));
            }
        }
        // (a read-only open is refused unless the store was closed cleanly)
        alloc.set_prior_shutdown(sal::shutdown_record::PriorShutdown::Clean);
        Ok(Database {
            alloc: Arc::new(alloc),
            threads: None,
            writer: None,
            recovered: crate::radix_engine_mut::RecoveryMode::None,
            closed: false,
        })
    }
    /// [`Database::open_read_only`], reporting the limits of `cfg` in
    /// [`Allocator::storage`] (C++ `database::open(dir, read_only, cfg)`: its
    /// `usage()` answers for the configuration the opener gave). Nothing else
    /// of `cfg` applies to a store that is only read.
    pub fn open_read_only_with(
        dir: impl AsRef<Path>,
        cfg: &sal::RuntimeConfig,
    ) -> Result<Database> {
        let db = Self::open_read_only(dir)?;
        db.alloc.set_reported_limits(cfg);
        Ok(db)
    }
    pub(crate) fn from_writer(
        alloc: Arc<Allocator>,
        threads: Option<sal::BackgroundThreads>,
        sync: sal::SyncType,
        recovered: crate::radix_engine_mut::RecoveryMode,
    ) -> Database {
        Database {
            alloc,
            threads,
            writer: Some(sync),
            recovered,
            closed: false,
        }
    }
    pub(crate) fn writer_sync(&self) -> Option<sal::SyncType> {
        self.writer.filter(|_| !self.closed)
    }
    /// C++ `clean_close`: the background threads are stopped, the allocator
    /// flushes and closes, then the clean `shutdown` record is written.
    pub(crate) fn close_writer(&mut self) -> Result<()> {
        let Some(sync) = self.writer else {
            return Ok(());
        };
        if self.closed {
            return Ok(());
        }
        // stop_background_threads: joined before anything is closed
        let threads_ok = match self.threads.take() {
            Some(mut threads) => threads.stop(),
            None => true,
        };
        // Every session borrows the database, and this has it mutably: the
        // threads' handles were the only other owners of the allocator.
        let Some(alloc) = Arc::get_mut(&mut self.alloc) else {
            return Err(Error::InvalidArgument(
                "the allocator is still shared at close".into(),
            ));
        };
        alloc.close_in_place()?;
        self.closed = true;
        if !threads_ok {
            // A compactor that panicked may have left a segment half walked: the
            // store stays marked open, and the next open recovers it.
            return Err(Error::corrupt(
                "the compactor thread ended by a panic; the store was not marked clean",
            ));
        }
        sal::shutdown_record::mark_clean(self.alloc.dir(), sync)
    }
    /// The store's files (limits, statistics, root records). Objects are read
    /// through a session.
    pub fn allocator(&self) -> &Allocator {
        &self.alloc
    }
    /// C++ `database::health()`: the store's health figures, read passively
    /// (see [`sal::health`]): relaxed loads of atomics in the mapped header and
    /// `session_ops.bin`; no segment is read (but, with a wait since sealing
    /// set, the close time in the footer of each segment that is over its
    /// threshold: [`sal::Allocator::set_compact_min_sealed_ms`]), no lock
    /// taken, nothing allocated, the filesystem not asked. Any thread, while
    /// writers and the compactor run.
    pub fn health(&self) -> sal::StoreHealth {
        self.alloc.health()
    }
    /// C++ `database::set_compact_thresholds`: changes the compaction thresholds
    /// of an open store, in MiB of freed space (0..=32, the segment size; the
    /// largest value: only a segment that is wholly freed). Out of range:
    /// [`sal::Error::InvalidArgument`], nothing changed. Any thread, while the
    /// compactor runs; in force from the compactor's next pass and in the
    /// health figures at once. See [`sal::Allocator::set_compact_thresholds`].
    pub fn set_compact_thresholds(&self, unpinned_mb: u32, pinned_mb: u32) -> sal::Result<()> {
        self.alloc.set_compact_thresholds(unpinned_mb, pinned_mb)
    }
    /// The compactor takes a segment that is over its threshold only when it
    /// has been sealed for `ms` milliseconds at least (0, the default: no
    /// wait). A setting of this open, not stored. See
    /// [`sal::Allocator::set_compact_min_sealed_ms`].
    pub fn set_compact_min_sealed_ms(&self, ms: u64) -> sal::Result<()> {
        self.alloc.set_compact_min_sealed_ms(ms)
    }
    /// The wait since sealing in force, milliseconds.
    pub fn compact_min_sealed_ms(&self) -> u64 {
        self.alloc.compact_min_sealed_ms()
    }
    /// The Rust-only hybrid compaction policy's process-memory configuration.
    pub fn hybrid_compaction_config(&self) -> sal::HybridCompactionConfig {
        self.alloc.hybrid_compaction_config()
    }
    /// Change the Rust-only hybrid compaction policy's process-memory
    /// configuration. See [`sal::Allocator::set_hybrid_compaction_config`].
    pub fn set_hybrid_compaction_config(
        &self,
        cfg: sal::HybridCompactionConfig,
    ) -> sal::Result<()> {
        self.alloc.set_hybrid_compaction_config(cfg)
    }
    /// Force defragmentation: pack all live objects into contiguous segments at
    /// the head of the file and truncate the free tail. Requires a quiescent
    /// store (no open read/write sessions). See [`sal::Allocator::force_defrag`].
    pub fn force_defrag(&self) -> sal::Result<sal::DefragStats> {
        self.alloc.force_defrag()
    }
    /// Changes the read cache's settings of the open store (whether reads are
    /// sampled, the window, the pinned cache's size). See
    /// [`sal::Allocator::set_read_cache_settings`].
    pub fn set_read_cache_settings(&self, settings: sal::ReadCacheSettings) -> sal::Result<()> {
        self.alloc.set_read_cache_settings(settings)
    }
    /// The read cache's settings in force.
    pub fn read_cache_settings(&self) -> sal::ReadCacheSettings {
        self.alloc.read_cache_settings()
    }
    /// The read cache's totals since the store was created.
    pub fn read_cache_totals(&self) -> sal::CacheTotals {
        self.alloc.read_cache_totals()
    }
    /// Addresses queued for promotion and not yet looked at by the compactor.
    pub fn read_cache_backlog(&self) -> u64 {
        self.alloc.read_cache_backlog()
    }
    /// Whether pinned segments are also locked into memory (off at open).
    /// See [`sal::Allocator::set_mlock_pinned`].
    pub fn set_mlock_pinned(&self, on: bool) {
        self.alloc.set_mlock_pinned(on)
    }
    /// C++ `pending_releases()`: references that wait to be given up by the
    /// release thread. 0: a count of the store's objects is exact.
    pub fn pending_releases(&self) -> u64 {
        self.alloc.pending_releases()
    }
    /// C++ `wait_for_compactor(timeout)` (which waits for the release thread,
    /// not for the compactor): true when nothing is pending.
    pub fn wait_for_releases(&self, timeout: std::time::Duration) -> bool {
        self.alloc.wait_for_releases(timeout)
    }
    /// The deferred releases' counters.
    pub fn release_stats(&self) -> sal::ReleaseStats {
        self.alloc.release_stats()
    }
    /// C++ `database::compact_thresholds()`: the thresholds in force, MiB:
    /// `(unpinned_mb, pinned_mb)`.
    pub fn compact_thresholds(&self) -> (u32, u32) {
        self.alloc.compact_thresholds()
    }
    /// C++ `database::health_segments()`: the meta of the first `out.len()`
    /// segments, for a map of the segments. Returns how many were written.
    pub fn health_segments(&self, out: &mut [sal::SegmentHealth]) -> usize {
        self.alloc.health_segments(out)
    }
    /// A handle that samples the same figures without this value (and without
    /// whatever lock its owner keeps it behind): for a sampler thread. It
    /// answers `None` once the database has been dropped.
    pub fn health_reader(&self) -> sal::HealthReader {
        self.alloc.health_reader()
    }
    /// C++ `start_read_session`.
    ///
    /// On a database opened read-only the session reads the roots directly
    /// ([`ReadSession::get_root`], [`ReadSession::create_cursor`]). On a database
    /// opened for writing it takes snapshots of roots
    /// ([`ReadSession::snapshot`]) that stay as they were while writers commit;
    /// the session then is one of the allocator's 64 (it is taken at the first
    /// snapshot, which is where running out of them is reported).
    pub fn start_read_session(&self) -> ReadSession<'_> {
        ReadSession {
            db: self,
            ses: None,
            snapshots: Snapshots::default(),
        }
    }
    /// Root `index` (0..=1023) as committed, of a database opened read-only.
    ///
    /// A database opened for writing is read through a session
    /// ([`Database::start_read_session`], or the write session): its objects
    /// move and its segments are reused while it is open, and only a session
    /// holds what keeps a reader safe from that.
    pub fn root(&self, index: u32) -> Result<Tree<'_>> {
        let Some(alloc) = self.alloc.read_only_reader() else {
            return Err(Error::InvalidArgument(
                "a database opened for writing is read through a session".into(),
            ));
        };
        let root = self.alloc.get_root(index)?;
        if !root.is_null() && root.is_reserved() {
            return Err(corrupt("a root record holds a reserved address"));
        }
        Ok(Tree { alloc, root })
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        // A writer that is dropped closes cleanly, as the C++ destructors do;
        // unless the thread is unwinding from a panic, which may have left a write
        // half done: the store then stays marked open and the next read-write
        // owner recovers it. The background threads are stopped and joined
        // either way.
        if !std::thread::panicking() {
            let _ = self.close_writer();
        } else if let Some(mut threads) = self.threads.take() {
            threads.stop();
        }
    }
}

/// A root as it was when it was taken ([`ReadSession::snapshot`],
/// [`crate::WriteSession::get_root`]): the tree stays as it is while writers go
/// on, because the snapshot holds a reference to its root. Give it back to the
/// session it came from (`release_snapshot`); the session releases what is left
/// when it ends.
#[derive(Debug)]
pub struct Snapshot {
    slot: usize,
    root: PtrAddress,
}
impl Snapshot {
    /// The address of the snapshot's root node; null for an empty tree.
    pub fn root_address(&self) -> PtrAddress {
        self.root
    }
}

/// The snapshots a session holds: each owns one reference to its root.
#[derive(Default)]
pub(crate) struct Snapshots {
    roots: Vec<Option<PtrAddress>>,
}
impl Snapshots {
    /// Takes over the caller's reference to `root`.
    pub(crate) fn register(&mut self, root: PtrAddress) -> Snapshot {
        let slot = match self.roots.iter().position(Option::is_none) {
            Some(slot) => slot,
            None => {
                self.roots.push(None);
                self.roots.len() - 1
            }
        };
        self.roots[slot] = Some(root);
        Snapshot { slot, root }
    }
    /// The root of `snapshot` if it is one of this set's.
    pub(crate) fn holds(&self, snapshot: &Snapshot) -> bool {
        self.roots.get(snapshot.slot).copied().flatten() == Some(snapshot.root)
    }
    pub(crate) fn release(
        &mut self,
        ses: &mut AllocatorSession<'_>,
        snapshot: Snapshot,
    ) -> Result<()> {
        if !self.holds(&snapshot) {
            return Err(Error::InvalidArgument(
                "the snapshot is not one of this session's".into(),
            ));
        }
        self.roots[snapshot.slot] = None;
        if !snapshot.root.is_null() {
            ses.release(snapshot.root)?;
        }
        Ok(())
    }
    pub(crate) fn release_all(&mut self, ses: &mut AllocatorSession<'_>) -> Result<()> {
        let mut first = Ok(());
        for slot in 0..self.roots.len() {
            if let Some(root) = self.roots[slot].take() {
                if !root.is_null() {
                    let r = ses.release(root);
                    if first.is_ok() {
                        first = r;
                    }
                }
            }
        }
        first
    }
}

/// C++ `read_session`: a reader's handle on the database.
///
/// # On a database opened for writing
///
/// The session takes snapshots ([`ReadSession::snapshot`]): a root with a
/// reference held, which reads the same whatever writers commit afterwards and
/// whatever the compactor moves. A snapshot is read through
/// [`ReadSession::snapshot_tree`]; the tree, its cursors and the keys and values
/// they give are **borrowed from the session**: they are valid while the
/// session's read lock is held, and the lock is given back only by the calls
/// that take the session mutably (`snapshot`, `release_snapshot`, `refresh`).
/// Nothing is copied except a value stored in several allocations.
///
/// Releasing a snapshot from a reader thread is safe while writers run: the
/// reference count is an atomic, and when the snapshot held the last reference
/// to something (the writer has moved on), that is destroyed here, on the
/// reader's thread.
///
/// A session is used by one thread at a time (it is `Send`, not `Sync`).
pub struct ReadSession<'a> {
    db: &'a Database,
    /// The allocator session of a reader of a database opened for writing,
    /// taken at the first snapshot.
    ses: Option<AllocatorSession<'a>>,
    snapshots: Snapshots,
}
impl<'a> ReadSession<'a> {
    /// A cursor over root `index` of a database opened read-only.
    pub fn create_cursor(&self, index: u32) -> Result<Cursor<'a>> {
        Ok(self.db.root(index)?.cursor())
    }
    /// Root `index` as a tree, of a database opened read-only.
    pub fn get_root(&self, index: u32) -> Result<Tree<'a>> {
        self.db.root(index)
    }

    fn session(&mut self) -> Result<&mut AllocatorSession<'a>> {
        if self.ses.is_none() {
            if self.db.alloc.read_only() {
                return Err(Error::InvalidArgument(
                    "a database opened read-only has no snapshots: read its roots \
                     (ReadSession::get_root)"
                        .into(),
                ));
            }
            let alloc: &'a Allocator = &self.db.alloc;
            let mut ses = AllocatorSession::new_of_kind(alloc, sal::SessionKind::Read)?;
            // C++ `read_session`: dropping a snapshot must never run the dead
            // lineage's teardown on the reader's thread: every last reference
            // this session gives up goes to the release thread
            ses.set_defer_destroy(true);
            self.ses = Some(ses);
        }
        Ok(self.ses.as_mut().expect("just made"))
    }
    /// C++ `get_root(index)`: root `index` as committed now, held: it reads the
    /// same from here on.
    pub fn snapshot(&mut self, index: u32) -> Result<Snapshot> {
        Ok(self.snapshot_versioned(index)?.0)
    }
    /// As [`ReadSession::snapshot`], with the number of the commit that
    /// published the root (0 for a root never committed). The two are read
    /// together: the snapshot is the tree that commit published.
    pub fn snapshot_versioned(&mut self, index: u32) -> Result<(Snapshot, u64)> {
        let ses = self.session()?;
        // nothing read before this call is still borrowed: let go of what the
        // compactor emptied meanwhile
        ses.refresh_read_lock();
        let (root, version) = ses.get_root_versioned(index)?;
        Ok((self.snapshots.register(root), version))
    }
    /// The tree of a snapshot, for reading. Borrowed from the session: see the
    /// type's documentation for how long what is read stays valid.
    pub fn snapshot_tree(&self, snapshot: &Snapshot) -> Result<Tree<'_>> {
        let Some(ses) = self.ses.as_ref().filter(|_| self.snapshots.holds(snapshot)) else {
            return Err(Error::InvalidArgument(
                "the snapshot is not one of this session's".into(),
            ));
        };
        Ok(Tree::new(ses.reader(), snapshot.root))
    }
    /// Gives a snapshot back. When it held the last reference to its tree, the
    /// tree's objects that nothing else reaches are destroyed (on this thread).
    /// The session's read lock is given back.
    pub fn release_snapshot(&mut self, snapshot: Snapshot) -> Result<()> {
        let Some(ses) = self.ses.as_mut() else {
            return Err(Error::InvalidArgument(
                "the snapshot is not one of this session's".into(),
            ));
        };
        let r = self.snapshots.release(ses, snapshot);
        ses.release_read_lock();
        r
    }
    /// Gives the session's read lock back (it is taken again by the next read).
    /// A reader that keeps a snapshot for long calls this between reads, so that
    /// segments the compactor has emptied can be reused.
    pub fn refresh(&mut self) {
        if let Some(ses) = self.ses.as_mut() {
            ses.release_read_lock();
        }
    }
    /// Ends the session: releases the snapshots still held. Dropping the session
    /// does the same and cannot report an error.
    pub fn finish(mut self) -> Result<()> {
        self.finish_impl()
    }
    fn finish_impl(&mut self) -> Result<()> {
        let Some(mut ses) = self.ses.take() else {
            return Ok(());
        };
        let released = self.snapshots.release_all(&mut ses);
        released.and(ses.finish())
    }
}
impl Drop for ReadSession<'_> {
    fn drop(&mut self) {
        let _ = self.finish_impl();
    }
}

const _: () = assert!(NULL_PTR_ADDRESS.0 == SmartAddress::NULL.raw);

// What may cross threads, checked by the compiler. The database is shared by
// reference. A session belongs to one thread at a time but may be handed to
// another (`Send`, not `Sync`: its read-lock state is a `Cell` in
// `sal::AllocatorSession`). A tree or cursor borrowed from a session may be read
// from several threads at once while the borrow lasts: the session's read lock
// is held for as long, and reading needs nothing else. A transaction stays on
// the thread that started it (it holds the root's write mutex, a `MutexGuard`).
const _: fn() = || {
    fn send_and_sync<T: Send + Sync>() {}
    fn send<T: Send>() {}
    send_and_sync::<Database>();
    send::<ReadSession<'static>>();
    send::<crate::WriteSession<'static>>();
    send_and_sync::<Tree<'static>>();
    send_and_sync::<Cursor<'static>>();
    send_and_sync::<Snapshot>();
};
