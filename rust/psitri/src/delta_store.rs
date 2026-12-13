//! `psitri::delta_store` and `psitri::pooled_delta_store`
//! (`<psitri/transactions.hpp>`): the changes of one transaction, in key order.
//!
//! # What is the same as the C++
//!
//! * `put`, `erase` (a removal is an entry, a *tombstone*, not an absence),
//!   `find`, `empty`, `size`;
//! * [`DeltaStore::freeze`]: the contents at one moment, unaffected by later
//!   writes, in constant time;
//! * [`DeltaStore::save`] / [`DeltaStore::restore`] / [`DeltaStore::at`]: a
//!   mark the contents can be returned to, and the contents as they were at a
//!   mark, which is what savepoints are made of;
//! * [`DeltaStore::bytes`] grows with every write, is not lowered by a
//!   rollback, and is zero after `clear`;
//! * `clear` and `drop_contents`.
//!
//! # What is different, and why
//!
//! The C++ keeps the entries in an adaptive radix tree (`art::art_map`) inside
//! one region of memory (`art::heap_arena`); a view is the region's address and
//! a root offset, and it is valid "until the store is cleared". A copy-on-write
//! sequence number, bumped by `freeze` and `save`, keeps entries written later
//! from overwriting the ones a view can see.
//!
//! Here the entries are in a balanced binary tree (AVL) whose nodes are
//! reference-counted (`Arc`) and never changed while anything else can reach
//! them: a write changes a node in place when the store is its only owner and
//! copies it otherwise (`Arc::make_mut`). That is the same rule as the C++
//! sequence number, decided per node by the reference count. A view or a mark
//! is a reference to a root, so:
//!
//! * a [`View`] and a [`Mark`] own what they show. They stay valid, and stay
//!   what they were, after `restore`, `drop_contents` **and `clear`**: the C++
//!   rule "must not be used after the store is cleared" has become "can be".
//!   Nothing is borrowed, so a cursor over a view can be held while the
//!   transaction is written to, as the C++ allows;
//! * a store, its views and its marks are `Send` and `Sync` (the C++ hands a
//!   pooled store back on whichever thread destroys it);
//! * there is no region. `bytes()` counts what the store has allocated since
//!   it was last cleared (entries, and nodes copied because a view shared
//!   them); `bytes_held()` is the most `bytes()` has ever been, which is what
//!   the idle-store rule of the pool asks about. The C++ limit of 4 GiB per
//!   store is gone; a single value is still limited to 4 GiB - 1 as there;
//! * a [`Mark`] is not two integers that can be copied about: it holds a
//!   reference, is `Clone`, and its `Default` is the mark of an empty store.
//!
//! The order of iteration, what `find` returns and what every view shows are
//! the same; `tests/transactions.rs` and `tests/merged_cursor.rs` hold them to
//! a `BTreeMap`, and `tests/delta_interop.rs` to the C++.
//!
//! Not measured: the C++ chose its structure for speed (one bump allocation
//! per entry). This one allocates twice per new key and once per replaced
//! value.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::sync::Arc;

/// One changed key as it is read: a new value, or a removal.
/// (C++ `detail::delta_entry`: `removed`, `size`, `value()`.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeltaEntry<'a> {
    /// The key was removed; `value()` is empty.
    pub removed: bool,
    value: &'a [u8],
}
impl<'a> DeltaEntry<'a> {
    /// The new value; empty for a removal.
    pub fn value(&self) -> &'a [u8] {
        self.value
    }
    /// The length of the value.
    pub fn size(&self) -> u32 {
        self.value.len() as u32
    }
}

#[derive(Clone)]
struct Node {
    left: Link,
    right: Link,
    /// The key followed by the value: one allocation, shared by the copies of
    /// this node.
    data: Arc<[u8]>,
    key_len: u32,
    removed: bool,
    height: u8,
}
type Link = Option<Arc<Node>>;

