//! gofractally/psitri#64: a flush that failed is the store's failure from then
//! on ([`sal::Error::FlushFailed`]).
//!
//! A sync stores its positions before it protects and flushes the range (a
//! sync that closes a segment flushes the footer they are kept in). So after a
//! failed flush the segment says the range is synced: the same sync asked
//! again found nothing new and reported success for data that was never
//! flushed. The C++ engine ends the process at a failed flush; this one makes
//! the failure the store's, and every later sync, commit and close returns it
//! without flushing anything.
//!
//! The failures are made on the calling thread (`sal::testing_fail_flush`):
//! the system is not asked.
use sal::{
    testing_before_flush, testing_fail_flush, testing_flush_calls, Allocator, AllocatorSession,
    DestroyContext, Error, FlushCall, HeaderType, Object, ObjectTypeOps, OpenMode, PtrAddress,
    RecoveryContext, Result, RuntimeConfig, SyncType, FLUSH_FAILURE_EXIT_CODE,
};
use std::path::PathBuf;
use std::sync::Arc;

const EINTR: i32 = 4;
const EIO: i32 = 5;
const ENOMEM: i32 = 12;

struct Plain;
impl ObjectTypeOps for Plain {
    fn destroy(&self, _: Object<'_>, _: &mut DestroyContext<'_>) -> Result<()> {
        Ok(())
    }
    fn registered_types(&self) -> u128 {
        1 << 5
    }
    fn recovery_walk(&self, _: Object<'_>, _: &mut RecoveryContext<'_>) -> Result<()> {
        Ok(())
    }
}
const TYPE: HeaderType = HeaderType(5);

