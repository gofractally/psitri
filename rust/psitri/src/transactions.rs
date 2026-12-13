//! Transaction types that work on any engine satisfying the contract
//! (`<psitri/transactions.hpp>`).
//!
//! * [`TransientTransaction<Snapshot>`]: never commits. Writes go to a private
//!   delta; reads see the delta merged over a snapshot. It takes no lock and
//!   touches nothing shared, so any number run at once. Use it to try a change
//!   that will be thrown away.
//! * [`DeltaTransaction<E>`]: holds the root's writer for its whole life, so
//!   writers queue. Writes go to a private delta and the tree is not touched
//!   until commit, which applies the delta in key order and publishes the root
//!   once. Readers of the root are unaffected until that publication.
//!
//! The engine's own transaction is the third kind: it changes a private copy
//! of the tree as it goes and publishes it on commit.
//!
//! Reads through either type, including cursors in both directions, see the
//! transaction's own writes. A cursor is a snapshot, as an engine's cursor is:
//! it shows the state at the moment it was created and does not change when
//! the transaction is written to afterwards.
//!
//! # What differs from the C++
//!
//! * Errors are values. A write to one of these transactions fails with
//!   [`TxError`]: the transaction's own refusals (a key over the limit is
//!   `std::invalid_argument` in C++, a savepoint closed out of order
//!   `std::logic_error`, a value over 4 GiB `std::length_error`) or the
//!   engine's error. Cursors and point reads only ever fail with the engine's
//!   error, so their signatures carry that type alone.
//! * `commit` and `abort` consume the transaction. In C++ a `commit()` that
//!   throws while it applies the changes (a full store) leaves a transaction
//!   that can still be aborted or committed again; here it has been given up
//!   and is aborted. Nothing is published either way.
//! * The C++ says a cursor "must not be used after the transaction commits,
//!   aborts or is reset". Here it can be: it owns the changes it shows (see
//!   [`crate::delta_store`]) and a base cursor of its own.
//! * `detail::delta_operations<Derived, BaseCursor>` (a CRTP base) is the
//!   private struct `DeltaOperations` that both types hold.

use crate::delta_store::{give_delta_store, take_delta_store, DeltaStore, Mark, ValueTooLarge};
use crate::merged_cursor::MergedCursor;
use crate::{Engine, EngineTransaction, SnapshotFor};
use adb::{
    AbortableTransaction, KvEngine, KvTransaction, KvTree, KvWriteSession, KvWriter,
    MergeableCursor, SharedSnapshot,
};
use std::cell::RefCell;

/// The longest key every engine takes (`docs/api/reference.md`). A transaction
/// that keeps its changes aside refuses a longer key when it is written, not
/// when the changes reach the engine.
pub const MAX_KEY_SIZE: usize = 1024;

/// What a transaction that keeps its changes aside can fail with.
#[derive(Debug, PartialEq, Eq)]
pub enum TxError<E> {
    /// C++ `std::invalid_argument("key exceeds the 1,024-byte limit")`.
    KeyTooLong { len: usize },
    /// C++ `std::length_error("value too large for a transaction delta")`.
    ValueTooLarge,
    /// C++ `std::logic_error("savepoints must be closed innermost first")`.
    SavepointOrder,
    /// The engine refused or failed (`storage_full` among them).
    Engine(E),
}
impl<E> From<ValueTooLarge> for TxError<E> {
    fn from(_: ValueTooLarge) -> Self {
        TxError::ValueTooLarge
    }
}
impl<E: std::fmt::Display> std::fmt::Display for TxError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TxError::KeyTooLong { len } => {
                write!(f, "key of {len} bytes exceeds the 1,024-byte limit")
            }
            TxError::ValueTooLarge => f.write_str("value too large for a transaction delta"),
            TxError::SavepointOrder => f.write_str("savepoints must be closed innermost first"),
            TxError::Engine(e) => e.fmt(f),
        }
    }
}
impl<E: std::fmt::Debug + std::fmt::Display> std::error::Error for TxError<E> {}

fn check_key_size<E>(key: &[u8]) -> Result<(), TxError<E>> {
    if key.len() > MAX_KEY_SIZE {
        return Err(TxError::KeyTooLong { len: key.len() });
    }
    Ok(())
}

