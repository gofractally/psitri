//! The health figures through the public interface (gofractally/psibase#2396):
//! the operation totals are the operations performed, by kind; the reader
//! handle a sampler keeps; and how the previous owner left the store.
mod common;
use common::*;

use psitri::{big, OpenMode, SyncMode};
use sal::shutdown_record::PriorShutdown;
use sal::SessionOperation as Op;
use std::path::Path;
use std::process::Command;

type Ops = [u64; sal::SESSION_OPERATION_COUNT];

fn config() -> big::Config {
    <psitri::BigEngine as TestEngine>::config(SyncMode::None)
}
fn open(dir: &Path) -> big::Database {
    big::Database::open(dir, OpenMode::CreateOrOpen, &config()).unwrap()
}
fn key(i: u32) -> Vec<u8> {
    format!("key-{i:08}").into_bytes()
}
fn value(i: u32) -> Vec<u8> {
    format!("value {i}").into_bytes()
}
fn check(what: &str, got: &Ops, want: &Ops) {
    for (i, name) in sal::SESSION_OPERATION_NAMES.iter().enumerate() {
        assert_eq!(
            got[i], want[i],
            "{what}: {name}\ngot  {got:?}\nwant {want:?}"
        );
    }
}

#[test]
fn the_operation_totals_are_the_operations_performed_by_kind() {
    let scratch = Scratch::new("health-ops");
    let db = open(&scratch.path().join("db"));
    let reader = db.health_reader().unwrap();
    let mut expect: Ops = [0; sal::SESSION_OPERATION_COUNT];
    check("at open", &reader.sample().unwrap().operations, &expect);

    let ws = db.start_write_session().unwrap();
    {
        let mut tx = ws.start_transaction(0).unwrap();
        for i in 0..100 {
            tx.upsert(&key(i), &value(i)).unwrap();
        }
        expect[Op::TxnUpsert as usize] += 100;
        for i in 0..10 {
            assert_eq!(tx.remove(&key(i)).unwrap(), 0);
        }
        assert_eq!(tx.remove(b"absent").unwrap(), -1);
        expect[Op::TxnRemove as usize] += 11;
        // 10..19: what the range remove does inside counts nothing
        assert_eq!(tx.remove_range_counted(&key(10), &key(20)).unwrap(), 10);
        expect[Op::TxnRemoveRangeCounted as usize] += 1;
        for i in 18..23 {
            assert_eq!(tx.get(&key(i)).unwrap().is_some(), i >= 20);
        }
        assert!(tx.get_with(&key(50), |_| {}).unwrap());
        assert!(tx.get_any(&key(51)).unwrap().is_some());
        expect[Op::TxnGet as usize] += 7;
        tx.commit().unwrap();
    }
    check(
        "after the transaction",
        &db.health().unwrap().operations,
        &expect,
    );

    let rs = db.start_read_session().unwrap();
    {
        let mut c = rs.create_cursor(0).unwrap();
        for i in 20..27 {
            assert_eq!(c.get(&key(i)).unwrap(), Some(value(i)));
        }
        assert!(!c.get_with(&key(5), |_| {}).unwrap());
        expect[Op::CursorGet as usize] += 8;

        assert!(c.lower_bound(&key(0)).unwrap());
        assert_eq!(c.key(), key(20));
        assert!(c.lower_bound(&key(30)).unwrap());
        assert!(!c.lower_bound(b"zzz").unwrap());
        expect[Op::CursorLowerBound as usize] += 3;

        assert!(c.upper_bound(&key(25)).unwrap());
        assert!(!c.upper_bound(b"a").unwrap());
        expect[Op::CursorUpperBound as usize] += 2;

        // A scan: most steps are answered from what the cursor read ahead,
        // without entering the session; every one is counted all the same.
        let mut seen = 0;
        assert!(c.seek_begin().unwrap());
        expect[Op::CursorSeek as usize] += 1;
        loop {
            assert!(c.value().unwrap().is_some());
            expect[Op::CursorValue as usize] += 1;
            seen += 1;
            let more = c.next().unwrap();
            expect[Op::CursorNext as usize] += 1;
            if !more {
                break;
            }
        }
        assert_eq!(seen, 80);
        assert!(!c.next().unwrap()); // at the end: a call, and counted
        expect[Op::CursorNext as usize] += 1;

        assert!(c.seek_last().unwrap());
        expect[Op::CursorSeek as usize] += 1;
        for _ in 0..5 {
            assert!(c.prev().unwrap());
        }
        expect[Op::CursorPrev as usize] += 5;
        assert_eq!(c.value_size().unwrap(), Some(value(94).len() as u64));
        expect[Op::CursorValueSize as usize] += 1;
        assert!(c.get_value(|_| {}).unwrap());
        expect[Op::CursorValue as usize] += 1;

        // a copy owes nothing of what the original did
        let mut copy = c.clone();
        assert!(copy.next().unwrap());
        expect[Op::CursorNext as usize] += 1;
        // (both are dropped here: what they still owe is written)
    }
    // a tree's point read is a cursor read; a nested tree is looked up by a find
    let tree = ws.get_root(0).unwrap();
    assert!(tree.get(&key(33)).unwrap().is_some());
    assert!(tree.get_any(&key(34)).unwrap().is_some());
    expect[Op::CursorGet as usize] += 2;
    assert!(tree.get_subtree(&key(35)).unwrap().is_none());
    expect[Op::CursorFind as usize] += 1;

    let h = reader.sample().unwrap();
    check("after the reads", &h.operations, &expect);
    // what this engine does not have stays 0
    for never in [
        Op::CursorCountKeys,
        Op::CursorKeyInfo,
        Op::TxnLowerBound,
        Op::TxnUpperBound,
        Op::TxnInsert,
        Op::TxnUpdate,
        Op::TxnUpsertSorted,
        Op::TxnRemoveRangeAny,
        Op::TreeUpsert,
        Op::TreeRemove,
        Op::TreeRemoveRangeAny,
        Op::TreeRemoveRangeCounted,
    ] {
        assert_eq!(h.operations[never as usize], 0, "{never:?}");
    }
    assert!(h.bytes_written > 0);
    assert!(h.sessions >= 3); // the database's own, the writer's, the reader's

    drop((tree, rs, ws));
    // The handle does not keep the store open, and answers nothing once it is gone.
    db.close().unwrap();
    assert!(reader.sample().is_none());
}