/// What a node costs in `bytes()`, beside its key and value.
const NODE_BYTES: u64 = std::mem::size_of::<Node>() as u64 + 16;

impl Node {
    fn key(&self) -> &[u8] {
        &self.data[..self.key_len as usize]
    }
    fn entry(&self) -> DeltaEntry<'_> {
        DeltaEntry {
            removed: self.removed,
            value: &self.data[self.key_len as usize..],
        }
    }
}

fn height(link: &Link) -> i32 {
    link.as_ref().map_or(0, |n| n.height as i32)
}
fn update(node: &mut Node) {
    node.height = (1 + height(&node.left).max(height(&node.right))) as u8;
}
/// `Arc::make_mut`, counting the copy when one is made.
fn unique<'a>(arc: &'a mut Arc<Node>, bytes: &mut u64) -> &'a mut Node {
    if Arc::get_mut(arc).is_none() {
        *bytes += NODE_BYTES;
    }
    Arc::make_mut(arc)
}
fn data_of(key: &[u8], value: &[u8]) -> Arc<[u8]> {
    let mut data = Vec::with_capacity(key.len() + value.len());
    data.extend_from_slice(key);
    data.extend_from_slice(value);
    data.into()
}

//      y            x
//     / \          / \
//    x   c   →    a   y
//   / \              / \
//  a   b            b   c
fn rotate_right(slot: &mut Arc<Node>, bytes: &mut u64) {
    let y = unique(slot, bytes);
    let mut x_arc = y.left.take().expect("rotate_right needs a left child");
    let x = unique(&mut x_arc, bytes);
    y.left = x.right.take();
    update(y);
    std::mem::swap(slot, &mut x_arc); // slot is x; x_arc is y
    let x = Arc::get_mut(slot).expect("made unique above");
    x.right = Some(x_arc);
    update(x);
}
fn rotate_left(slot: &mut Arc<Node>, bytes: &mut u64) {
    let x = unique(slot, bytes);
    let mut y_arc = x.right.take().expect("rotate_left needs a right child");
    let y = unique(&mut y_arc, bytes);
    x.right = y.left.take();
    update(x);
    std::mem::swap(slot, &mut y_arc); // slot is y; y_arc is x
    let y = Arc::get_mut(slot).expect("made unique above");
    y.left = Some(y_arc);
    update(y);
}
/// Restores the AVL balance at `slot`, whose node is unique, after one of its
/// subtrees grew by one level.
fn rebalance(slot: &mut Arc<Node>, bytes: &mut u64) {
    let node = Arc::get_mut(slot).expect("the caller made the node unique");
    update(node);
    let balance = height(&node.left) - height(&node.right);
    if balance > 1 {
        let left = node.left.as_mut().expect("left-heavy");
        if height(&left.left) < height(&left.right) {
            rotate_left(left, bytes);
        }
        rotate_right(slot, bytes);
    } else if balance < -1 {
        let right = node.right.as_mut().expect("right-heavy");
        if height(&right.right) < height(&right.left) {
            rotate_right(right, bytes);
        }
        rotate_left(slot, bytes);
    }
}
/// Writes the entry; true if the key is new.
fn insert(link: &mut Link, key: &[u8], removed: bool, value: &[u8], bytes: &mut u64) -> bool {
    if link.is_none() {
        *bytes += NODE_BYTES + (key.len() + value.len()) as u64;
        *link = Some(Arc::new(Node {
            left: None,
            right: None,
            data: data_of(key, value),
            key_len: key.len() as u32,
            removed,
            height: 1,
        }));
        return true;
    }
    let slot = link.as_mut().expect("checked above");
    let node = unique(slot, bytes);
    let added = match key.cmp(node.key()) {
        Ordering::Less => insert(&mut node.left, key, removed, value, bytes),
        Ordering::Greater => insert(&mut node.right, key, removed, value, bytes),
        Ordering::Equal => {
            *bytes += (key.len() + value.len()) as u64;
            node.data = data_of(key, value);
            node.removed = removed;
            return false;
        }
    };
    if added {
        rebalance(slot, bytes);
    }
    added
}
fn find<'a>(mut link: &'a Link, key: &[u8]) -> Option<DeltaEntry<'a>> {
    while let Some(node) = link {
        link = match key.cmp(node.key()) {
            Ordering::Less => &node.left,
            Ordering::Greater => &node.right,
            Ordering::Equal => return Some(node.entry()),
        };
    }
    None
}