/// C++ `delta_operations::savepoint`: a point to roll back to. Savepoints
/// nest; release or roll back the most recent one first.
#[derive(Clone, Debug)]
pub struct Savepoint {
    mark: Mark,
    depth: u32,
}

/// C++ `detail::delta_operations`: what both transaction types share, a delta
/// over something readable.
struct DeltaOperations {
    /// Present until the transaction has ended.
    store: Option<DeltaStore>,
    depth: u32,
}

impl DeltaOperations {
    fn new() -> Self {
        DeltaOperations {
            store: Some(take_delta_store()),
            depth: 0,
        }
    }
    fn store(&self) -> &DeltaStore {
        self.store.as_ref().expect("the transaction has not ended")
    }
    fn store_mut(&mut self) -> &mut DeltaStore {
        self.store.as_mut().expect("the transaction has not ended")
    }
    fn save(&mut self) -> Savepoint {
        self.depth += 1;
        Savepoint {
            mark: self.store().save(),
            depth: self.depth,
        }
    }
    fn check_innermost<E>(&self, point: &Savepoint) -> Result<(), TxError<E>> {
        if point.depth != self.depth {
            return Err(TxError::SavepointOrder);
        }
        Ok(())
    }
    fn rollback<E>(&mut self, point: &Savepoint) -> Result<(), TxError<E>> {
        self.check_innermost(point)?;
        self.store_mut().restore(&point.mark);
        self.depth -= 1;
        Ok(())
    }
    fn release<E>(&mut self, point: &Savepoint) -> Result<(), TxError<E>> {
        self.check_innermost(point)?;
        self.depth -= 1;
        Ok(())
    }
    fn apply_to<T: KvWriter>(&self, target: &mut T) -> Result<(), T::Error> {
        let changes = self.store().freeze();
        let mut it = changes.begin();
        while !it.is_end() {
            let entry = it.value();
            if entry.removed {
                target.remove(it.key())?;
            } else {
                target.upsert(it.key(), entry.value())?;
            }
            it.advance();
        }
        Ok(())
    }
    fn read_through<C: MergeableCursor>(
        &self,
        base: &mut C,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
    ) -> Result<bool, C::Error> {
        if let Some(entry) = self.store().find(key) {
            if entry.removed {
                return Ok(false);
            }
            callback(entry.value());
            return Ok(true);
        }
        base.get_with(key, callback)
    }
    // Remove every key in [lower, upper) by recording a removal for each. The
    // range is the half-open range it says, as in the engines' own
    // transactions: the empty lower bound is the beginning, and nothing is
    // below the empty upper bound.
    fn remove_each<C: MergeableCursor>(
        &mut self,
        mut scan: MergedCursor<C>,
        lower: &[u8],
        upper: &[u8],
    ) -> Result<u64, C::Error> {
        if lower >= upper {
            return Ok(0);
        }
        let mut keys: Vec<Vec<u8>> = Vec::new();
        let mut more = if lower.is_empty() {
            scan.seek_begin()?
        } else {
            scan.lower_bound(lower)?
        };
        while more && scan.key() < upper {
            keys.push(scan.key().to_vec());
            more = scan.next()?;
        }
        for key in &keys {
            self.store_mut().erase(key);
        }
        Ok(keys.len() as u64)
    }
    fn finish(&mut self) {
        self.depth = 0;
        if let Some(store) = self.store.take() {
            give_delta_store(store);
        }
    }
}
impl Drop for DeltaOperations {
    fn drop(&mut self) {
        self.finish();
    }
}

// ── transient_transaction ──────────────────────────────────────────────────────

/// C++ `psitri::transient_transaction<Snapshot>`: a transaction that is never
/// committed. See the module documentation.
///
/// `Snapshot` is anything a mergeable cursor can be made over and that can be
/// copied: an engine's owned snapshot (`session.get_root(root)`), a read
/// session bound to a root, or a wrapper that makes cursors on another
/// transaction.
pub struct TransientTransaction<S: SharedSnapshot> {
    base: S,
    ops: DeltaOperations,
    /// One cursor on the snapshot serves every point read.
    reader: RefCell<Option<S::Cursor>>,
}

impl<S: SharedSnapshot> TransientTransaction<S> {
    pub fn new(base: S) -> Self {
        TransientTransaction {
            base,
            ops: DeltaOperations::new(),
            reader: RefCell::new(None),
        }
    }