struct Scratch(PathBuf);
impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir =
            std::env::temp_dir().join(format!("sal-flush-failure-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Scratch(dir)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn open(dir: &Scratch) -> Arc<Allocator> {
    let cfg = RuntimeConfig {
        max_pinned_cache_size_mb: 0,
        enable_read_cache: 0,
        ..RuntimeConfig::default()
    };
    Arc::new(Allocator::open_read_write(&dir.0, cfg, OpenMode::CreateNew, Box::new(Plain)).unwrap())
}
fn object(ses: &mut AllocatorSession<'_>) -> PtrAddress {
    ses.alloc(TYPE, 4096, &[], |_, _| {}).unwrap()
}
/// A first commit that goes through: root 0 is the object returned.
fn committed(ses: &mut AllocatorSession<'_>, st: SyncType) -> PtrAddress {
    let first = object(ses);
    let (_, writer) = ses.start_transaction(0).unwrap();
    ses.transaction_commit(writer, first, st).unwrap();
    first
}
/// The store's flush failure, as `operation` with `os_error`.
#[track_caller]
fn assert_failed<T: std::fmt::Debug>(outcome: Result<T>, operation: &str, os_error: i32) {
    match outcome {
        Err(Error::FlushFailed {
            operation: found,
            os_error: errno,
            ..
        }) => assert_eq!((found, errno), (operation, os_error)),
        other => panic!("not the store's flush failure: {other:?}"),
    }
}
/// The root as a reader of this process sees it.
fn root(ses: &mut AllocatorSession<'_>) -> PtrAddress {
    let root = ses.get_root(0).unwrap();
    ses.release(root).unwrap(); // the reference `get_root` took
    root
}

/// The shape of the issue: a sync whose `msync` failed, and the same sync
/// asked again. And everything else the store is asked to make durable
/// afterwards.
#[test]
fn a_sync_whose_msync_failed_is_not_reported_done_by_the_next_one() {
    assert_eq!(FLUSH_FAILURE_EXIT_CODE, 74); // sal::durable_io_failure_exit_code
    let dir = Scratch::new("msync");
    let a = open(&dir);
    let mut ses = AllocatorSession::new(&a).unwrap();
    let first = committed(&mut ses, SyncType::MsyncSync);
    assert!(a.flush_failure().is_none());

    let second = object(&mut ses);
    let msyncs = testing_flush_calls(FlushCall::Msync);
    testing_fail_flush(FlushCall::Msync, 0, EIO);
    assert_failed(ses.sync(SyncType::MsyncSync, &[]), "msync of a sync", EIO);
    assert_eq!(testing_flush_calls(FlushCall::Msync), msyncs + 1);
    assert!(a.flush_failure().unwrap().is_flush_failure());

    // The same sync again: the segment says the range is synced, and it was
    // never flushed. (Before: `Ok`, having flushed nothing.)
    assert_failed(ses.sync(SyncType::MsyncSync, &[]), "msync of a sync", EIO);
    // a sync that carries root information, one that flushes nothing
    assert_failed(
        ses.sync(SyncType::MsyncSync, b"root"),
        "msync of a sync",
        EIO,
    );
    assert_failed(ses.sync(SyncType::None, &[]), "msync of a sync", EIO);
    // a commit, flushing or not: the root stays what it was
    for st in [SyncType::MsyncSync, SyncType::Fsync, SyncType::None] {
        let (was, writer) = ses.start_transaction(0).unwrap();
        assert_eq!(was, first);
        assert_failed(
            ses.transaction_commit(writer, second, st),
            "msync of a sync",
            EIO,
        );
        assert_eq!(root(&mut ses), first);
    }
    // another session of the store
    let mut other = AllocatorSession::new(&a).unwrap();
    object(&mut other);
    assert_failed(other.sync(SyncType::MsyncSync, &[]), "msync of a sync", EIO);
    // nothing of all that asked the system for a flush
    assert_eq!(testing_flush_calls(FlushCall::Msync), msyncs + 1);

    // The sessions end with the failure, and the store is not closed: it
    // stays as a process that died would leave it.
    assert_failed(other.finish(), "msync of a sync", EIO);
    assert_failed(ses.finish(), "msync of a sync", EIO);
    let a = Arc::try_unwrap(a).ok().expect("the only owner");
    assert_failed(a.close(), "msync of a sync", EIO);
}

/// An interrupted `msync` is asked again, as an interrupted `fsync` always
/// was (C++ `checked_durable_io`): it is not a failure. One call more than
/// the same sync makes when nothing interrupts it.
#[test]
fn an_interrupted_msync_is_asked_again() {
    let dir = Scratch::new("eintr");
    let a = open(&dir);
    let mut ses = AllocatorSession::new(&a).unwrap();
    let msyncs_of_a_sync = |ses: &mut AllocatorSession<'_>, interrupted: bool| {
        object(ses);
        let before = testing_flush_calls(FlushCall::Msync);
        if interrupted {
            testing_fail_flush(FlushCall::Msync, 0, EINTR);
        }
        ses.sync(SyncType::MsyncSync, &[]).unwrap();
        testing_flush_calls(FlushCall::Msync) - before
    };
    let healthy = msyncs_of_a_sync(&mut ses, false);
    assert!(healthy >= 1);
    assert_eq!(msyncs_of_a_sync(&mut ses, true), healthy + 1);
    assert!(a.flush_failure().is_none());

    // and an interrupted fsync, at a commit
    let fsyncs_of_a_commit = |ses: &mut AllocatorSession<'_>, interrupted: bool| {
        let next = object(ses);
        let (was, writer) = ses.start_transaction(0).unwrap();
        let before = testing_flush_calls(FlushCall::Fsync);
        if interrupted {
            testing_fail_flush(FlushCall::Fsync, 0, EINTR);
        }
        ses.transaction_commit(writer, next, SyncType::Fsync)
            .unwrap();
        if !was.is_null() {
            ses.release(was).unwrap();
        }
        testing_flush_calls(FlushCall::Fsync) - before
    };
    let healthy = fsyncs_of_a_commit(&mut ses, false);
    assert!(healthy >= 1);
    assert_eq!(fsyncs_of_a_commit(&mut ses, true), healthy + 1);
    assert!(a.flush_failure().is_none());

    ses.finish().unwrap();
    Arc::try_unwrap(a)
        .ok()
        .expect("the only owner")
        .close()
        .unwrap();
}

