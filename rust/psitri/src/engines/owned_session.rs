//! A `sal_art_ref` write session together with the database it borrows.
//!
//! `sal_art_ref::WriteSession<'db>` borrows its `Database`, and so does
//! everything a session gives that outlives one call (a detached transaction
//! holds its root's write lock, which borrows the allocator). The public
//! interface needs handles without lifetimes: sessions kept in structures,
//! moved to other threads, and keeping the database open while they live, as
//! the C++ sessions keep `shared_ptr`s. Safe Rust cannot put a value and
//! something that borrows it into one struct, so this module does, and it is
//! the one place in the crate with `unsafe` (one expression, in
//! [`OwnedSession::new`]).
//!
//! What makes it sound:
//!
//! * the database is in an `Arc` that this value holds for as long as it
//!   lives, so the allocation the session borrows neither moves nor is freed
//!   before the session;
//! * the session and everything else that carries the borrowed lifetime is in
//!   [`State`], declared before the `Arc` and therefore dropped before it (and
//!   taken out and ended first in [`OwnedSession::end`]);
//! * nothing with the borrowed lifetime leaves: the state is reached only
//!   through [`OwnedSession::with`], whose closure must work for *every*
//!   lifetime, so it cannot return or store anything that mentions this one
//!   (not the session, not a detached transaction, not `&Allocator`);
//! * the borrow is shared (`&Database`): other `Arc`s to the same database
//!   coexist with it. Exclusive access (`Database::close`) is only reached
//!   through `Arc::try_unwrap`, which succeeds only when every `OwnedSession`
//!   is gone.
#![allow(unsafe_code)]

use sal::Result;
use sal_art_ref as sa;
use sal_art_ref::DetachedTransaction;
use std::sync::Arc;

/// What lives as long as the session and borrows the database: the session,
/// and the transactions that are open in it (C++: the `transaction` and
/// `write_transaction` objects the node holds beside its session).
pub(super) struct State<'db> {
    pub(super) ws: sa::WriteSession<'db>,
    /// Open transactions by slot; the public handles hold the slot's number.
    pub(super) txs: Vec<Option<DetachedTransaction<'db>>>,
    /// Savepoints of open frames by slot (each owns a reference to a working
    /// tree: it carries the borrowed lifetime, so it stays here and the
    /// frame's handle holds the slot's number).
    pub(super) saved: Vec<Option<sa::DetachedSavepoint<'db>>>,
}

impl<'db> State<'db> {
    /// Keeps a transaction and returns its slot.
    pub(super) fn keep(&mut self, tx: DetachedTransaction<'db>) -> usize {
        match self.txs.iter().position(Option::is_none) {
            Some(slot) => {
                self.txs[slot] = Some(tx);
                slot
            }
            None => {
                self.txs.push(Some(tx));
                self.txs.len() - 1
            }
        }
    }
}

impl<'db> State<'db> {
    /// Keeps a savepoint and returns its slot.
    pub(super) fn keep_saved(&mut self, savepoint: sa::DetachedSavepoint<'db>) -> usize {
        match self.saved.iter().position(Option::is_none) {
            Some(slot) => {
                self.saved[slot] = Some(savepoint);
                slot
            }
            None => {
                self.saved.push(Some(savepoint));
                self.saved.len() - 1
            }
        }
    }
    pub(super) fn take_saved(&mut self, slot: usize) -> Option<sa::DetachedSavepoint<'db>> {
        self.saved.get_mut(slot).and_then(Option::take)
    }
}

pub(super) struct OwnedSession {
    /// Declared before `db`: dropped first. `'static` stands for "as long as
    /// `db` holds the database".
    state: Option<State<'static>>,
    /// Held, never read: it is what keeps the database where `state` borrows it.
    _db: Arc<sa::Database>,
}

impl OwnedSession {
    /// A new session of `db` (one of the allocator's 64), that the store's
    /// health figures count as one for `kind`.
    pub(super) fn new(db: Arc<sa::Database>, kind: sal::SessionKind) -> Result<Self> {
        // SAFETY: the pointer is to the `Database` inside the `Arc` this value
        // keeps in `db` until after `state` (the only holder of the reference
        // made here) has been dropped: see the module documentation. The
        // reference is shared, as are all other accesses through other `Arc`s.
        let borrowed: &'static sa::Database = unsafe { &*Arc::as_ptr(&db) };
        let ws = borrowed.start_session_for(kind)?;
        Ok(OwnedSession {
            state: Some(State {
                ws,
                txs: Vec::new(),
                saved: Vec::new(),
            }),
            _db: db,
        })
    }

    /// Runs `f` on the session. `f` is given the state at a lifetime it cannot
    /// name, so nothing that borrows the database can leave through `R`.
    pub(super) fn with<R>(&mut self, f: impl for<'db> FnOnce(&mut State<'db>) -> R) -> R {
        f(self.state.as_mut().expect("present until the end"))
    }

    /// Ends the session and reports what that found: transactions still open
    /// are aborted, the session's snapshots released, its segments handed
    /// over. (Dropping does the same without the report.)
    pub(super) fn end(mut self) -> Result<()> {
        let Some(mut state) = self.state.take() else {
            return Ok(());
        };
        let mut first = Ok(());
        // savepoints of frames never ended: given up through the session
        for savepoint in std::mem::take(&mut state.saved).into_iter().flatten() {
            let released = state.ws.release_savepoint(savepoint);
            if first.is_ok() {
                first = released;
            }
        }
        for tx in state.txs.drain(..).flatten() {
            let aborted = state.ws.abort_detached(tx);
            if first.is_ok() {
                first = aborted;
            }
        }
        let finished = state.ws.finish();
        // `self._db` is dropped when this returns: after the session.
        first.and(finished)
    }
}

impl Drop for OwnedSession {
    fn drop(&mut self) {
        // A thread that is unwinding leaves the store as it is (`sal_art_ref`
        // does the same): the working trees of open transactions stay
        // allocated and the next open recovers them, if the store is not
        // closed cleanly by someone else first.
        if let Some(state) = self.state.as_mut() {
            if !std::thread::panicking() {
                for tx in state.txs.drain(..).flatten() {
                    let _ = state.ws.abort_detached(tx);
                }
            }
        }
        // then `state` (the session), then `db`: field order
    }
}
