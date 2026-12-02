//! What the public interface (`rust/psitri`, `psitri::big_engine`) needs of a
//! write session beyond a borrowed [`Transaction`]: a transaction's state held
//! apart from the session between calls, trees that are in no root, a tree
//! stored under a key, and a root replaced by a tree.
//!
//! Additions only: nothing here changes what the rest of the module does. The
//! C++ names are given at each item (`radix_engine.hpp`: `tree`,
//! `write_transaction`, `tree_handle::set_root`, `upsert_subtree`,
//! `radix_tree::set_root`).
//!
//! # Why a transaction is detached
//!
//! A [`Transaction`] borrows its [`WriteSession`] mutably from
//! `start_transaction` to `commit`, so while it lives nothing else can be asked
//! of the session: not a snapshot of the root as committed
//! (`psitri::delta_transaction` holds one beside its transaction), not a second
//! transaction on another root, not a cursor that outlives the next write. A
//! [`DetachedTransaction`] is the same state (the root index, the working root
//! and the reference it owns, whether a write failed inside) without the
//! borrow; [`WriteSession::with_transaction`] lends it back to a `Transaction`
//! for the length of one call.

use super::{Snapshot, Transaction, WriteSession, VT_SUBTREE};
use sal::{Error, PtrAddress, Result, SyncType, NULL_PTR_ADDRESS};

/// A transaction between calls: see the module documentation. It owns one
/// reference to its working root and must be ended through the session that
/// made it ([`WriteSession::commit_detached`], [`WriteSession::abort_detached`]
/// or [`WriteSession::into_snapshot`]); one that is dropped instead leaves its
/// working tree allocated until the store is next recovered.
#[derive(Debug)]
pub struct DetachedTransaction {
    /// The root it commits to; `None` for an editor of a tree that is in no
    /// root (C++ `write_transaction`).
    index: Option<u32>,
    root: PtrAddress,
    failed_inside: bool,
}

impl DetachedTransaction {
    /// The root this transaction commits to, if it is a root's.
    pub fn root_index(&self) -> Option<u32> {
        self.index
    }
    /// The address of the working root now; null for an empty tree.
    pub fn root_address(&self) -> PtrAddress {
        self.root
    }
    /// See [`Transaction::must_abort`].
    pub fn must_abort(&self) -> bool {
        self.failed_inside
    }
}