/// The protection of a sync that fails is the same failure (C++: the same
/// end of the process as a failed `msync`).
#[test]
fn a_sync_whose_mprotect_failed_is_the_stores_failure_too() {
    let dir = Scratch::new("mprotect");
    let a = open(&dir);
    let mut ses = AllocatorSession::new(&a).unwrap();
    object(&mut ses);
    testing_fail_flush(FlushCall::Mprotect, 0, ENOMEM);
    assert_failed(
        ses.sync(SyncType::Mprotect, &[]),
        "mprotect of a sync",
        ENOMEM,
    );
    // (before: `Ok`, with nothing protected)
    assert_failed(
        ses.sync(SyncType::Mprotect, &[]),
        "mprotect of a sync",
        ENOMEM,
    );
    assert_failed(ses.finish(), "mprotect of a sync", ENOMEM);
    let a = Arc::try_unwrap(a).ok().expect("the only owner");
    assert_failed(a.close(), "mprotect of a sync", ENOMEM);
}

/// A commit's flush of the segment file, before the root record is stored:
/// the commit is refused, the root is what it was.
#[test]
fn a_commit_whose_fsync_failed_before_the_record_leaves_the_root() {
    let dir = Scratch::new("fsync");
    let a = open(&dir);
    let mut ses = AllocatorSession::new(&a).unwrap();
    let first = committed(&mut ses, SyncType::Fsync);
    let second = object(&mut ses);
    let (_, writer) = ses.start_transaction(0).unwrap();
    testing_fail_flush(FlushCall::Fsync, 0, EIO);
    assert_failed(
        ses.transaction_commit(writer, second, SyncType::Fsync),
        "fsync of the segment file",
        EIO,
    );
    assert_eq!(root(&mut ses), first);
    // the failure that stays is the first one, whatever is asked next
    assert_failed(
        ses.sync(SyncType::MsyncSync, &[]),
        "fsync of the segment file",
        EIO,
    );
}

/// The flush behind the record: the record was stored, so readers of this
/// process see the new root. The commit is refused all the same, it is not
/// durable, and the store's next open decides which root it has (a commit that
/// was not acknowledged is not promised to be rolled back: the C++ contract).
#[test]
fn a_commit_whose_flush_failed_behind_the_record_is_refused_though_the_root_shows() {
    let dir = Scratch::new("behind");
    let a = open(&dir);
    let mut ses = AllocatorSession::new(&a).unwrap();
    let first = committed(&mut ses, SyncType::MsyncSync);
    let flushes = a.commit_flushes();
    let second = object(&mut ses);
    let (was, writer) = ses.start_transaction(0).unwrap();
    assert_eq!(was, first);
    // At this level a commit's two passes each sync the roots file, with one
    // fsync: the second of them is the one behind the record.
    testing_fail_flush(FlushCall::Fsync, 1, EIO);
    assert_failed(
        ses.transaction_commit(writer, second, SyncType::MsyncSync),
        "sync of the roots file",
        EIO,
    );
    assert_eq!(a.commit_flushes(), flushes + 2);
    assert_eq!(root(&mut ses), second);
    assert!(a.flush_failure().is_some());
}

/// A commit of another thread that was under way when the flush failed: past
/// every check a commit makes on its way in, in front of its last flush call.
/// Its own calls all succeed. The store's failure is its answer all the same:
/// it is not reported done by a store that has stopped.
#[test]
fn a_commit_under_way_when_another_threads_flush_failed_is_not_reported_done() {
    let dir = Scratch::new("under-way");
    let a = open(&dir);
    let mut ses = AllocatorSession::new(&a).unwrap();
    committed(&mut ses, SyncType::Fsync);
    let (at_its_last_call, waiting) = std::sync::mpsc::channel::<()>();
    let (go_on, may_go_on) = std::sync::mpsc::channel::<()>();
    let outcome = std::thread::scope(|scope| {
        let a = &a;
        let other = scope.spawn(move || {
            let mut ses = AllocatorSession::new(a).unwrap();
            // a first commit of root 1, which goes through: its fsync calls
            let first = object(&mut ses);
            let (_, writer) = ses.start_transaction(1).unwrap();
            let before = testing_flush_calls(FlushCall::Fsync);
            ses.transaction_commit(writer, first, SyncType::Fsync)
                .unwrap();
            let calls = (testing_flush_calls(FlushCall::Fsync) - before) as u32;
            assert!(calls >= 2, "{calls} fsync calls in a commit that flushes");
            // the second stops in front of its last one
            let second = object(&mut ses);
            let (_, writer) = ses.start_transaction(1).unwrap();
            testing_before_flush(
                FlushCall::Fsync,
                calls - 1,
                Box::new(move || {
                    at_its_last_call.send(()).unwrap();
                    may_go_on.recv().unwrap();
                }),
            );
            let outcome = ses.transaction_commit(writer, second, SyncType::Fsync);
            assert_eq!(
                testing_flush_calls(FlushCall::Fsync) - before,
                2 * calls as u64,
                "the commit made its last call, and the system was asked"
            );
            let _ = ses.finish();
            outcome
        });
        let go_on = go_on; // (dropped with this closure: nobody waits for ever)
        waiting.recv().unwrap();
        // meanwhile a sync of this thread fails
        object(&mut ses);
        testing_fail_flush(FlushCall::Msync, 0, EIO);
        assert_failed(ses.sync(SyncType::MsyncSync, &[]), "msync of a sync", EIO);
        go_on.send(()).unwrap();
        other.join().unwrap()
    });
    assert_failed(outcome, "msync of a sync", EIO);
    let _ = ses.finish();
}