#[test]
fn a_sampler_thread_reads_while_writers_write() {
    let scratch = Scratch::new("health-sampler");
    let db = open(&scratch.path().join("db"));
    let reader = db.health_reader().unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    const WRITERS: u32 = 3;
    const PER_WRITER: u32 = 20_000;
    std::thread::scope(|scope| {
        let sampler = scope.spawn(|| {
            let mut last = reader.sample().unwrap();
            let mut samples = 0u64;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let now = reader.sample().unwrap();
                for (a, b) in now.operations.iter().zip(&last.operations) {
                    assert!(a >= b, "an operation total went back");
                }
                assert!(now.bytes_written >= last.bytes_written);
                last = now;
                samples += 1;
            }
            samples
        });
        let writers: Vec<_> = (0..WRITERS)
            .map(|w| {
                let db = &db;
                scope.spawn(move || {
                    let ws = db.start_write_session().unwrap();
                    for batch in 0..PER_WRITER / 100 {
                        let mut tx = ws.start_transaction(w).unwrap();
                        for i in 0..100 {
                            tx.upsert(&key(batch * 100 + i), &value(i)).unwrap();
                        }
                        tx.commit().unwrap();
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(sampler.join().unwrap() > 0);
    });
    // each writer counted in its own row; the sum is all of them
    let h = reader.sample().unwrap();
    assert_eq!(
        h.operations[Op::TxnUpsert as usize],
        (WRITERS * PER_WRITER) as u64
    );
    db.close().unwrap();
}

/// The child of the test below: opens the store, writes, and ends without
/// closing it.
#[test]
#[ignore = "the process of the prior-shutdown test: started by it"]
fn child_leaves_the_store_open() {
    let Some(dir) = std::env::var_os("PSITRI_HEALTH_DIR") else {
        return;
    };
    let db = open(Path::new(&dir));
    let ws = db.start_write_session().unwrap();
    let mut tx = ws.start_transaction(0).unwrap();
    tx.upsert(b"k2", b"v2").unwrap();
    tx.commit().unwrap();
    std::process::exit(0); // no destructor runs: the store stays marked open
}

#[test]
fn how_the_previous_owner_left_the_store() {
    let scratch = Scratch::new("health-prior");
    let dir = scratch.path().join("db");
    {
        let db = open(&dir);
        assert_eq!(
            db.health().unwrap().prior_shutdown,
            Some(PriorShutdown::Clean)
        ); // new
        let ws = db.start_write_session().unwrap();
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"k", b"v").unwrap();
        tx.commit().unwrap();
        drop(ws);
        db.close().unwrap();
    }
    {
        let db = open(&dir);
        let reader = db.health_reader().unwrap();
        assert_eq!(
            reader.sample().unwrap().prior_shutdown,
            Some(PriorShutdown::Clean)
        );
        // constant for the run: the record says "open" now, a sample does not read it
        assert!(!big::Database::closed_cleanly(&dir));
        assert_eq!(
            reader.sample().unwrap().prior_shutdown,
            Some(PriorShutdown::Clean)
        );
        db.close().unwrap();
    }
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "child_leaves_the_store_open"])
        .env("PSITRI_HEALTH_DIR", &dir)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(!big::Database::closed_cleanly(&dir));
    {
        let db = open(&dir);
        let h = db.health().unwrap();
        assert_eq!(h.prior_shutdown, Some(PriorShutdown::ProcessStopped));
        // the counts start again at every open
        assert_eq!(h.operations, [0; sal::SESSION_OPERATION_COUNT]);
        db.close().unwrap();
    }
    {
        let db = open(&dir);
        assert_eq!(
            db.health().unwrap().prior_shutdown,
            Some(PriorShutdown::Clean)
        );
        db.close().unwrap();
    }
}

/// gofractally/psitri#52: the settings and figures a node reads and sets
/// through the database. (What they do to the compactor is tested in
/// `rust/sal/tests/compaction_settings.rs`.)
#[test]
fn compaction_thresholds_set_through_the_database_and_the_figures_beside_them() {
    let scratch = Scratch::new("health-settings");
    let dir = scratch.path().join("db");
    {
        let db = open(&dir);
        let reader = db.health_reader().unwrap();
        // the defaults, and the figures a node reports instead of mirroring constants
        assert_eq!(db.compact_thresholds().unwrap(), (16, 4));
        let h = reader.sample().unwrap();
        assert_eq!(h.segment_bytes, sal::SEGMENT_SIZE);
        assert_eq!(h.compact_unpinned_threshold_bytes, 16 << 20);
        assert_eq!(h.compact_pinned_threshold_bytes, 4 << 20);
        assert!(h.address_space_asked_bytes >= h.store_bytes);
        assert_eq!(h.address_space_granted_bytes, h.address_space_asked_bytes); // nothing refused
        assert_eq!(
            h.address_space_asked_bytes,
            db.usage().unwrap().address_space_bytes
        );
        assert_eq!(
            (h.compactor_bytes_copied, h.syncs, h.sync_padding_bytes),
            (0, 0, 0)
        );
        assert_eq!(h.segments_queued, 0); // this port prepares nothing ahead

        // set from another thread while the compactor runs
        std::thread::scope(|s| {
            s.spawn(|| db.set_compact_thresholds(8, 2).unwrap());
        });
        assert_eq!(db.compact_thresholds().unwrap(), (8, 2));
        let h = reader.sample().unwrap();
        assert_eq!(h.compact_unpinned_threshold_bytes, 8 << 20);
        assert_eq!(h.compact_pinned_threshold_bytes, 2 << 20);
        assert_eq!(
            db.health().unwrap().compact_unpinned_threshold_bytes,
            8 << 20
        );
        assert!(db.set_compact_thresholds(33, 2).is_err());
        assert_eq!(db.compact_thresholds().unwrap(), (8, 2));
        db.set_compact_thresholds(32, 0).unwrap();
        let h = reader.sample().unwrap();
        assert_eq!(h.compact_unpinned_threshold_bytes, sal::SEGMENT_SIZE - 64);
        assert_eq!(h.compact_pinned_threshold_bytes, 0);

        // the wait since sealing (gofractally/psitri#63): 0 unless set, and a
        // setting of this open
        assert_eq!(db.compact_min_sealed_ms().unwrap(), 0);
        assert_eq!(h.compact_min_sealed_ms, 0);
        db.set_compact_min_sealed_ms(30_000).unwrap();
        assert_eq!(db.compact_min_sealed_ms().unwrap(), 30_000);
        assert_eq!(reader.sample().unwrap().compact_min_sealed_ms, 30_000);
        assert_eq!(db.health().unwrap().compact_min_sealed_ms, 30_000);
        db.set_compact_min_sealed_ms(0).unwrap();
        assert_eq!(reader.sample().unwrap().compact_min_sealed_ms, 0);

        // every commit that has something new syncs once
        let ws = db.start_write_session().unwrap();
        for i in 0..5 {
            let mut tx = ws.start_transaction(0).unwrap();
            tx.upsert(&key(i), b"v").unwrap();
            tx.commit().unwrap();
        }
        let h = reader.sample().unwrap();
        assert!(h.syncs >= 5, "{h:?}");
        assert!(h.sync_padding_bytes > 0);
        let page = sal::mapped_memory::segment::os_page_size() as u64;
        assert!(h.sync_padding_bytes <= h.syncs * (page - 64));
        drop(ws);
        db.close().unwrap();
    }
    {
        // a reopen: the thresholds are its configuration's, the totals start again
        let db = open(&dir);
        assert_eq!(db.compact_thresholds().unwrap(), (16, 4));
        let h = db.health().unwrap();
        assert_eq!(
            (h.compactor_bytes_copied, h.syncs, h.sync_padding_bytes),
            (0, 0, 0)
        );
        db.close().unwrap();
    }
}