/// A value does not fit a change store (C++ `std::length_error`: "value too
/// large for a transaction delta").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValueTooLarge;
impl std::fmt::Display for ValueTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("value too large for a transaction delta")
    }
}
impl std::error::Error for ValueTooLarge {}

/// C++ `psitri::delta_store`: the changes of one transaction, in key order.
/// See the module documentation for what differs from the C++.
#[derive(Default)]
pub struct DeltaStore {
    root: Link,
    size: u32,
    bytes: u64,
    held: u64,
}

/// C++ `delta_store::mark`: a point the contents can be returned to. It holds
/// the contents as they were; `Mark::default()` is the mark of an empty store.
#[derive(Clone, Default)]
pub struct Mark {
    root: Link,
    size: u32,
}
impl Mark {
    /// How many keys the store held at the mark.
    pub fn size(&self) -> u32 {
        self.size
    }
}
impl std::fmt::Debug for Mark {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Mark({} keys)", self.size)
    }
}

impl DeltaStore {
    /// C++ `delta_store(initial_bytes)`: there is no region to size here.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records `value` as the new value of `key`.
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), ValueTooLarge> {
        if value.len() as u64 > u32::MAX as u64 {
            return Err(ValueTooLarge);
        }
        self.write(key, false, value);
        Ok(())
    }
    /// Records that `key` is removed.
    pub fn erase(&mut self, key: &[u8]) {
        self.write(key, true, &[]);
    }
    fn write(&mut self, key: &[u8], removed: bool, value: &[u8]) {
        if insert(&mut self.root, key, removed, value, &mut self.bytes) {
            self.size += 1;
        }
        self.held = self.held.max(self.bytes);
    }
    /// The change recorded for `key`, if there is one.
    pub fn find(&self, key: &[u8]) -> Option<DeltaEntry<'_>> {
        find(&self.root, key)
    }

    /// The contents as they are now, unaffected by later writes.
    pub fn freeze(&self) -> View {
        View {
            root: self.root.clone(),
        }
    }

    pub fn empty(&self) -> bool {
        self.size == 0
    }
    /// How many keys have a change recorded (removals included).
    pub fn size(&self) -> u32 {
        self.size
    }

    /// A point the contents can be returned to.
    pub fn save(&self) -> Mark {
        Mark {
            root: self.root.clone(),
            size: self.size,
        }
    }
    /// Returns the contents to what they were at `mark`.
    pub fn restore(&mut self, mark: &Mark) {
        self.root = mark.root.clone();
        self.size = mark.size;
    }
    /// The contents as they were at `mark`.
    pub fn at(&self, mark: &Mark) -> View {
        View {
            root: mark.root.clone(),
        }
    }

    /// Bytes allocated for the contents since the store was last cleared.
    /// Rolling back does not lower it; clearing does.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
    /// The most [`DeltaStore::bytes`] has been (the C++ reports the size of the
    /// region it holds on to; see the module documentation).
    pub fn bytes_held(&self) -> u64 {
        self.held
    }

    /// Forgets the contents. Views and marks taken earlier stay readable.
    pub fn clear(&mut self) {
        self.root = None;
        self.size = 0;
        self.bytes = 0;
    }
    /// C++ `drop_contents()`: forgets the contents "but keeps their memory, so
    /// that views frozen earlier can still be read". Views own what they show
    /// here, so this differs from `clear` only in leaving `bytes()` as it is.
    pub fn drop_contents(&mut self) {
        self.root = None;
        self.size = 0;
    }
}

