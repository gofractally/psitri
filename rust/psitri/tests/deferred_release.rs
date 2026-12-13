//! Deferred release (`sal::release`): the C++ release thread and its queues.
//!
//! * `radix_engine_tests.cpp` "big scattered drop fully drains via the
//!   pending poll": the pending count alone says when a count of the store's
//!   objects is exact.
//! * `shared_tree_tests.cpp` "readers on shared snapshots run beside the
//!   writer": trees dropped on other threads, and one dropped right before
//!   the close, leak nothing; the next open needs no recovery.
//! * The counters: what was queued, posted, destroyed where.
mod common;
use common::*;

use psitri::big::RecoveryMode;
use psitri::{big, BigEngine, OpenMode, SyncMode};
use std::time::{Duration, Instant};

fn config() -> big::Config {
    <BigEngine as TestEngine>::config(SyncMode::None)
}
fn open(temp: &Scratch, mode: OpenMode) -> big::Database {
    big::Database::open(temp.path(), mode, &config()).unwrap()
}
/// A root of `keys` keys written one commit each (its nodes scattered over
/// many segments, as a log that grew would be).
fn scattered(ws: &big::WriteSession, root: u32, keys: u32) {
    for i in 0..keys {
        let mut tx = ws.start_transaction(root).unwrap();
        tx.upsert(format!("log{i}").as_bytes(), b"logvalue_logvalue_logvalue")
            .unwrap();
        tx.commit().unwrap();
    }
}
/// A root of `keys` keys in one commit.
fn filled(ws: &big::WriteSession, root: u32, keys: u32) {
    let mut tx = ws.start_transaction(root).unwrap();
    for i in 0..keys {
        tx.upsert(format!("key{i:07}").as_bytes(), &[i as u8; 48])
            .unwrap();
    }
    tx.commit().unwrap();
}

#[test]
fn a_big_scattered_drop_fully_drains_by_the_pending_count_alone() {
    let temp = Scratch::new("release-big-drop");
    let db = open(&temp, OpenMode::CreateOnly);
    let ws = db.start_write_session().unwrap();
    scattered(&ws, 0, 60_000);
    assert!(db.wait_for_compactor(Duration::from_secs(60)).unwrap());
    let before = db.release_stats().unwrap();
    assert!(before.thread_running);
    let objects = db.object_count().unwrap();
    assert!(objects > 1000, "{objects}");

    // the whole tree given up in one step
    let started = Instant::now();
    ws.set_root(0, &big::Tree::default()).unwrap();
    let gave_up_in = started.elapsed();
    // ONLY the pending count is polled (no waiting for the object count to
    // stop moving): it must cover what the release thread has popped and is
    // still destroying, or this reads thousands high
    for _ in 0..30_000 {
        if db.pending_releases().unwrap() == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(db.pending_releases().unwrap(), 0);
    assert_eq!(
        db.object_count().unwrap(),
        0,
        "nothing in flight, nothing stranded"
    );

    let after = db.release_stats().unwrap();
    let inline = after.destroyed_inline - before.destroyed_inline;
    let background = after.destroyed_background - before.destroyed_background;
    println!(
        "big drop: {objects} objects; set_root returned in {gave_up_in:?}; destroyed {inline} by the writer, \
         {background} by the release thread; queued {}, queue full {}; release thread busy {:?} in {} passes ({} idle)",
        after.queued - before.queued,
        after.queue_full - before.queue_full,
        Duration::from_nanos(after.busy_nanos - before.busy_nanos),
        after.passes - before.passes,
        after.idle_passes - before.idle_passes,
    );
    assert_eq!(
        inline + background,
        objects,
        "every object was destroyed once"
    );
    assert!(
        inline <= psitri::INLINE_DESTROY_BUDGET as u64,
        "the writer's share is bounded: {inline}"
    );
    assert!(after.queued > before.queued, "the rest was queued");
    assert_eq!(after.entries_still_shared, 0);
    assert_eq!(after.entries_without_location, 0);
    // and the health figures carry the same counters
    let health = db.health().unwrap();
    assert_eq!(
        health.release.destroyed_background,
        after.destroyed_background
    );
    assert_eq!(health.release.pending, 0);
}

#[test]
fn trees_dropped_on_other_threads_and_right_before_the_close_leak_nothing() {
    let temp = Scratch::new("release-shared");
    let kept_objects;
    {
        let db = open(&temp, OpenMode::CreateOnly);
        let ws = db.start_write_session().unwrap();
        filled(&ws, 0, 20_000);
        filled(&ws, 1, 500); // stays
        assert!(db.wait_for_compactor(Duration::from_secs(60)).unwrap());
        let kept = {
            let only_root_1 = db.object_count().unwrap();
            only_root_1
        };
        let before = db.release_stats().unwrap();
        // the last holders of root 0's tree are handles on other threads
        let shared = ws.get_root(0).unwrap().share();
        ws.set_root(0, &big::Tree::default()).unwrap();
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let shared = shared.clone();
                let db = db.clone();
                std::thread::spawn(move || {
                    // read through it, then drop it here
                    let rs = db.start_read_session().unwrap();
                    let mut c = rs.borrow_cursor(&shared).unwrap();
                    assert!(c.seek_begin().unwrap());
                    let started = Instant::now();
                    drop(c);
                    drop(shared);
                    started.elapsed()
                })
            })
            .collect();
        let started = Instant::now();
        drop(shared);
        let mut slowest = started.elapsed();
        for h in handles {
            slowest = slowest.max(h.join().unwrap());
        }
        assert!(db.wait_for_compactor(Duration::from_secs(60)).unwrap());
        let after = db.release_stats().unwrap();
        println!(
            "shared drop: slowest drop {slowest:?}; posted {}, destroyed {} inline and {} by the release thread",
            after.posted - before.posted,
            after.destroyed_inline - before.destroyed_inline,
            after.destroyed_background - before.destroyed_background
        );
        assert!(
            after.posted > before.posted,
            "a dropped tree is posted, not destroyed where it is dropped"
        );
        assert_eq!(
            after.destroyed_inline, before.destroyed_inline,
            "no thread that dropped a handle destroyed anything"
        );
        // root 1 is what is left; `kept` was counted with root 0 still there
        let _ = kept;
        kept_objects = {
            let mut tx = ws.start_transaction(0).unwrap();
            tx.upsert(b"x", b"y").unwrap();
            tx.abort().unwrap();
            assert!(db.wait_for_compactor(Duration::from_secs(60)).unwrap());
            db.object_count().unwrap()
        };
        // one more tree, dropped right before the close: nothing waits for it
        filled(&ws, 2, 20_000);
        let last = ws.get_root(2).unwrap().share();
        ws.set_root(2, &big::Tree::default()).unwrap();
        drop(last);
        drop(ws);
        db.close().unwrap(); // applies what is still queued or posted
    }
    let db = open(&temp, OpenMode::OpenExisting);
    assert_eq!(
        db.recovery_performed(),
        RecoveryMode::None,
        "a clean close: no recovery ran"
    );
    assert_eq!(
        db.object_count().unwrap(),
        kept_objects,
        "and nothing was leaked across it"
    );
}