    pub fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<(), TxError<S::Error>> {
        check_key_size(key)?;
        self.ops.store_mut().put(key, value)?;
        Ok(())
    }
    /// 0 if the key was there, -1 if not.
    pub fn remove(&mut self, key: &[u8]) -> Result<i32, TxError<S::Error>> {
        if !self.get_with(key, |_| {}).map_err(TxError::Engine)? {
            return Ok(-1);
        }
        self.ops.store_mut().erase(key);
        Ok(0)
    }
    /// Removes every key in `[lower, upper)` and returns how many, as the
    /// engines' transactions do: an empty lower bound is the beginning; an
    /// empty upper bound leaves the range empty (pass
    /// [`crate::ABOVE_EVERY_KEY`] to remove to the end).
    pub fn remove_range(&mut self, lower: &[u8], upper: &[u8]) -> Result<u64, TxError<S::Error>> {
        let scan = self.snapshot_cursor().map_err(TxError::Engine)?;
        self.ops
            .remove_each(scan, lower, upper)
            .map_err(TxError::Engine)
    }
    /// The name the engines' transactions use.
    pub fn remove_range_counted(
        &mut self,
        lower: &[u8],
        upper: &[u8],
    ) -> Result<u64, TxError<S::Error>> {
        self.remove_range(lower, upper)
    }

    /// C++ `get(key, callback)`.
    pub fn get_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<bool, S::Error> {
        let mut reader = self.reader.borrow_mut();
        if reader.is_none() {
            *reader = Some(self.base.snapshot_cursor()?);
        }
        let base = reader.as_mut().expect("made above");
        self.ops.read_through(base, key, callback)
    }
    /// C++ `get<std::string>(key)`.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, S::Error> {
        let mut result = None;
        self.get_with(key, |v| result = Some(v.to_vec()))?;
        Ok(result)
    }

    /// A cursor over the snapshot with this transaction's changes applied.
    pub fn snapshot_cursor(&self) -> Result<MergedCursor<S::Cursor>, S::Error> {
        Ok(MergedCursor::new(
            self.ops.store().freeze(),
            self.base.snapshot_cursor()?,
        ))
    }

    /// A point to roll back to.
    pub fn save(&mut self) -> Savepoint {
        self.ops.save()
    }
    /// Undo everything written since the savepoint.
    pub fn rollback(&mut self, point: &Savepoint) -> Result<(), TxError<S::Error>> {
        self.ops.rollback(point)
    }
    /// Keep everything written since the savepoint.
    pub fn release(&mut self, point: &Savepoint) -> Result<(), TxError<S::Error>> {
        self.ops.release(point)
    }
    /// Write the changes, in key order, to anything that has `upsert` and
    /// `remove`: an engine's transaction, an editor of a tree that is not
    /// installed in any root, or another transaction of these types. The
    /// changes stay in this transaction as well.
    pub fn apply_to<T: KvWriter>(&self, target: &mut T) -> Result<(), T::Error> {
        self.ops.apply_to(target)
    }
    /// How many keys this transaction has written or removed.
    pub fn changed_keys(&self) -> u32 {
        self.ops.store().size()
    }
    /// The bytes of the keys and values this transaction holds aside (what a
    /// limit on the size of a speculative run goes by).
    pub fn changed_bytes(&self) -> u64 {
        self.ops.store().bytes()
    }

    /// Throw away every change and start again on the same snapshot.
    pub fn reset(&mut self) {
        self.ops.store_mut().clear();
        self.ops.depth = 0;
    }
}

impl<S: SharedSnapshot> KvWriter for TransientTransaction<S> {
    type Error = TxError<S::Error>;
    fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<(), Self::Error> {
        TransientTransaction::upsert(self, key, value)
    }
    fn remove(&mut self, key: &[u8]) -> Result<i32, Self::Error> {
        TransientTransaction::remove(self, key)
    }
}

// ── delta_transaction ──────────────────────────────────────────────────────────