/// C++ `delta_store::view`: the contents of a store at one moment. Later
/// changes to the store do not show through it. It owns what it shows.
#[derive(Clone, Default)]
pub struct View {
    root: Link,
}

impl View {
    /// An iterator on the first entry.
    pub fn begin(&self) -> Iter {
        let mut it = self.end();
        let mut link = &self.root;
        while let Some(node) = link {
            it.path.push(node.clone());
            link = &node.left;
        }
        it
    }
    /// The iterator after the last entry.
    pub fn end(&self) -> Iter {
        Iter {
            root: self.root.clone(),
            path: Vec::new(),
        }
    }
    /// The first entry with key `>= key`.
    pub fn at_or_after(&self, key: &[u8]) -> Iter {
        let mut it = self.end();
        let mut link = &self.root;
        while let Some(node) = link {
            it.path.push(node.clone());
            link = match key.cmp(node.key()) {
                Ordering::Less => &node.left,
                Ordering::Greater => &node.right,
                Ordering::Equal => return it,
            };
        }
        // The nodes the descent left to the right of are below the key.
        while it.path.last().is_some_and(|n| n.key() < key) {
            it.path.pop();
        }
        it
    }
    /// The first entry with key `> key`.
    pub fn after(&self, key: &[u8]) -> Iter {
        let mut it = self.at_or_after(key);
        if !it.is_end() && it.key() == key {
            it.advance();
        }
        it
    }
    /// The change recorded for `key`, if there is one.
    pub fn find(&self, key: &[u8]) -> Option<DeltaEntry<'_>> {
        find(&self.root, key)
    }
    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }
    /// Calls `f` with every entry in key order.
    pub fn for_each(&self, mut f: impl FnMut(&[u8], DeltaEntry<'_>)) {
        let mut it = self.begin();
        while !it.is_end() {
            f(it.key(), it.value());
            it.advance();
        }
    }
}

/// C++ `delta_store::iterator` (`art::art_iterator`): a position in a view, or
/// its end. `++it` is [`Iter::advance`]; `--it` is [`Iter::retreat`], which
/// says whether there was an entry to go back to (the C++ compares with
/// `begin()` first).
#[derive(Clone, Default)]
pub struct Iter {
    root: Link,
    /// The nodes from the root to the current one; empty at the end.
    path: Vec<Arc<Node>>,
}

impl Iter {
    /// After the last entry (C++ `it == view.end()`).
    pub fn is_end(&self) -> bool {
        self.path.is_empty()
    }
    /// The key of the entry. Empty at the end.
    pub fn key(&self) -> &[u8] {
        self.path.last().map_or(&[], |n| n.key())
    }
    /// The entry (C++ `it.value()`). A removal at the end.
    pub fn value(&self) -> DeltaEntry<'_> {
        self.path.last().map_or(
            DeltaEntry {
                removed: true,
                value: &[],
            },
            |n| n.entry(),
        )
    }
    /// Moves to the next entry; false when that is the end.
    pub fn advance(&mut self) -> bool {
        let Some(current) = self.path.last() else {
            return false;
        };
        if let Some(right) = current.right.clone() {
            let mut link = Some(right);
            while let Some(node) = link {
                link = node.left.clone();
                self.path.push(node);
            }
            return true;
        }
        // Up, until the step up is from a left child.
        loop {
            let child = self.path.pop().expect("the path is not empty");
            match self.path.last() {
                None => return false,
                Some(parent) => {
                    if parent.left.as_ref().is_some_and(|l| Arc::ptr_eq(l, &child)) {
                        return true;
                    }
                }
            }
        }
    }
    /// Moves to the previous entry. False, and the iterator where it was, when
    /// it is on the first entry (or the view is empty).
    pub fn retreat(&mut self) -> bool {
        let Some(current) = self.path.last() else {
            // from the end: the last entry
            let mut link = self.root.clone();
            while let Some(node) = link {
                link = node.right.clone();
                self.path.push(node);
            }
            return !self.path.is_empty();
        };
        if let Some(left) = current.left.clone() {
            let mut link = Some(left);
            while let Some(node) = link {
                link = node.right.clone();
                self.path.push(node);
            }
            return true;
        }
        // Up, until the step up is from a right child; if there is no such
        // step this is the first entry.
        for i in (1..self.path.len()).rev() {
            let (parent, child) = (&self.path[i - 1], &self.path[i]);
            if parent.right.as_ref().is_some_and(|r| Arc::ptr_eq(r, child)) {
                self.path.truncate(i);
                return true;
            }
        }
        false
    }
}