#[test]
fn a_reader_that_was_the_last_holder_does_not_run_the_teardown() {
    let temp = Scratch::new("release-reader");
    let db = open(&temp, OpenMode::CreateOnly);
    let ws = db.start_write_session().unwrap();
    filled(&ws, 0, 30_000);
    assert!(db.wait_for_compactor(Duration::from_secs(60)).unwrap());
    let objects = db.object_count().unwrap();
    let rs = db.start_read_session().unwrap();
    let snapshot = rs.get_root(0).unwrap();
    assert!(snapshot.get(b"key0000000").unwrap().is_some());
    // the writer replaces the tree: the reader's snapshot is now its only holder
    ws.set_root(0, &big::Tree::default()).unwrap();
    assert!(db.wait_for_compactor(Duration::from_secs(60)).unwrap());
    assert_eq!(
        db.object_count().unwrap(),
        objects,
        "the snapshot keeps all of it"
    );
    let before = db.release_stats().unwrap();
    let started = Instant::now();
    drop(snapshot);
    let dropped_in = started.elapsed();
    assert!(db.wait_for_compactor(Duration::from_secs(60)).unwrap());
    let after = db.release_stats().unwrap();
    println!(
        "reader drop of {objects} objects returned in {dropped_in:?}; release thread destroyed {}",
        after.destroyed_background - before.destroyed_background
    );
    assert_eq!(db.object_count().unwrap(), 0);
    assert_eq!(
        after.destroyed_inline, before.destroyed_inline,
        "the reader destroyed nothing"
    );
    assert_eq!(
        after.destroyed_background - before.destroyed_background,
        objects
    );
}

#[test]
fn a_common_release_is_finished_by_the_writer_and_queues_nothing() {
    // a commit that replaces a few rows gives up a copy-on-write path: a
    // handful of nodes, destroyed at once by the writer, nothing queued
    let temp = Scratch::new("release-common");
    let db = open(&temp, OpenMode::CreateOnly);
    let ws = db.start_write_session().unwrap();
    filled(&ws, 0, 20_000);
    assert!(db.wait_for_compactor(Duration::from_secs(60)).unwrap());
    let before = db.release_stats().unwrap();
    for i in 0..200u32 {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(format!("key{:07}", i * 97).as_bytes(), &[1; 48])
            .unwrap();
        tx.commit().unwrap();
    }
    let after = db.release_stats().unwrap();
    assert!(
        after.destroyed_inline > before.destroyed_inline,
        "replaced paths were destroyed by the writer"
    );
    assert_eq!(after.queued, before.queued, "nothing was queued");
    assert_eq!(after.destroyed_background, before.destroyed_background);
    assert_eq!(db.pending_releases().unwrap(), 0);
}

#[test]
fn what_readers_hold_is_reported_with_its_age() {
    let temp = Scratch::new("release-held");
    let db = open(&temp, OpenMode::CreateOnly);
    let ws = db.start_write_session().unwrap();
    assert_eq!(db.held_trees(), big::HeldTrees::default());
    filled(&ws, 0, 2000);
    // a reader takes the head and keeps it while two more blocks are written
    let rs = db.start_read_session().unwrap();
    let old = rs.get_root(0).unwrap();
    let copy = old.clone(); // a copy of a handle is the same hold
    std::thread::sleep(Duration::from_millis(1100));
    filled(&ws, 0, 2100);
    let newer = rs.get_root(0).unwrap();
    let held = db.held_trees();
    assert_eq!((held.count, held.distinct), (2, 2), "{held:?}");
    assert_eq!(
        (held.over_1s, held.over_10s, held.over_60s),
        (1, 0, 0),
        "{held:?}"
    );
    assert!(held.oldest_ms >= 1100, "{held:?}");
    assert_eq!(held.oldest.len(), 2);
    assert!(held.oldest[0].1 >= held.oldest[1].1, "oldest first");
    // the same tree taken twice is two holds of one tree
    let again = rs.get_root(0).unwrap();
    let held = db.held_trees();
    assert_eq!((held.count, held.distinct), (3, 2), "{held:?}");
    // given back, they are gone from the report
    drop((old, copy, again));
    let held = db.held_trees();
    assert_eq!(
        (held.count, held.distinct, held.over_1s),
        (1, 1, 0),
        "{held:?}"
    );
    drop(newer);
    assert_eq!(db.held_trees().count, 0);
}
