//! `adb`: the abstract database concepts every psitri engine implements, as
//! Rust traits (C++ `libraries/adb/include/adb/concepts.hpp` and
//! `value_range.hpp`).
//!
//! The shape is the C++ one: a database gives sessions, a write session gives
//! transactions and frozen snapshots of a root, a read session gives cursors,
//! and an *engine* is the bundle of those role types, chosen at compile time.
//! Everything is static dispatch through associated types; nothing here is a
//! trait object and the crate has no dependencies.
//!
//! # What a C++ reader has to know
//!
//! | C++ | Rust | Why |
//! |---|---|---|
//! | `concept c = requires ...` checked by `static_assert` | a trait; the *refining* concepts (`openable_engine`, `range_engine`, `tree_snapshots`, `shared_snapshot`) are traits with a blanket implementation, so they hold for every type that satisfies their bounds, exactly as a concept does | a trait must be implemented, a concept is satisfied; the blanket implementation gives the second where nothing is to be written |
//! | exceptions | every operation returns `Result<_, Error>`; the role types of one engine share one `Error` type | `storage_full`, a damaged store and a refused argument are values |
//! | `std::string_view` | `&[u8]` | keys and values are bytes |
//! | `T value<T>()`, `get<T>(key)` returning `optional<T>` | [`KvCursor::value`], [`MergeableCursor::get`], [`KvTransaction::get`] returning `Option<Vec<u8>>` | one owning form; the type parameter of the C++ exists for typed values, which are their own trait here ([`TypedValues`]) |
//! | overloads `get(key)` / `get(key, callback)` | `get` / `get_with`; `value()` / `get_value(callback)` | no overloading |
//! | range overloads with defaulted `offset`, `length` | `get_range`, `get_range_with`, `value_range`, `get_value_range` ([`RangeReader`], [`RangeCursor`]) | no default arguments; pass [`READ_ALL`] for "the rest" |
//! | `tx.commit()` then destroy | `commit(self)`, `abort(self)` | "call commit or abort at most once and then destroy the transaction" is the type's rule here |
//! | `std::shared_ptr<session>` | the session type itself, by value | an engine whose sessions are shared makes its handle `Clone` |
//! | `int remove(key)`: `0` removed, `-1` absent | `Result<i32, _>` with the same two values | kept as it is: "not a boolean" (`docs/api/reference.md`) |
//!
//! # The run-time contract
//!
//! The traits say what can be called; `docs/api/reference.md` and
//! `docs/api/operations.md` say what it means, and each trait below repeats the
//! part that is its own. The conformance tests (`rust/psitri/tests/conformance.rs`,
//! the port of `tests/api/conformance.cpp`) check it on every engine listed
//! there.
#![forbid(unsafe_code)]

use std::path::Path;

/// `adb::read_all`: as a length, "to the end of the value".
pub const READ_ALL: u64 = u64::MAX;

/// `adb::detail::value_slice`: the range `[offset, offset + length)` of a
/// contiguous value, cut at its end. Clamped by subtraction, never by
/// `offset + length` (which can overflow).
pub fn value_slice(value: &[u8], offset: u64, length: u64) -> &[u8] {
    let start = offset.min(value.len() as u64) as usize;
    let rest = &value[start..];
    let count = length.min(rest.len() as u64) as usize;
    &rest[..count]
}

// ── cursors ────────────────────────────────────────────────────────────────────

