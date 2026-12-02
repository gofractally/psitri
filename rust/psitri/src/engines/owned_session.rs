//! A `sal_art_ref` database and its one write session, owned together.
//!
//! `sal_art_ref::WriteSession<'db>` borrows its `Database` mutably, so the two
//! cannot be fields of one struct in safe Rust; the public interface needs
//! exactly that (a database handle that sessions, transactions and cursors
//! share, as the C++ ones share `shared_ptr`s). This module is the one place
//! in the crate with `unsafe`, and it does one thing: it keeps the database in
//! a heap allocation it owns through a raw pointer, lets the session borrow it
//! for as long as this value lives, and frees the allocation only after the
//! session is gone.
#![allow(unsafe_code)]

use sal::Result;
use sal_art_ref as sa;

pub(super) struct OwnedSession {
    /// Declared (and dropped, see `end`) before the database it borrows.
    /// `'static` stands for "as long as `db` is allocated".
    session: Option<sa::WriteSession<'static>>,
    /// From `Box::into_raw`; freed in `end`, after `session`.
    db: *mut sa::Database,
}

impl OwnedSession {
    pub(super) fn new(db: sa::Database) -> Result<Self> {
        let db = Box::into_raw(Box::new(db));
        // SAFETY: `db` comes from `Box::into_raw` just above: it is valid,
        // aligned and nothing else refers to it. The reference made here is the
        // only access to the allocation until `end` frees it, and `end` first
        // drops the session, which is the only thing that holds the reference.
        // The allocation never moves (it is behind a raw pointer, not a `Box`
        // field that a move of `OwnedSession` would retag).
        let borrowed: &'static mut sa::Database = unsafe { &mut *db };
        match borrowed.start_write_session() {
            Ok(session) => Ok(OwnedSession {
                session: Some(session),
                db,
            }),
            Err(e) => {
                // SAFETY: no session was made, so nothing borrows the database;
                // the pointer is the one `Box::into_raw` returned and has not
                // been freed.
                drop(unsafe { Box::from_raw(db) });
                Err(e)
            }
        }
    }

    // Invariant the two accessors rely on, kept by this crate (they are not
    // visible outside `engines`): the session is only ever *used* through
    // them, never moved out of or replaced, so the session that `end` drops is
    // the one that borrows `db`. Everything `WriteSession`'s methods return
    // borrows from the `&self` / `&mut self` given here, not from `'static`.
    pub(super) fn get(&self) -> &sa::WriteSession<'static> {
        self.session.as_ref().expect("present until the end")
    }
    pub(super) fn get_mut(&mut self) -> &mut sa::WriteSession<'static> {
        self.session.as_mut().expect("present until the end")
    }

    /// Ends the session, then closes the database. Both are attempted; the
    /// first error is returned.
    fn end(&mut self) -> Result<()> {
        let finished = match self.session.take() {
            Some(session) => session.finish(),
            None => return Ok(()), // ended before
        };
        // SAFETY: the session, the only borrower of the database, was consumed
        // by `finish` above; `db` is the pointer `Box::into_raw` returned in
        // `new` and is freed exactly once (`session` is `None` from here on,
        // which is what the early return above tests).
        let db = unsafe { Box::from_raw(self.db) };
        let closed = db.close();
        finished.and(closed)
    }
    pub(super) fn close(mut self) -> Result<()> {
        self.end()
    }
}

impl Drop for OwnedSession {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // As `sal_art_ref` does: a store whose owner panicked may hold a
            // half-done write and is left marked open. The session and the
            // database are leaked rather than ended.
            if let Some(session) = self.session.take() {
                std::mem::forget(session);
            }
            return;
        }
        let _ = self.end();
    }
}