/// C++ `psitri::delta_transaction<Engine>`: a transaction that keeps its
/// changes in a delta and applies them at commit. See the module
/// documentation. Dropping it aborts.
pub struct DeltaTransaction<E: Engine> {
    /// Present until commit or abort.
    inner: Option<E::Transaction>,
    base: SnapshotFor<E>,
    ops: DeltaOperations,
    /// One cursor on what the changes sit on serves every point read.
    reader: RefCell<Option<E::Cursor>>,
    written: bool,
}

impl<E: Engine> DeltaTransaction<E> {
    /// Waits for the root's writer, as the engine's own transaction does.
    pub fn new(session: &E::WriteSession, root: u32) -> Result<Self, E::Error> {
        let inner = session.start_transaction(root)?;
        let base = session.get_root(root)?;
        Ok(DeltaTransaction {
            inner: Some(inner),
            base,
            ops: DeltaOperations::new(),
            reader: RefCell::new(None),
            written: false,
        })
    }
    fn inner(&self) -> &E::Transaction {
        self.inner.as_ref().expect("the transaction has not ended")
    }
    fn inner_mut(&mut self) -> &mut E::Transaction {
        self.inner.as_mut().expect("the transaction has not ended")
    }

    pub fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<(), TxError<E::Error>> {
        check_key_size(key)?;
        self.ops.store_mut().put(key, value)?;
        Ok(())
    }
    /// 0 if the key was there, -1 if not.
    pub fn remove(&mut self, key: &[u8]) -> Result<i32, TxError<E::Error>> {
        if !self.get_with(key, |_| {}).map_err(TxError::Engine)? {
            return Ok(-1);
        }
        self.ops.store_mut().erase(key);
        Ok(0)
    }
    /// Removes every key in `[lower, upper)` and returns how many, as the
    /// engines' transactions do: an empty lower bound is the beginning; an
    /// empty upper bound leaves the range empty (pass
    /// [`crate::ABOVE_EVERY_KEY`] to remove to the end).
    ///
    /// With both bounds given and no savepoint open, the changes made so far
    /// are written to the engine's transaction and the range is removed there
    /// in one operation; the transaction then carries on keeping its changes
    /// aside as before. Otherwise each key in the range is removed singly.
    pub fn remove_range(&mut self, lower: &[u8], upper: &[u8]) -> Result<u64, TxError<E::Error>> {
        if lower.is_empty() || upper.is_empty() || self.ops.depth != 0 {
            let scan = self.snapshot_cursor().map_err(TxError::Engine)?;
            return self
                .ops
                .remove_each(scan, lower, upper)
                .map_err(TxError::Engine);
        }
        let inner = self.inner.as_mut().expect("the transaction has not ended");
        self.ops.apply_to(inner).map_err(TxError::Engine)?;
        self.ops.store_mut().drop_contents();
        self.written = true;
        // What the changes sit on has moved, whether or not the removal below
        // is refused (the engine's transaction fails with storage_full when
        // the store has no room): the changes made so far are in the engine's
        // transaction now, and a point read must look there.
        *self.reader.borrow_mut() = None;
        self.inner_mut()
            .remove_range_counted(lower, upper)
            .map_err(TxError::Engine)
    }
    /// The name the engines' transactions use.
    pub fn remove_range_counted(
        &mut self,
        lower: &[u8],
        upper: &[u8],
    ) -> Result<u64, TxError<E::Error>> {
        self.remove_range(lower, upper)
    }