/// The compactor's thread ends once a flush of the store has failed: nothing
/// it moved could be made durable, and nothing it emptied given out again.
#[test]
fn the_compactor_ends_once_a_flush_has_failed() {
    let dir = Scratch::new("compactor");
    let a = open(&dir);
    let mut ses = AllocatorSession::new(&a).unwrap();
    committed(&mut ses, SyncType::MsyncSync);
    let mut bg = Allocator::start_background_threads(&a).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(!bg.compactor_finished(), "it runs while the store is whole");

    object(&mut ses);
    testing_fail_flush(FlushCall::Msync, 0, EIO);
    assert_failed(ses.sync(SyncType::MsyncSync, &[]), "msync of a sync", EIO);
    let waited = std::time::Instant::now();
    while !bg.compactor_finished() && waited.elapsed() < std::time::Duration::from_secs(10) {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(
        bg.compactor_finished(),
        "the compactor went on after the flush failure"
    );
    assert!(bg.stop(), "it ended by itself, not by a panic");
    let _ = ses.finish();
}

thread_local! {
    static KEPT: std::cell::RefCell<Option<Arc<Allocator>>> =
        const { std::cell::RefCell::new(None) };
}
/// A store a thread keeps in its own storage is dropped when the thread ends,
/// and closes there: it flushes while the thread's storage is being taken
/// down. The test hooks above live in such storage too, and theirs, made at
/// the thread's first flush, is gone by then (the later one goes first). A
/// flush must not depend on it.
#[test]
fn a_store_a_thread_keeps_to_its_end_still_closes() {
    let dir = Scratch::new("thread-end");
    let path = dir.0.clone();
    std::thread::spawn(move || {
        // this thread's storage for the store first, before any flush of it
        KEPT.with(|kept| assert!(kept.borrow().is_none()));
        // (a store that flushes when it closes)
        let cfg = RuntimeConfig {
            max_pinned_cache_size_mb: 0,
            enable_read_cache: 0,
            sync_mode: SyncType::Fsync as i32,
            ..RuntimeConfig::default()
        };
        let a = Arc::new(
            Allocator::open_read_write(&path, cfg, OpenMode::CreateNew, Box::new(Plain)).unwrap(),
        );
        let mut ses = AllocatorSession::new(&a).unwrap();
        committed(&mut ses, SyncType::Fsync);
        assert!(testing_flush_calls(FlushCall::Fsync) > 0);
        ses.finish().unwrap();
        KEPT.with(|kept| *kept.borrow_mut() = Some(a));
    })
    .join()
    .unwrap();
    // it was closed, and cleanly: the next owner opens it
    let cfg = RuntimeConfig {
        max_pinned_cache_size_mb: 0,
        enable_read_cache: 0,
        sync_mode: SyncType::Fsync as i32,
        ..RuntimeConfig::default()
    };
    let a =
        Allocator::open_read_write(&dir.0, cfg, OpenMode::OpenExisting, Box::new(Plain)).unwrap();
    assert!(a.flush_failure().is_none());
    a.close().unwrap();
}
