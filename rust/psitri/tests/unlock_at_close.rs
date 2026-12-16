//! A store whose files the engine has given up can be opened at once,
//! whatever copies of their descriptors a child process still has.
//!
//! The engine locks every file of a store with `flock`, and such a lock
//! belongs to the open file, not to the descriptor: a close releases it only
//! when no copy of the descriptor is left. A child process has a copy of
//! every descriptor of its parent from its fork until its exec. So while any
//! thread of a process is starting a child, a store that the process closes
//! would stay locked until that exec, and an open made in that time would be
//! refused as locked although the close has returned (seen on Linux as one
//! test's reopen failing now and then beside a test that starts a process).
//! The engine therefore gives its locks up itself when it gives a file up.
mod common;
use common::*;

use psitri::{big, OpenMode, SyncMode};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::thread::JoinHandle;
use std::time::Duration;

fn open(dir: &Path, mode: OpenMode) -> sal::Result<big::Database> {
    let config = <psitri::BigEngine as TestEngine>::config(SyncMode::None);
    big::Database::open(dir, mode, &config)
}

/// A child process held between its fork and its exec: it has a copy of
/// every descriptor this process had open when [`ChildBeforeItsExec::start`]
/// returned. It goes on to its exec (and ends) when this value is dropped.
struct ChildBeforeItsExec {
    go: UnixStream,
    spawner: Option<JoinHandle<ExitStatus>>,
}
impl ChildBeforeItsExec {
    fn start() -> ChildBeforeItsExec {
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        // (`status` returns when the child has ended: on a thread of its own)
        let spawner = std::thread::spawn(move || {
            let mut command = Command::new("true");
            // SAFETY: between its fork and its exec the child writes one byte
            // to a socket and reads one from it, nothing else.
            unsafe {
                command.pre_exec(move || {
                    (&theirs).write_all(b"f")?; // forked
                    (&theirs).read_exact(&mut [0u8; 1]) // until told to go on
                });
            }
            command.status().unwrap()
        });
        ours.read_exact(&mut [0u8; 1])
            .expect("the child did not report its fork");
        ChildBeforeItsExec {
            go: ours,
            spawner: Some(spawner),
        }
    }
}
impl Drop for ChildBeforeItsExec {
    fn drop(&mut self) {
        let _ = self.go.write_all(b"g");
        let ended = self.spawner.take().map(JoinHandle::join);
        if !std::thread::panicking() {
            assert!(ended.unwrap().unwrap().success());
        }
    }
}

fn store_with_a_commit(dir: &Path) {
    let db = open(dir, OpenMode::CreateOrOpen).unwrap();
    let ws = db.start_write_session().unwrap();
    let mut tx = ws.start_transaction(0).unwrap();
    tx.upsert(b"key", b"value").unwrap();
    tx.commit().unwrap();
    drop(ws);
    db.close().unwrap();
}

#[test]
fn a_store_closed_while_a_child_process_is_starting_can_be_opened_at_once() {
    let scratch = Scratch::new("unlock-at-close-writer");
    let dir = scratch.path().join("db");
    store_with_a_commit(&dir);

    let db = open(&dir, OpenMode::OpenExisting).unwrap();
    let child = ChildBeforeItsExec::start(); // it has the store's descriptors now
    db.close().unwrap();
    // The close has returned: the store is nobody's.
    assert!(
        !sal::store_lock_held(&dir),
        "the store was still locked when its close had returned"
    );
    let db = open(&dir, OpenMode::OpenExisting)
        .expect("a store whose close has returned was refused to its next writer");
    db.close().unwrap();
    drop(child);
    open(&dir, OpenMode::OpenExisting).unwrap().close().unwrap();
}

#[test]
fn a_store_a_reader_has_closed_while_a_child_process_is_starting_takes_a_writer() {
    let scratch = Scratch::new("unlock-at-close-reader");
    let dir = scratch.path().join("db");
    store_with_a_commit(&dir);

    let reader = open(&dir, OpenMode::ReadOnly).unwrap();
    let child = ChildBeforeItsExec::start(); // it has the reader's descriptors now
    reader.close().unwrap();
    // A reader's locks are shared: they refuse a writer, and nobody else.
    let db = open(&dir, OpenMode::OpenExisting)
        .expect("a store whose only reader has closed it was refused to a writer");
    db.close().unwrap();
    drop(child);
}

/// The same when the last handle is dropped and not closed.
#[test]
fn a_store_dropped_while_a_child_process_is_starting_can_be_opened_at_once() {
    let scratch = Scratch::new("unlock-at-close-drop");
    let dir = scratch.path().join("db");
    store_with_a_commit(&dir);

    let db = open(&dir, OpenMode::OpenExisting).unwrap();
    let child = ChildBeforeItsExec::start();
    drop(db);
    let db = open(&dir, OpenMode::OpenExisting)
        .expect("a store whose last handle was dropped was refused to its next writer");
    db.close().unwrap();
    drop(child);
}