    /// C++ `get(key, callback)`.
    pub fn get_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<bool, E::Error> {
        let mut reader = self.reader.borrow_mut();
        if reader.is_none() {
            *reader = Some(self.base_position()?);
        }
        let base = reader.as_mut().expect("made above");
        self.ops.read_through(base, key, callback)
    }
    /// C++ `get<std::string>(key)`.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, E::Error> {
        let mut result = None;
        self.get_with(key, |v| result = Some(v.to_vec()))?;
        Ok(result)
    }

    /// A cursor over the root as it was when this transaction started, with
    /// this transaction's changes applied.
    pub fn snapshot_cursor(&self) -> Result<MergedCursor<E::Cursor>, E::Error> {
        Ok(MergedCursor::new(
            self.ops.store().freeze(),
            self.base_position()?,
        ))
    }

    /// Apply the changes in key order and publish the root. A failure ends
    /// the transaction (it is aborted: nothing was published); use
    /// [`DeltaTransaction::try_commit`] to keep it.
    pub fn commit(mut self) -> Result<(), TxError<E::Error>> {
        self.try_commit()
        // (on an error `self` is dropped here, which aborts)
    }
    /// C++ `commit()` as it behaves when it throws: apply the changes in key
    /// order and publish the root, and **when applying them fails, leave the
    /// transaction as it was**. That is the case of a full store
    /// (`psitri::storage_full` from one of the writes): nothing was published,
    /// the transaction still reads what it read (its changes are still kept
    /// aside), and it can be committed again once there is room, changed
    /// first (a value removed again), or aborted. Committing again applies
    /// every change again; that is harmless, each is "this key has this value"
    /// or "this key is gone".
    ///
    /// After `Ok` the transaction has ended. An engine error that is not a
    /// refusal before the write (one that leaves the engine's transaction
    /// `must_abort`) makes every later attempt fail too: abort then.
    pub fn try_commit(&mut self) -> Result<(), TxError<E::Error>> {
        let inner = self.inner.as_mut().expect("the transaction has not ended");
        self.ops.apply_to(inner).map_err(TxError::Engine)?;
        let inner = self.inner.take().expect("checked above");
        self.finish();
        inner.commit().map_err(TxError::Engine)
    }
    /// Discard the changes. The root is as it was.
    pub fn abort(mut self) -> Result<(), E::Error> {
        self.abort_impl()
    }
    fn abort_impl(&mut self) -> Result<(), E::Error> {
        let inner = self.inner.take();
        self.finish();
        match inner {
            Some(inner) => inner.abort(),
            None => Ok(()),
        }
    }

    /// A point to roll back to.
    pub fn save(&mut self) -> Savepoint {
        self.ops.save()
    }
    /// Undo everything written since the savepoint.
    pub fn rollback(&mut self, point: &Savepoint) -> Result<(), TxError<E::Error>> {
        self.ops.rollback(point)
    }
    /// Keep everything written since the savepoint.
    pub fn release(&mut self, point: &Savepoint) -> Result<(), TxError<E::Error>> {
        self.ops.release(point)
    }
    /// See [`TransientTransaction::apply_to`].
    pub fn apply_to<T: KvWriter>(&self, target: &mut T) -> Result<(), T::Error> {
        self.ops.apply_to(target)
    }
    /// How many keys this transaction has written or removed (and not yet
    /// handed to the engine's transaction by a range remove).
    pub fn changed_keys(&self) -> u32 {
        self.ops.store().size()
    }

    // What the changes kept aside sit on: the root as it was at the start, or
    // the engine's transaction once a range remove has written to it.
    fn base_position(&self) -> Result<E::Cursor, E::Error> {
        if self.written {
            return self.inner().snapshot_cursor();
        }
        self.base.snapshot_cursor()
    }
    fn finish(&mut self) {
        *self.reader.borrow_mut() = None;
        self.ops.finish();
    }
}

impl<E: Engine> Drop for DeltaTransaction<E> {
    fn drop(&mut self) {
        if self.inner.is_some() {
            let _ = self.abort_impl();
        }
    }
}

impl<E: Engine> KvWriter for DeltaTransaction<E> {
    type Error = TxError<<E as KvEngine>::Error>;
    fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<(), Self::Error> {
        DeltaTransaction::upsert(self, key, value)
    }
    fn remove(&mut self, key: &[u8]) -> Result<i32, Self::Error> {
        DeltaTransaction::remove(self, key)
    }
}
impl<E: Engine> KvTransaction for DeltaTransaction<E> {
    fn commit(self) -> Result<(), Self::Error> {
        DeltaTransaction::commit(self)
    }
    fn get_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<bool, Self::Error> {
        DeltaTransaction::get_with(self, key, callback).map_err(TxError::Engine)
    }
}
impl<E: Engine> AbortableTransaction for DeltaTransaction<E> {
    fn abort(self) -> Result<(), Self::Error> {
        DeltaTransaction::abort(self).map_err(TxError::Engine)
    }
}

// (KvTree is deliberately not implemented for the transactions: its error type
// is the engine's, a writer's is TxError, and one type with two different
// `Error`s is awkward to use. To stack a transaction on another, wrap a
// reference in a small type that implements KvTree, as the C++ test's
// `block_so_far` does; see tests/transactions.rs.)