/// C++ `adb::kv_cursor`: the base forward cursor.
///
/// Contract (`docs/api/reference.md`, "Cursors"):
/// * every positioning method returns `true` when it lands on an entry. That
///   is required, not a convenience: a merge is driven by it
///   (`let more = c.seek_begin()?`);
/// * `lower_bound(key)` is the first key greater than or equal to `key`;
/// * `key()` is valid only on an entry and is borrowed until the cursor moves;
/// * a cursor is a snapshot: it shows the state at the moment it was created
///   and never advances to a later commit or a later write of its transaction;
/// * keys order as unsigned bytes, a prefix before its extensions; the empty
///   key and the empty value are ordinary.
pub trait KvCursor {
    type Error;
    /// Positions on the first key.
    fn seek_begin(&mut self) -> Result<bool, Self::Error>;
    /// Positions on the first key `>= key`.
    fn lower_bound(&mut self, key: &[u8]) -> Result<bool, Self::Error>;
    /// Moves forward; `false` at the end.
    // The C++ name; fallible and lending, so it cannot be `Iterator::next`.
    #[allow(clippy::should_implement_trait)]
    fn next(&mut self) -> Result<bool, Self::Error>;
    /// After the last entry.
    fn is_end(&self) -> bool;
    /// The key of the entry the cursor is on.
    fn key(&self) -> &[u8];
    /// C++ `value<std::string>()`: an owned copy of the value at the current
    /// position; `None` at either end and on a native subtree.
    fn value(&mut self) -> Result<Option<Vec<u8>>, Self::Error>;
}