// ── the pool ───────────────────────────────────────────────────────────────────

/// `detail::max_idle_delta_bytes`: a store that grew beyond this is freed, not
/// kept idle.
pub const MAX_IDLE_DELTA_BYTES: u64 = 8 << 20;

thread_local! {
    // Stores are kept per thread and handed out one per live transaction.
    static IDLE_DELTA_STORES: RefCell<Vec<DeltaStore>> = const { RefCell::new(Vec::new()) };
}

/// `detail::take_delta_store`.
pub(crate) fn take_delta_store() -> DeltaStore {
    IDLE_DELTA_STORES
        .try_with(|idle| idle.borrow_mut().pop())
        .ok()
        .flatten()
        .unwrap_or_default()
}
/// `detail::give_delta_store`.
pub(crate) fn give_delta_store(mut store: DeltaStore) {
    if store.bytes_held() > MAX_IDLE_DELTA_BYTES {
        return;
    }
    store.clear();
    // (the thread may be ending: then the store is simply freed)
    let _ = IDLE_DELTA_STORES.try_with(|idle| idle.borrow_mut().push(store));
}

/// C++ `psitri::pooled_delta_store`: a [`DeltaStore`] taken from the calling
/// thread's idle stores and handed back, cleared, to the thread that drops
/// this. For an embedder that keeps changes aside itself instead of through
/// the transaction types. Dereferences to the store.
///
/// The C++ pools stores because each holds on to its region. A cleared store
/// holds nothing here, so the pool saves next to nothing; the type is
/// kept so that code written against the C++ reads the same.
pub struct PooledDeltaStore {
    store: Option<DeltaStore>,
}
impl PooledDeltaStore {
    pub fn new() -> Self {
        PooledDeltaStore {
            store: Some(take_delta_store()),
        }
    }
}
impl Default for PooledDeltaStore {
    fn default() -> Self {
        Self::new()
    }
}
impl std::ops::Deref for PooledDeltaStore {
    type Target = DeltaStore;
    fn deref(&self) -> &DeltaStore {
        self.store.as_ref().expect("present until dropped")
    }
}
impl std::ops::DerefMut for PooledDeltaStore {
    fn deref_mut(&mut self) -> &mut DeltaStore {
        self.store.as_mut().expect("present until dropped")
    }
}
impl Drop for PooledDeltaStore {
    fn drop(&mut self) {
        if let Some(store) = self.store.take() {
            give_delta_store(store);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn check_balanced(link: &Link) -> i32 {
        match link {
            None => 0,
            Some(n) => {
                let (l, r) = (check_balanced(&n.left), check_balanced(&n.right));
                assert!((l - r).abs() <= 1, "unbalanced");
                assert_eq!(n.height as i32, 1 + l.max(r));
                if let Some(left) = &n.left {
                    assert!(left.key() < n.key());
                }
                if let Some(right) = &n.right {
                    assert!(right.key() > n.key());
                }
                1 + l.max(r)
            }
        }
    }

    fn contents(view: &View) -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        let mut m = BTreeMap::new();
        view.for_each(|k, e| {
            m.insert(k.to_vec(), (!e.removed).then(|| e.value().to_vec()));
        });
        m
    }

    #[test]
    fn sorted_inserts_stay_balanced_and_iterate_both_ways() {
        let mut s = DeltaStore::new();
        for i in 0..2000u32 {
            s.put(&i.to_be_bytes(), &i.to_le_bytes()).unwrap();
        }
        assert_eq!(s.size(), 2000);
        check_balanced(&s.root);
        let v = s.freeze();
        let mut it = v.begin();
        for i in 0..2000u32 {
            assert_eq!(it.key(), i.to_be_bytes());
            assert_eq!(it.advance(), i != 1999);
        }
        assert!(it.is_end());
        for i in (0..2000u32).rev() {
            assert!(it.retreat());
            assert_eq!(it.key(), i.to_be_bytes());
        }
        assert!(!it.retreat());
        assert_eq!(it.key(), 0u32.to_be_bytes());
        let mut empty = View::default().end();
        assert!(!empty.retreat());
        assert!(!empty.advance());
    }

    #[test]
    fn views_and_marks_do_not_change() {
        let mut s = DeltaStore::new();
        let mut model = BTreeMap::new();
        let mut frozen = Vec::new();
        let mut x = 12345u64;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for round in 0..40 {
            frozen.push((s.freeze(), s.save(), model.clone()));
            for _ in 0..50 {
                let key = format!("k{}", rnd() % 200).into_bytes();
                if rnd() % 4 == 0 {
                    s.erase(&key);
                    model.insert(key, None);
                } else {
                    let value = format!("v{round}-{}", rnd() % 1000).into_bytes();
                    s.put(&key, &value).unwrap();
                    model.insert(key, Some(value));
                }
            }
            check_balanced(&s.root);
            assert_eq!(s.size() as usize, model.len());
        }
        assert_eq!(contents(&s.freeze()), model);
        for (view, mark, expected) in &frozen {
            assert_eq!(&contents(view), expected);
            assert_eq!(&contents(&s.at(mark)), expected);
            assert_eq!(mark.size() as usize, expected.len());
        }
        // bounds
        let v = s.freeze();
        for probe in 0..220 {
            let key = format!("k{probe}").into_bytes();
            let it = v.at_or_after(&key);
            let want = model.range(key.clone()..).next();
            assert_eq!(it.is_end(), want.is_none());
            if let Some((k, _)) = want {
                assert_eq!(it.key(), &k[..]);
            }
            let it = v.after(&key);
            let want = model
                .range((
                    std::ops::Bound::Excluded(key.clone()),
                    std::ops::Bound::Unbounded,
                ))
                .next();
            assert_eq!(it.is_end(), want.is_none());
            if let Some((k, _)) = want {
                assert_eq!(it.key(), &k[..]);
            }
            assert_eq!(
                v.find(&key)
                    .map(|e| (!e.removed).then(|| e.value().to_vec())),
                model.get(&key).cloned()
            );
        }
        // rollback, and the earlier marks after it
        let used = s.bytes();
        s.restore(&frozen[20].1);
        assert_eq!(contents(&s.freeze()), frozen[20].2);
        assert_eq!(s.size() as usize, frozen[20].2.len());
        assert!(s.bytes() >= used);
        s.put(b"after", b"rollback").unwrap();
        for (view, _, expected) in &frozen {
            assert_eq!(&contents(view), expected);
        }
        s.clear();
        assert!(s.empty());
        assert_eq!(s.bytes(), 0);
        assert!(s.bytes_held() >= used);
        // views outlive the clear (see the module documentation)
        assert_eq!(contents(&frozen[39].0), frozen[39].2);
    }

    #[test]
    fn a_store_is_send_and_sync() {
        fn check<T: Send + Sync>() {}
        check::<DeltaStore>();
        check::<View>();
        check::<Mark>();
        check::<Iter>();
        check::<PooledDeltaStore>();
    }

    #[test]
    fn the_pool_hands_stores_back_cleared() {
        let mut a = PooledDeltaStore::new();
        a.put(b"k", b"v").unwrap();
        assert_eq!(a.size(), 1);
        drop(a);
        let b = PooledDeltaStore::new();
        assert!(b.empty());
        assert_eq!(b.bytes(), 0);
    }
}
