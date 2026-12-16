//! What the public interface (`rust/psitri`, `psitri::big_engine`) needs of a
//! write session beyond a borrowed [`Transaction`]: a transaction's state held
//! apart from the session between calls, trees that are in no root, a tree
//! stored under a key, a root replaced by a tree, and references to roots that
//! the caller owns and may hand to another session or thread.
//!
//! Additions only: nothing here changes what the rest of the module does. The
//! C++ names are given at each item (`radix_engine.hpp`: `tree`,
//! `shared_tree`, `write_transaction`, `tree_handle::set_root`,
//! `upsert_subtree`, `radix_tree::set_root`).
//!
//! # Why a transaction is detached
//!
//! A [`Transaction`] borrows its [`WriteSession`] mutably from
//! `start_transaction` to `commit`, so while it lives nothing else can be asked
//! of the session: not a snapshot of the root as committed
//! (`psitri::delta_transaction` holds one beside its transaction), not a second
//! transaction on another root, not a cursor that outlives the next write. A
//! [`DetachedTransaction`] is the same state (the root index, the root's write
//! lock, the working root and the reference it owns, whether a write failed
//! inside) without the borrow; [`WriteSession::with_transaction`] lends it back
//! to a `Transaction` for the length of one call.
//!
//! # References the caller owns
//!
//! The C++ `tree` and `shared_tree` each own one reference to a root, taken on
//! the control block directly; a `shared_tree` is copied and dropped on any
//! thread and read through any session. The functions here that say "the
//! caller's reference" give or take exactly that: an address with one count on
//! its control block that the session does not remember
//! ([`WriteSession::root_held`], [`WriteSession::retain_root`],
//! [`WriteSession::release_root`]). Such a reference may be released through
//! any session of the same database, and the tree may be read through any
//! session's [`WriteSession::reader`] while the reference is held (see
//! [`crate::Tree::at`]). A reference that is never released stays allocated
//! until the store is next recovered; one that is released twice is reported
//! as corruption by `sal` when the count is found at zero, and before that may
//! free a tree another holder still reads (the misuse described at
//! [`sal::Reader::resolve`]). The registered [`crate::Snapshot`] of
//! [`WriteSession::get_root`] is the checked form for callers that stay in one
//! session.

use super::{Transaction, WriteSession, VT_SUBTREE};
use sal::{Error, OwnedRef, PtrAddress, Reader, Result, RootWriter, SyncType};

/// A transaction between calls: see the module documentation. It owns one
/// reference to its working root ([`sal::OwnedRef`]) and, for a root's
/// transaction, the root's write lock. It is ended through the session that
/// made it ([`WriteSession::commit_detached`], [`WriteSession::abort_detached`]
/// or [`WriteSession::into_root`]); one that is dropped instead gives the
/// root's write lock back, and its working tree is given up by the release
/// thread (the owned reference posts itself): nothing is leaked.
#[derive(Debug)]
pub struct DetachedTransaction<'db> {
    /// The root it commits to; `None` for an editor of a tree that is in no
    /// root (C++ `write_transaction`).
    index: Option<u32>,
    root: OwnedRef<'db>,
    failed_inside: bool,
    writer: Option<RootWriter<'db>>,
}

impl DetachedTransaction<'_> {
    /// The root this transaction commits to, if it is a root's.
    pub fn root_index(&self) -> Option<u32> {
        self.index
    }
    /// The transaction's working tree as it is now (null: empty). The
    /// reference is the transaction's: a caller that keeps the address takes
    /// its own ([`WriteSession::retain_root`]).
    pub fn working_root(&self) -> PtrAddress {
        self.root.address()
    }
    /// The address of the working root now; null for an empty tree.
    pub fn root_address(&self) -> PtrAddress {
        self.root.address()
    }
    /// See [`Transaction::must_abort`].
    pub fn must_abort(&self) -> bool {
        self.failed_inside
    }
}

fn must_abort() -> Error {
    Error::InvalidArgument(
        "a write of this transaction failed after it had begun; it can only be aborted".into(),
    )
}