/// C++ `adb::mergeable_cursor`: the bidirectional surface a merge drives
/// (reverse iteration, point reads, the subtree probe). `psitri::MergedCursor`
/// needs this of its base.
///
/// Contract, beyond [`KvCursor`]'s:
/// * `upper_bound(key)` is the **last key less than or equal to** `key`, a
///   floor lookup, not `std::map::upper_bound`: for keys `a, c, e`,
///   `lower_bound("b")` lands on `c`, `upper_bound("b")` on `a` and
///   `upper_bound("c")` on `c`;
/// * `get_value` and `get_with` call the callback exactly once when there is a
///   value and never otherwise; the bytes are valid only during the call;
/// * `get_value` does not call its callback on a native subtree;
/// * a point read is on the cursor's snapshot. It need not leave the cursor
///   where it was ("do not infer cursor movement from point reads"), which is
///   why it takes `&mut self`; position explicitly before scanning.
///
/// `first(lower, upper)` and `last(lower, upper)` are the searches of a
/// range, the same on every cursor: a tree's, a merge's, a merge over a
/// merge. `lower` and `upper` are the two ends of the range searched, in
/// the mathematical sense and not `std::map`'s: the keys `k` with
/// `lower <= k < upper`. An empty `upper` is no upper bound; an empty
/// `lower` is the start (no key is before it). Where `upper` is not empty
/// and `lower >= upper` the range holds nothing and nothing is searched.
///
/// After one that found a key the cursor is on that key, as after any
/// search: it can be read, and stepped from in either direction, out of
/// the range too. **After one that found nothing the cursor's place is not
/// defined** (a tree's cursor may be on the key outside the range that it
/// compared, a merge's is on none): search again before anything else is
/// asked of it.
///
/// The provided ones are a search from one end and one comparison with the
/// other, which is all a tree needs. A cursor whose search has work to do
/// on the way to the next key (a merge, stepping over the keys its changes
/// removed) provides its own: it looks at nothing outside the range.
pub trait MergeableCursor: KvCursor {
    /// Positions on the first key `k` with `lower <= k < upper`.
    fn first(&mut self, lower: &[u8], upper: &[u8]) -> Result<bool, Self::Error> {
        if !upper.is_empty() && lower >= upper {
            return Ok(false);
        }
        Ok(self.lower_bound(lower)? && (upper.is_empty() || self.key() < upper))
    }
    /// Positions on the last key `k` with `lower <= k < upper`.
    fn last(&mut self, lower: &[u8], upper: &[u8]) -> Result<bool, Self::Error> {
        if upper.is_empty() {
            return Ok(self.seek_last()? && self.key() >= lower);
        }
        if lower >= upper || !self.upper_bound(upper)? {
            return Ok(false);
        }
        if self.key() == upper && !self.prev()? {
            return Ok(false);
        }
        Ok(self.key() >= lower)
    }
    /// From a key the cursor is on: the next key, if it is before `upper`
    /// (empty: no bound). `next()`, for a cursor whose step has no work to
    /// do beyond the range; a merge provides its own, as it does `first`.
    /// After one that found nothing the cursor's place is not defined.
    fn next_before(&mut self, upper: &[u8]) -> Result<bool, Self::Error> {
        let _ = upper;
        self.next()
    }
    /// From a key the cursor is on: the key before it, if it is at or after
    /// `lower`. `prev()`, but for a merge.
    fn prev_from(&mut self, lower: &[u8]) -> Result<bool, Self::Error> {
        let _ = lower;
        self.prev()
    }
    /// Positions on the last key.
    fn seek_last(&mut self) -> Result<bool, Self::Error>;
    /// Positions on the last key `<= key`.
    fn upper_bound(&mut self, key: &[u8]) -> Result<bool, Self::Error>;
    /// Moves backward; `false` before the first entry.
    fn prev(&mut self) -> Result<bool, Self::Error>;
    /// Before the first entry.
    fn is_rend(&self) -> bool;
    /// Whether the entry the cursor is on is a native subtree (an extension).
    fn is_subtree(&mut self) -> Result<bool, Self::Error>;
    /// C++ `get_value(callback)`: lends the value at the current position.
    fn get_value(&mut self, callback: impl FnOnce(&[u8])) -> Result<bool, Self::Error>;
    /// C++ `get(key, callback)`: a scoped point read on the cursor's snapshot.
    fn get_with(&mut self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<bool, Self::Error>;
    /// C++ `get<std::string>(key)`: an owned point read on the cursor's snapshot.
    fn get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>, Self::Error> {
        let mut result = None;
        self.get_with(key, |v| result = Some(v.to_vec()))?;
        Ok(result)
    }
}

// ── trees and snapshots ────────────────────────────────────────────────────────

/// C++ `adb::kv_tree`: something a cursor can be made over.
///
/// `psitri::TransientTransaction` takes any such thing whose cursor is
/// mergeable: an engine's owned snapshot, a read session bound to a root, or
/// another transaction ("the block so far").
pub trait KvTree {
    type Error;
    type Cursor: KvCursor<Error = Self::Error>;
    /// A cursor over the tree as it is now; the cursor is a snapshot.
    fn snapshot_cursor(&self) -> Result<Self::Cursor, Self::Error>;
}

/// C++ `adb::shared_snapshot`: an owned snapshot that several holders can keep
/// (`Clone`) and that is read through a mergeable cursor.
///
/// Contract (`docs/api/operations.md`, "Ownership and shutdown"): a snapshot
/// stays as it was across later commits; copying it keeps the same version
/// alive, it is not a deep copy; a long-lived snapshot keeps old nodes
/// allocated.
///
/// Holds for every type that satisfies the bounds.
pub trait SharedSnapshot: KvTree<Cursor: MergeableCursor> + Clone {}
impl<T> SharedSnapshot for T where T: KvTree<Cursor: MergeableCursor> + Clone {}

// ── transactions ───────────────────────────────────────────────────────────────

/// Something changes can be written to: `upsert` and `remove`.
///
/// The C++ has no concept of this name; it is the unconstrained `Target` of
/// `delta_operations::apply_to(Target&)` ("anything that has `upsert` and
/// `remove`: an engine's transaction, an editor of a tree that is not installed
/// in any root, or another transaction"), and the common part of
/// `adb::kv_transaction` and `adb::root_handle`.
pub trait KvWriter {
    type Error;
    /// Inserts or replaces; the bytes are copied.
    fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<(), Self::Error>;
    /// `0` if the key was there and is removed, `-1` if it was absent.
    fn remove(&mut self, key: &[u8]) -> Result<i32, Self::Error>;
}

/// C++ `adb::kv_transaction`.
///
/// Contract (`docs/api/reference.md`, "Transactions"):
/// * reads see the transaction's own uncommitted writes;
/// * `get_with` calls its callback exactly once if the key is found, never if
///   it is absent; a missing key is an ordinary result, not an error;
/// * `commit` publishes the working root and applies the configured sync
///   policy; a transaction that is dropped without it is aborted;
/// * a write that needs storage the store cannot take fails before it has
///   changed anything: the transaction is intact and can be committed or
///   aborted, and the store stays usable.
pub trait KvTransaction: KvWriter + Sized {
    /// Publishes the changes. Consumes the transaction: "call commit or abort
    /// at most once and then destroy the transaction".
    fn commit(self) -> Result<(), Self::Error>;
    /// C++ `get(key, callback)`.
    fn get_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<bool, Self::Error>;
    /// C++ `get<std::string>(key)`.
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Self::Error> {
        let mut result = None;
        self.get_with(key, |v| result = Some(v.to_vec()))?;
        Ok(result)
    }
}

/// The `tx.abort()` that C++ `adb::openable_engine` requires beyond
/// `kv_transaction` (the original experimental contract had no explicit abort).
pub trait AbortableTransaction: KvTransaction {
    /// Discards the uncommitted work; the root is as it was.
    fn abort(self) -> Result<(), Self::Error>;
}

// ── sessions and the database ──────────────────────────────────────────────────

/// C++ `adb::kv_write_session`.
///
/// Contract (`docs/api/operations.md`, "Concurrency contract"):
/// * roots are independent; a transaction holds its root's writer from
///   `start_transaction` until it commits or aborts, and a second transaction
///   on that root waits for the first (an engine that can tell the wait would
///   never end may refuse instead);
/// * `get_root(root)` is an owned, frozen snapshot of the root's committed
///   state: it reads the same whatever is committed afterwards (there is no
///   separate snapshot primitive; see [`TreeSnapshots`]);
/// * transactions, trees and cursors made through a session must not outlive
///   it.
pub trait KvWriteSession {
    type Error;
    type Transaction: KvTransaction<Error = Self::Error>;
    type Tree: KvTree<Error = Self::Error>;
    fn start_transaction(&self, root: u32) -> Result<Self::Transaction, Self::Error>;
    fn get_root(&self, root: u32) -> Result<Self::Tree, Self::Error>;
}

/// C++ `adb::kv_read_session`: the read path. A read session mints cursors
/// over a committed root.
///
/// Contract: opening a read session does not freeze the root; creating a
/// cursor does. A new cursor sees the latest committed state; an existing
/// cursor never advances. Readers see only committed states and never wait for
/// a writer's work.
pub trait KvReadSession {
    type Error;
    type Cursor: KvCursor<Error = Self::Error>;
    fn create_cursor(&self, root: u32) -> Result<Self::Cursor, Self::Error>;
}

/// C++ `adb::kv_database`: where sessions come from.
///
/// The C++ returns `std::shared_ptr`s to the sessions; here the session type
/// is returned by value (see the crate documentation).
pub trait KvDatabase {
    type Error;
    type WriteSession: KvWriteSession<Error = Self::Error>;
    type ReadSession: KvReadSession<Error = Self::Error>;
    fn start_write_session(&self) -> Result<Self::WriteSession, Self::Error>;
    fn start_read_session(&self) -> Result<Self::ReadSession, Self::Error>;
}

/// C++ `adb::openable_database<DB, Mode>` with the three-argument `open` that
/// `adb::openable_engine` requires: a static factory taking a directory, the
/// storage layer's open mode (a type parameter, so that `adb` stays independent
/// of the storage libraries) and a configuration.
///
/// Contract (`docs/api/reference.md`, "Database and sessions"): `create_only`
/// refuses an existing database, `open_existing` a missing one,
/// `create_or_open` does either; all preserve existing content.
pub trait OpenableDatabase<Mode>: KvDatabase + Sized {
    /// C++ `E::config`: default-constructible.
    type Config: Default;
    fn open(dir: &Path, mode: Mode, config: &Self::Config) -> Result<Self, Self::Error>;
    /// C++ `DB::open(dir, mode)`.
    fn open_default(dir: &Path, mode: Mode) -> Result<Self, Self::Error> {
        Self::open(dir, mode, &Self::Config::default())
    }
}

// ── the engine bundle ──────────────────────────────────────────────────────────

/// C++ `adb::kv_engine`: the bundle a tiered engine or an embedder binds to
/// (`type TK = Engine;` and then `TK::Database`, `TK::WriteSession`, ...).
///
/// The associated types are tied together here, so a bundle whose roles do not
/// fit each other (a session that gives another engine's cursor) does not
/// compile, as `static_assert(adb::kv_engine<E>)` does not. The read cursor is
/// the one an embedder drives in both directions, so it is mergeable.
pub trait KvEngine {
    /// The one error type of the engine's roles.
    type Error;
    type Database: KvDatabase<
        Error = Self::Error,
        WriteSession = Self::WriteSession,
        ReadSession = Self::ReadSession,
    >;
    type WriteSession: KvWriteSession<Error = Self::Error, Transaction = Self::Transaction>;
    type ReadSession: KvReadSession<Error = Self::Error, Cursor = Self::Cursor>;
    type Transaction: KvTransaction<Error = Self::Error>;
    type Cursor: MergeableCursor<Error = Self::Error>;
}

/// C++ `adb::openable_engine<E, Mode>`: the public engine contract. A
/// default-constructible configuration, `open(path, mode, config)`, owned and
/// copyable snapshots from `get_root` whose cursor is the engine's cursor, and
/// an explicit `abort`.
///
/// Holds for every [`KvEngine`] that satisfies the bounds; the configuration
/// and the snapshot type are named by [`ConfigFor`] and [`SnapshotFor`], as
/// `psitri::config_for<E>` and `psitri::snapshot_for<E>` name them in C++.
pub trait OpenableEngine<Mode>:
    KvEngine<
    Database: OpenableDatabase<Mode>,
    WriteSession: KvWriteSession<Tree: SharedSnapshot<Cursor = <Self as KvEngine>::Cursor>>,
    Transaction: AbortableTransaction,
>
{
}
impl<E, Mode> OpenableEngine<Mode> for E where
    E: KvEngine<
        Database: OpenableDatabase<Mode>,
        WriteSession: KvWriteSession<Tree: SharedSnapshot<Cursor = <E as KvEngine>::Cursor>>,
        Transaction: AbortableTransaction,
    >
{
}

/// C++ `E::config` (`psitri::config_for<E>`).
pub type ConfigFor<E, Mode> = <<E as KvEngine>::Database as OpenableDatabase<Mode>>::Config;
/// C++ `psitri::snapshot_for<E>`: `decltype(write_session.get_root(0))`.
pub type SnapshotFor<E> = <<E as KvEngine>::WriteSession as KvWriteSession>::Tree;

// ── optional capabilities ──────────────────────────────────────────────────────
//
// Never requirements of the base traits: an engine keeps its original contract
// and a capability is detected by its own trait bound.

/// C++ `adb::range_reader`: byte-range point reads (`docs/api/range-reads.md`),
/// for a transaction, an owned snapshot or an editor. (A cursor has them in
/// [`RangeCursor`], where a point read may move the cursor.)
///
/// For a value of `V` bytes the range is `count = min(length, V - min(offset,
/// V))` bytes from `offset`. A present value with an empty range is found and
/// empty; a missing key is `None` / `false` with no callback. A read that
/// reaches beyond the end is short. The callback is called once.
pub trait RangeReader {
    type Error;
    /// C++ `get(key, callback, offset, length)`.
    fn get_range_with(
        &self,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool, Self::Error>;
    /// C++ `get<std::string>(key, offset, length)`.
    fn get_range(
        &self,
        key: &[u8],
        offset: u64,
        length: u64,
    ) -> Result<Option<Vec<u8>>, Self::Error> {
        let mut result = None;
        self.get_range_with(key, |v| result = Some(v.to_vec()), offset, length)?;
        Ok(result)
    }
}

/// C++ `adb::point_result`: what a point read with three outcomes found at a
/// key ([`PointReader`]).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum PointRead {
    /// No such key.
    NotFound = 0,
    /// The key holds bytes: the callback was called with them.
    Found = 1,
    /// The key holds a nested tree: the callback was not called.
    Subtree = 2,
}

/// C++ `adb::point_reader`: the point read with three outcomes, an optional
/// capability like [`RangeReader`]. `get_with` answers found or not, and a key
/// that holds a subtree reads as not found; this says which, at the cost of
/// `get_with` and without positioning a cursor.
pub trait PointReader {
    type Error;
    /// C++ `get_point(key, callback)`. The callback is called once with the
    /// whole value, for [`PointRead::Found`] only; the bytes are lent for the
    /// length of the call.
    fn get_point_with(
        &self,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
    ) -> Result<PointRead, Self::Error>;
    /// The same into the caller's buffer: on [`PointRead::Found`] `out` is
    /// cleared and holds the value (its capacity is kept: no allocation when
    /// it is large enough); otherwise `out` is left as it was.
    fn get_point_into(&self, key: &[u8], out: &mut Vec<u8>) -> Result<PointRead, Self::Error> {
        self.get_point_with(key, |v| {
            out.clear();
            out.extend_from_slice(v);
        })
    }
}

/// C++ `adb::range_cursor`: [`RangeReader`]'s point reads on a cursor's
/// snapshot, and ranges of the value at the cursor's position.
///
/// At either end `value_range` is `None` and `get_value_range` is `false`
/// without a callback.
pub trait RangeCursor: MergeableCursor {
    /// C++ `get(key, callback, offset, length)` on the cursor's snapshot.
    fn get_range_with(
        &mut self,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool, Self::Error>;
    /// C++ `get<std::string>(key, offset, length)` on the cursor's snapshot.
    fn get_range(
        &mut self,
        key: &[u8],
        offset: u64,
        length: u64,
    ) -> Result<Option<Vec<u8>>, Self::Error> {
        let mut result = None;
        self.get_range_with(key, |v| result = Some(v.to_vec()), offset, length)?;
        Ok(result)
    }
    /// C++ `get_value(callback, offset, length)`.
    fn get_value_range(
        &mut self,
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool, Self::Error>;
    /// C++ `value<std::string>(offset, length)`.
    fn value_range(&mut self, offset: u64, length: u64) -> Result<Option<Vec<u8>>, Self::Error> {
        let mut result = None;
        self.get_value_range(|v| result = Some(v.to_vec()), offset, length)?;
        Ok(result)
    }
}

/// C++ `adb::range_engine`: an engine whose transaction and cursor read byte
/// ranges. Holds for every engine that satisfies the bounds.
pub trait RangeEngine:
    KvEngine<Transaction: RangeReader<Error = <Self as KvEngine>::Error>, Cursor: RangeCursor>
{
}
impl<E> RangeEngine for E where
    E: KvEngine<Transaction: RangeReader<Error = <E as KvEngine>::Error>, Cursor: RangeCursor>
{
}

/// C++ `adb::root_handle`: an editor of one root inside a multi-root
/// transaction.
///
/// `set_root(tree)` is *the* exchange: it assigns the tree and returns the
/// displaced one as the engine's owned-tree value, so a rotation composes from
/// it (`h1.set_root(h0.set_root(Tree::default()))`). A default tree is the
/// empty tree; it can be assigned, but it is not an attached snapshot to make a
/// cursor on.
pub trait RootHandle: KvWriter {
    /// The engine's owned tree.
    type Tree: Default;
    /// C++ `get<std::string>(key)`.
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Self::Error>;
    fn set_root(&mut self, tree: Self::Tree) -> Result<Self::Tree, Self::Error>;
}

/// C++ `adb::multi_root_transaction` (psitri's model).
///
/// Contract (`docs/api/reference.md`, "Size and feature boundaries"): open
/// distinct additional roots in ascending index order; abort rolls back every
/// root the transaction holds; publication across root slots is **not**
/// promised atomic, and neither publication order nor savepoints spanning
/// roots is a common guarantee. Data that must change together belongs under
/// one root.
pub trait MultiRootTransaction: KvTransaction {
    /// The engine's owned tree: what `set_root` takes and gives back.
    type Tree: Default;
    type Handle<'a>: RootHandle<Error = Self::Error, Tree = Self::Tree>
    where
        Self: 'a;
    /// The editor of the root the transaction was started on.
    fn primary(&mut self) -> Self::Handle<'_>;
    /// The editor of another root, held until the transaction ends.
    fn open_root(&mut self, index: u32) -> Result<Self::Handle<'_>, Self::Error>;
}

/// C++ `adb::tree_snapshots`: "a tree is a snapshot". There is no separate
/// snapshot primitive: [`KvWriteSession::get_root`] returns the owned tree,
/// which is a frozen snapshot of the root's committed state (the owned
/// reference keeps that version alive across later commits), and that same
/// tree is what [`RootHandle::set_root`] exchanges.
///
/// Holds for every write session whose tree is a [`SharedSnapshot`].
pub trait TreeSnapshots: KvWriteSession<Tree: SharedSnapshot> {}
impl<WS> TreeSnapshots for WS where WS: KvWriteSession<Tree: SharedSnapshot> {}

// ── typed values ───────────────────────────────────────────────────────────────

/// C++ `adb::storable_type`: a type stored as a small token the engine keeps
/// beside a type number (the take/make model).
///
/// A value slot is (type number, token bytes); type number 0 is plain bytes.
/// Storing hands the engine one reference of the token's owner. The engine
/// calls `retain` exactly where it duplicates the stored bytes (a page copied
/// because a snapshot shares it, or split) and `release` where a copy dies
/// (overwritten, removed, aborted, reclaimed in the background): the hooks may
/// run on the engine's own threads and must be thread-safe and must not block
/// or call back into the database.
pub trait StorableType: Sized {
    /// C++ `T::type_id`: 1 to 65,534; collisions are a programming error.
    const TYPE_ID: u16;
    /// C++ `T::t_pod`: the trivially copyable token.
    type Pod: Copy;
    /// Consumes the reference this value holds and gives its token.
    fn take_pod(self) -> Self::Pod;
    /// Makes a value from a token; `retain` says whether it takes a reference
    /// of its own.
    fn make_from_pod(pod: &Self::Pod, retain: bool) -> Self;
    /// C++ `t_pod::retain(session, pod)`.
    fn retain(pod: &Self::Pod);
    /// C++ `t_pod::release(session, pod)`.
    fn release(pod: &Self::Pod);
}

/// C++ `adb::any_value_for`: what a read without a type argument returns.
/// Reads have three outcomes everywhere: found, not found, and *invalid type*
/// (a typed value read as bytes or as another type is an error, never a fake
/// absence and never a reinterpretation).
pub trait AnyValue {
    type Error;
    /// The stored type number; 0 for plain bytes.
    fn type_number(&self) -> u16;
    /// Whether the value is of type `T`.
    fn is<T: StorableType>(&self) -> bool {
        self.type_number() == T::TYPE_ID
    }
    /// The plain bytes; invalid type for a typed value (a token exposed raw
    /// would be a forgeable handle).
    fn bytes(&self) -> Result<&[u8], Self::Error>;
    /// The token as stored: the expert path, balanced by a typed store.
    fn raw_pod(&self) -> &[u8];
}

/// C++ `adb::typed_values`: typed stores and reads on a transaction.
pub trait TypedValues: KvTransaction {
    type Any<'a>: AnyValue<Error = Self::Error>
    where
        Self: 'a;
    /// C++ `upsert(key, T&&)`: consumes the value's reference.
    fn upsert_typed<T: StorableType>(&mut self, key: &[u8], value: T) -> Result<(), Self::Error>;
    /// C++ `get<T>(key)`: a retained `T`, `None` if absent, invalid type if the
    /// key holds something else.
    fn get_typed<T: StorableType>(&self, key: &[u8]) -> Result<Option<T>, Self::Error>;
    /// C++ `get_any(key)`: lends the value of whatever kind to the callback.
    fn get_any<R>(
        &self,
        key: &[u8],
        callback: impl FnOnce(Option<Self::Any<'_>>) -> R,
    ) -> Result<R, Self::Error>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_slice_clamps_by_subtraction() {
        let v = b"0123456789";
        assert_eq!(value_slice(v, 0, READ_ALL), v);
        assert_eq!(value_slice(v, 0, 0), b"");
        assert_eq!(value_slice(v, 3, 4), b"3456");
        assert_eq!(value_slice(v, 9, 9), b"9");
        assert_eq!(value_slice(v, 10, 1), b"");
        assert_eq!(value_slice(v, 11, 1), b"");
        assert_eq!(value_slice(v, READ_ALL, READ_ALL), b"");
        assert_eq!(value_slice(v, 7, READ_ALL), b"789");
        assert_eq!(value_slice(b"", READ_ALL, 0), b"");
    }
}