impl<'db> WriteSession<'db> {
    /// C++ `start_transaction(root)`, detached.
    pub fn begin_detached(&mut self, index: u32) -> Result<DetachedTransaction> {
        let root = self.ses.get_root(index)?;
        Ok(DetachedTransaction {
            index: Some(index),
            root,
            failed_inside: false,
        })
    }
    /// C++ `start_write_transaction(tree)`: an editor of a tree that is in no
    /// root. It takes over the snapshot's reference; the snapshot's tree itself
    /// is never changed while anything else holds it (the first write copies).
    pub fn edit_detached(&mut self, base: Snapshot) -> Result<DetachedTransaction> {
        let root = self.take(base)?;
        Ok(DetachedTransaction {
            index: None,
            root,
            failed_inside: false,
        })
    }
    /// Lends a detached transaction to a [`Transaction`] for one call. What the
    /// call leaves (the working root, whether a write failed inside) goes back
    /// into `tx` when it returns, and also when it unwinds: a panic inside a
    /// write leaves a transaction that can only be aborted.
    pub fn with_transaction<R>(
        &mut self,
        tx: &mut DetachedTransaction,
        f: impl FnOnce(&mut Transaction<'_, 'db>) -> R,
    ) -> R {
        struct Lent<'t, 's, 'db> {
            home: &'t mut DetachedTransaction,
            attached: Transaction<'s, 'db>,
        }
        impl Drop for Lent<'_, '_, '_> {
            fn drop(&mut self) {
                self.home.root = self.attached.root;
                self.home.failed_inside =
                    self.attached.failed_inside || std::thread::panicking();
                self.attached.done = true; // the reference goes back to `home`
            }
        }
        let attached = Transaction {
            ws: self,
            // An editor has no root of its own; nothing in a write uses the index.
            index: tx.index.unwrap_or(0),
            root: tx.root,
            failed_inside: tx.failed_inside,
            done: false,
        };
        let mut lent = Lent { home: tx, attached };
        f(&mut lent.attached)
    }
    /// C++ `commit()` of a root's transaction.
    pub fn commit_detached(&mut self, tx: DetachedTransaction) -> Result<()> {
        let Some(index) = tx.index else {
            return Err(Error::InvalidArgument(
                "an editor of a detached tree has no root to commit to".into(),
            ));
        };
        Transaction {
            ws: self,
            index,
            root: tx.root,
            failed_inside: tx.failed_inside,
            done: false,
        }
        .commit()
    }
    /// C++ `abort()`: gives the working tree up.
    pub fn abort_detached(&mut self, tx: DetachedTransaction) -> Result<()> {
        if !tx.root.is_null() {
            self.ses.release(tx.root)?;
        }
        Ok(())
    }
    /// C++ `write_transaction::get_tree()`: ends the transaction without
    /// publishing anything and hands its working tree over as a snapshot.
    pub fn into_snapshot(&mut self, tx: DetachedTransaction) -> Snapshot {
        self.register(tx.root)
    }
    /// The working tree of a detached transaction as it is now, held (C++
    /// `transaction::snapshot_cursor`'s root). See [`Transaction::snapshot`].
    pub fn snapshot_of(&mut self, tx: &DetachedTransaction) -> Result<Snapshot> {
        self.hold(tx.root)
    }

    /// C++ `create_temporary_tree()`: an empty tree in no root.
    pub fn empty_snapshot(&mut self) -> Snapshot {
        self.register(NULL_PTR_ADDRESS)
    }
    /// Another holder of the same tree (C++: a copy of a `tree`).
    pub fn clone_snapshot(&mut self, snapshot: &Snapshot) -> Result<Snapshot> {
        self.check(snapshot)?;
        self.hold(snapshot.root)
    }
    /// Holds the tree whose root is at `root` (C++ `cursor::subtree_shared`
    /// and `get_subtree`: `root` is the root of a nested tree found through a
    /// tree the caller holds, so it is alive now).
    pub fn hold(&mut self, root: PtrAddress) -> Result<Snapshot> {
        if !root.is_null() {
            self.ses.retain(root)?;
        }
        Ok(self.register(root))
    }

    /// C++ `tree_handle::set_root(tree)`: the transaction's working tree
    /// becomes `tree`; what it was is returned, held. Nothing is published
    /// until the transaction commits.
    pub fn exchange_root(&mut self, tx: &mut DetachedTransaction, tree: Snapshot) -> Result<Snapshot> {
        if tx.failed_inside {
            return Err(Error::InvalidArgument(
                "a write of this transaction failed after it had begun; it can only be aborted"
                    .into(),
            ));
        }
        let new = self.take(tree)?;
        let old = std::mem::replace(&mut tx.root, new);
        Ok(self.register(old))
    }
    /// C++ `upsert_subtree(key, const tree&)`: stores a share of `tree` under
    /// `key` as a nested tree. The caller's snapshot stays the caller's.
    pub fn upsert_subtree(
        &mut self,
        tx: &mut DetachedTransaction,
        key: &[u8],
        tree: &Snapshot,
    ) -> Result<()> {
        self.check(tree)?;
        let sub = tree.root;
        self.with_transaction(tx, |t| {
            t.mutate_root(|w, pre| {
                // the record owns one reference, taken here and given back if
                // the record is not written
                if !sub.is_null() {
                    w.ses.retain(sub)?;
                }
                let stored = w.upsert_step(pre, key, &sub.0.to_le_bytes(), VT_SUBTREE);
                if stored.is_err() && !sub.is_null() {
                    let _ = w.ses.release(sub);
                }
                stored
            })
        })
    }
    /// C++ `write_session::set_root(index, tree, sync)`: publishes `tree` as
    /// root `index` in one step. The caller's snapshot stays the caller's.
    pub fn publish_root(&mut self, index: u32, tree: &Snapshot, sync: SyncType) -> Result<()> {
        self.check(tree)?;
        if !tree.root.is_null() {
            self.ses.retain(tree.root)?; // the root record's reference
        }
        match self.ses.transaction_commit(index, tree.root, sync) {
            Ok(old) => {
                if !old.is_null() {
                    self.ses.release(old)?;
                }
                Ok(())
            }
            Err(e) => {
                if !tree.root.is_null() {
                    let _ = self.ses.release(tree.root);
                }
                Err(e)
            }
        }
    }
    /// The `sync_mode` the database was opened with (what `commit` applies).
    pub fn sync_mode(&self) -> SyncType {
        self.sync
    }

    fn check(&self, snapshot: &Snapshot) -> Result<()> {
        if self.snapshots.get(snapshot.slot).copied().flatten() != Some(snapshot.root) {
            return Err(Error::InvalidArgument(
                "the snapshot is not one of this session's".into(),
            ));
        }
        Ok(())
    }
    /// Takes a snapshot's reference out of the session's list without
    /// releasing it: the caller owns it now.
    fn take(&mut self, snapshot: Snapshot) -> Result<PtrAddress> {
        self.check(&snapshot)?;
        self.snapshots[snapshot.slot] = None;
        Ok(snapshot.root)
    }
}