/// A savepoint of a transaction's working tree
/// ([`WriteSession::save_detached`]). It owns one reference to that tree
/// ([`sal::OwnedRef`]), which [`WriteSession::rollback_detached`] hands back
/// to the transaction and [`WriteSession::release_savepoint`] gives up. One
/// that is dropped instead gives its reference up through the release thread.
#[must_use]
pub struct DetachedSavepoint<'db> {
    root: OwnedRef<'db>,
    failed_inside: bool,
}

impl<'db> WriteSession<'db> {
    /// A reader of the store's objects with this session's read lock held
    /// (taken now if it was not), until [`WriteSession::release_read_lock`].
    pub fn reader(&self) -> Reader<'_> {
        self.ses.reader()
    }
    /// Gives the session's read lock back (C++: the end of a `read_lock`'s
    /// scope). Nothing read through [`WriteSession::reader`] is borrowed any
    /// more when this can be called. A session that keeps its lock delays the
    /// reuse of segments the compactor has emptied.
    pub fn release_read_lock(&mut self) {
        self.ses.release_read_lock();
    }

    /// C++ `get_root(index)` as a `shared_tree`: the committed root `index`
    /// with **the caller's reference** taken, and the number of the commit that
    /// published it (0: never committed). Null for an empty root.
    pub fn root_held(&self, index: u32) -> Result<(PtrAddress, u64)> {
        self.ses.get_root_versioned(index)
    }
    /// One more reference to `root` for the caller (C++: a copy of a `tree` or
    /// `shared_tree`; `cursor::subtree_shared`). `root` is a root the caller
    /// holds, or the root of a nested tree found through a tree it holds, so it
    /// is alive now. Null is the empty tree and needs none.
    pub fn retain_root(&self, root: PtrAddress) -> Result<()> {
        if !root.is_null() {
            self.ses.retain(root)?;
        }
        Ok(())
    }
    /// Gives one of the caller's references to `root` back; the last one
    /// destroys what nothing else reaches, on this thread.
    pub fn release_root(&mut self, root: PtrAddress) -> Result<()> {
        if !root.is_null() {
            self.ses.release(root)?;
        }
        Ok(())
    }

    /// C++ `start_transaction(root)`, detached. Waits for the root's writer as
    /// [`WriteSession::start_transaction`] does.
    pub fn begin_detached(&mut self, index: u32) -> Result<DetachedTransaction<'db>> {
        let (root, writer) = self.ses.start_transaction(index)?;
        Ok(DetachedTransaction {
            index: Some(index),
            root: OwnedRef::adopt(self.ses.allocator(), root),
            failed_inside: false,
            writer: Some(writer),
        })
    }
    /// [`WriteSession::begin_detached`] without the wait: `Ok(None)` when
    /// another thread's transaction is the root's writer
    /// ([`sal::Allocator::wait_root_writer`] waits for it to end).
    pub fn try_begin_detached(&mut self, index: u32) -> Result<Option<DetachedTransaction<'db>>> {
        let alloc = self.ses.allocator();
        Ok(self
            .ses
            .try_start_transaction(index)?
            .map(|(root, writer)| DetachedTransaction {
                index: Some(index),
                root: OwnedRef::adopt(alloc, root),
                failed_inside: false,
                writer: Some(writer),
            }))
    }
    /// C++ `start_write_transaction(tree)`: an editor of a tree that is in no
    /// root. It takes over **the caller's reference** to `base`; the tree
    /// itself is never changed while anything else holds it (the first write
    /// copies).
    pub fn edit_detached(&mut self, base: PtrAddress) -> DetachedTransaction<'db> {
        DetachedTransaction {
            index: None,
            root: OwnedRef::adopt(self.ses.allocator(), base),
            failed_inside: false,
            writer: None,
        }
    }
    /// Lends a detached transaction to a [`Transaction`] for one call. What the
    /// call leaves (the working root, whether a write failed inside) goes back
    /// into `tx` when it returns, and also when it unwinds: a panic inside a
    /// write leaves a transaction that can only be aborted.
    pub fn with_transaction<R>(
        &mut self,
        tx: &mut DetachedTransaction<'db>,
        f: impl FnOnce(&mut Transaction<'_, 'db>) -> R,
    ) -> R {
        struct Lent<'t, 's, 'db> {
            home: &'t mut DetachedTransaction<'db>,
            alloc: &'db sal::Allocator,
            attached: Transaction<'s, 'db>,
        }
        impl Drop for Lent<'_, '_, '_> {
            fn drop(&mut self) {
                // the reference comes home (what `home` holds meanwhile is null)
                let lent = std::mem::replace(
                    &mut self.home.root,
                    OwnedRef::adopt(self.alloc, self.attached.root),
                );
                debug_assert!(lent.is_null());
                let _ = lent.into_raw();
                self.home.failed_inside = self.attached.failed_inside || std::thread::panicking();
                self.home.writer = self.attached.writer.take();
                self.attached.done = true; // the reference goes back to `home`
            }
        }
        let alloc = self.ses.allocator();
        // the working tree's reference goes with the attached transaction
        // for the length of the call
        let root = std::mem::replace(&mut tx.root, OwnedRef::null(alloc)).into_raw();
        let attached = Transaction {
            ws: self,
            // An editor has no root of its own; nothing in a write uses the index.
            index: tx.index.unwrap_or(0),
            root,
            writer: tx.writer.take(),
            failed_inside: tx.failed_inside,
            done: false,
        };
        let mut lent = Lent {
            home: tx,
            alloc,
            attached,
        };
        f(&mut lent.attached)
    }
    /// C++ `commit()` of a root's transaction; returns the commit's number.
    pub fn commit_detached(&mut self, tx: DetachedTransaction<'db>) -> Result<u64> {
        let sync = self.sync;
        self.commit_detached_synced(tx, sync)
    }
    /// [`WriteSession::commit_detached`], synced as `sync` says and not as the
    /// database's `sync_mode` does.
    pub fn commit_detached_synced(
        &mut self,
        tx: DetachedTransaction<'db>,
        sync: sal::SyncType,
    ) -> Result<u64> {
        let Some(index) = tx.index else {
            // (the working tree is given up: an editor is ended with `into_root`)
            tx.root.release(&mut self.ses)?;
            return Err(Error::InvalidArgument(
                "an editor of a detached tree has no root to commit to".into(),
            ));
        };
        Transaction {
            ws: self,
            index,
            // (the transaction owns it from here: commit hands it to the root
            // record, and its own drop aborts)
            root: tx.root.into_raw(),
            writer: tx.writer,
            failed_inside: tx.failed_inside,
            done: false,
        }
        .commit_versioned_synced(sync)
    }

    /// C++ `tree_handle::save()`, for `transaction::sub_transaction()`: a
    /// savepoint of the transaction's working tree. It holds a reference to
    /// the tree as it is now, so that nothing written afterwards changes it
    /// (the next write copies what it changes), and remembers whether a write
    /// had already failed inside the transaction.
    pub fn save_detached(
        &mut self,
        tx: &DetachedTransaction<'db>,
    ) -> Result<DetachedSavepoint<'db>> {
        Ok(DetachedSavepoint {
            root: tx.root.retained(&self.ses)?,
            failed_inside: tx.failed_inside,
        })
    }
    /// C++ `tree_handle::restore(savepoint)` (a frame's `abort()`): the
    /// working tree is again the one the savepoint holds; what was written
    /// since is given up. A write that failed after the savepoint was taken no
    /// longer condemns the transaction: the tree it left half changed is the
    /// one given up.
    pub fn rollback_detached(
        &mut self,
        tx: &mut DetachedTransaction<'db>,
        savepoint: DetachedSavepoint<'db>,
    ) -> Result<()> {
        let written = std::mem::replace(&mut tx.root, savepoint.root);
        tx.failed_inside = savepoint.failed_inside;
        written.release(&mut self.ses)
    }
    /// A frame's `commit()`: the savepoint is given up and what was written
    /// since stays in the transaction.
    pub fn release_savepoint(&mut self, savepoint: DetachedSavepoint<'db>) -> Result<()> {
        savepoint.root.release(&mut self.ses)
    }
    /// C++ `abort()`: gives the working tree up, then the root's write lock.
    pub fn abort_detached(&mut self, tx: DetachedTransaction<'db>) -> Result<()> {
        let released = tx.root.release(&mut self.ses);
        drop(tx.writer);
        released
    }
    /// C++ `write_transaction::get_tree()`: ends the transaction without
    /// publishing anything and hands its working tree over: the address, with
    /// the reference the transaction owned now **the caller's**.
    pub fn into_root(&mut self, tx: DetachedTransaction<'db>) -> PtrAddress {
        tx.root.into_raw()
    }

    /// C++ `tree_handle::set_root(tree)`: the transaction's working tree
    /// becomes `tree`, whose reference **the caller gives**; what it was is
    /// returned with its reference, now the caller's. Nothing is published
    /// until the transaction commits. On an error the caller keeps `tree`.
    pub fn exchange_root(
        &mut self,
        tx: &mut DetachedTransaction<'db>,
        tree: PtrAddress,
    ) -> Result<PtrAddress> {
        if tx.failed_inside {
            return Err(must_abort());
        }
        let alloc = self.ses.allocator();
        Ok(std::mem::replace(&mut tx.root, OwnedRef::adopt(alloc, tree)).into_raw())
    }
    /// C++ `upsert_subtree(key, const tree&)`: stores a share of `tree` under
    /// `key` as a nested tree. `tree` is a root the caller holds a reference
    /// to, and keeps: the record takes its own.
    pub fn upsert_subtree(
        &mut self,
        tx: &mut DetachedTransaction<'db>,
        key: &[u8],
        tree: PtrAddress,
    ) -> Result<()> {
        self.with_transaction(tx, |t| {
            t.mutate_root(|w, pre| {
                // the record owns one reference, taken here and given back if
                // the record is not written
                if !tree.is_null() {
                    w.ses.retain(tree)?;
                }
                let stored = w.upsert_step(pre, key, &tree.0.to_le_bytes(), VT_SUBTREE);
                if stored.is_err() && !tree.is_null() {
                    let _ = w.ses.release(tree);
                }
                stored
            })
        })
    }
    /// C++ `write_session::set_root(index, tree, sync)`: publishes `tree` as
    /// root `index` in one step and returns the commit's number. `tree` is a
    /// root the caller holds a reference to, and keeps: the root record takes
    /// its own. Like a transaction on the root, this waits for the root's
    /// writer (C++ `allocator::set` takes `_write_mutex`).
    pub fn publish_root(&mut self, index: u32, tree: PtrAddress, sync: SyncType) -> Result<u64> {
        let (current, writer) = self.ses.start_transaction(index)?;
        self.publish_with(current, writer, tree, sync)
    }
    /// [`WriteSession::publish_root`] without the wait: `Ok(None)` when
    /// another thread's transaction is the root's writer.
    pub fn try_publish_root(
        &mut self,
        index: u32,
        tree: PtrAddress,
        sync: SyncType,
    ) -> Result<Option<u64>> {
        match self.ses.try_start_transaction(index)? {
            Some((current, writer)) => self.publish_with(current, writer, tree, sync).map(Some),
            None => Ok(None),
        }
    }
    fn publish_with(
        &mut self,
        current: PtrAddress,
        writer: RootWriter<'db>,
        tree: PtrAddress,
        sync: SyncType,
    ) -> Result<u64> {
        // `start_transaction` took the root as a transaction's working tree;
        // nothing is edited here
        self.release_root(current)?;
        self.retain_root(tree)?; // the root record's reference
        match self.ses.transaction_commit_checked(writer, tree, sync) {
            Ok((old, version)) => {
                self.release_root(old)?;
                Ok(version)
            }
            Err(failed) => {
                // Before the exchange nothing names `tree`: the reference
                // taken for the record is given back. Behind it (a flush of
                // the commit failed) the record names `tree` and readers may
                // reach it: that reference is the record's.
                if failed.exchanged.is_none() {
                    let _ = self.release_root(tree);
                }
                Err(failed.error)
            }
        }
    }
    /// C++ `allocator_session::sync(st)`: everything this session has
    /// allocated or changed since its last sync becomes read-only and, as
    /// `sync` says, durable. Nothing is published. See
    /// [`sal::AllocatorSession::sync`].
    pub fn sync_session(&mut self, sync: SyncType) -> Result<()> {
        self.ses.sync(sync, &[])
    }
    /// The `sync_mode` the database was opened with (what `commit` applies).
    pub fn sync_mode(&self) -> SyncType {
        self.sync
    }
}

// A detached transaction moves with the structure that keeps it (the public
// interface's session state): it holds no lock guard.
const _: fn() = || {
    fn send<T: Send>() {}
    send::<DetachedTransaction<'static>>();
    send::<Transaction<'static, 'static>>();
};
