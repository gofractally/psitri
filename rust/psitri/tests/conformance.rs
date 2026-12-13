//! The port of `tests/api/conformance.cpp`: what the engine contract means,
//! checked on every engine listed at the bottom (`engine_tests!`).
//!
//! The cases are generic over the traits, as the C++ cases are templates over
//! the engine. Case by case, against the C++ file:
//!
//! | C++ case | here |
//! |---|---|
//! | the `static_assert`s on `psitri::engine` / `range_engine` / `multi_root_transaction` | `the_concepts_hold` (and the constant assertions in `psitri/src/lib.rs`); the negative ones are `compile_fail` doc tests below |
//! | "bytes, transactions, snapshots, bounds, reopen" | `bytes_transactions_snapshots_bounds_reopen`, with the reader on its own thread |
//! | "root exchange and multi-root rollback" | `root_exchange_and_multi_root_rollback` |
//! | "value ranges preserve full reads and snapshots" | `value_ranges_preserve_full_reads_and_snapshots`. Not ported: `pinned_value` and the legacy `get(key, std::string*)` overload, which the Rust interface does not have; "the same address" is checked across two reads instead of inside nested callbacks |
//! | "Big API forwards allocator configuration" | `big_forwards_allocator_configuration` |
//! | "Big API widens value storage and retains key limits" | `big_widens_value_storage_and_retains_key_limits` |
//!
//! The C++ file's negative assertions on its own broken bundles (`mismatched_roles`,
//! `missing_open`, `engine_without_abort`, `config_without_sync`) have no port: a
//! Rust bundle with those faults does not get as far as an `impl KvEngine`. That a
//! type which is no engine is refused is a `compile_fail` doc test on
//! `psitri::Engine` and `psitri::RangeEngine`.
mod common;
use common::*;

use psitri::adb::{MultiRootTransaction, RootHandle};
use psitri::prelude::*;
use psitri::{big, BigEngine, Engine, OpenMode, RangeEngine, SnapshotFor, SyncMode, READ_ALL};
use std::fmt::Debug;

fn the_concepts_hold<E>()
where
    E: TestEngine + RangeEngine,
    E::Transaction: MultiRootTransaction,
{
    fn engine<E: Engine>() {}
    fn range_engine<E: psitri::adb::RangeEngine>() {}
    fn openable<E: psitri::adb::OpenableEngine<OpenMode>>() {}
    fn snapshots<WS: psitri::adb::TreeSnapshots>() {}
    engine::<E>();
    range_engine::<E>();
    openable::<E>();
    snapshots::<E::WriteSession>();
}

fn bytes_transactions_snapshots_bounds_reopen<E>()
where
    E: TestEngine,
    E::Error: Debug,
    psitri::DatabaseFor<E>: Sync,
{
    let temp = Scratch::new(&format!("conformance-{}", E::NAME));
    let path = temp.path().join("db");
    assert!(open::<E>(&path, OpenMode::OpenExisting, SyncMode::Fsync).is_err());
    let binary_key: &[u8] = b"b\0\xff";
    let binary_value: &[u8] = b"\0\x80\xff";
    let keys: Vec<&[u8]> = vec![b"", b"a", binary_key, b"c", b"z"];
    let big_value = vec![b'x'; 65535];
    {
        let db = open::<E>(&path, OpenMode::CreateOnly, SyncMode::Fsync).unwrap();
        assert!(open::<E>(&path, OpenMode::CreateOnly, SyncMode::Fsync).is_err());
        let writer = db.start_write_session().unwrap();
        let empty = writer.get_root(0).unwrap();
        {
            let mut tx = writer.start_transaction(0).unwrap();
            tx.upsert(b"", b"").unwrap();
            tx.upsert(b"a", b"first").unwrap();
            tx.upsert(binary_key, binary_value).unwrap();
            tx.upsert(b"c", b"third").unwrap();
            tx.upsert(b"z", &big_value).unwrap();
            assert_eq!(tx.get(b"z").unwrap().as_deref(), Some(&big_value[..]));
            assert_eq!(tx.get(binary_key).unwrap().as_deref(), Some(binary_value));
            assert_eq!(tx.remove(b"absent").unwrap(), -1);
            let mut calls = 0;
            assert!(tx
                .get_with(b"", |value| {
                    calls += 1;
                    assert!(value.is_empty());
                })
                .unwrap());
            assert_eq!(calls, 1);
            assert!(!tx.get_with(b"absent", |_| calls += 1).unwrap());
            assert_eq!(calls, 1);
            tx.commit().unwrap();
        }
        assert!(!empty.snapshot_cursor().unwrap().seek_begin().unwrap());
        let snapshot = writer.get_root(0).unwrap();
        let copy = snapshot.clone();
        {
            let mut tx = writer.start_transaction(0).unwrap();
            tx.upsert(b"a", b"aborted").unwrap();
            assert_eq!(tx.remove(b"c").unwrap(), 0);
            // implicit rollback
        }
        {
            let mut tx = writer.start_transaction(0).unwrap();
            tx.upsert(b"a", b"also aborted").unwrap();
            tx.abort().unwrap();
        }
        let reader = db.start_read_session().unwrap();
        let mut cur = reader.create_cursor(0).unwrap();
        assert_eq!(cur.get(b"a").unwrap().as_deref(), Some(&b"first"[..]));
        assert_eq!(cur.get(b"c").unwrap().as_deref(), Some(&b"third"[..]));
        let mut seen: Vec<Vec<u8>> = Vec::new();
        let mut more = cur.seek_begin().unwrap();
        while more {
            seen.push(cur.key().to_vec());
            more = cur.next().unwrap();
        }
        assert_eq!(seen, keys);
        assert!(cur.is_end());
        assert!(cur.value().unwrap().is_none());
        let mut calls = 0;
        assert!(!cur.get_value(|_| calls += 1).unwrap());
        assert_eq!(calls, 0);
        seen.clear();
        let mut more = cur.seek_last().unwrap();
        while more {
            seen.push(cur.key().to_vec());
            more = cur.prev().unwrap();
        }
        let reversed: Vec<&[u8]> = keys.iter().rev().copied().collect();
        assert_eq!(seen, reversed);
        assert!(cur.is_rend());
        assert!(cur.value().unwrap().is_none());
        assert!(!cur.get_value(|_| calls += 1).unwrap());
        assert_eq!(calls, 0);
        assert!(cur.lower_bound(b"b").unwrap());
        assert_eq!(cur.key(), binary_key);
        assert!(cur.upper_bound(b"b").unwrap());
        assert_eq!(cur.key(), b"a");
        assert!(cur.upper_bound(binary_key).unwrap());
        assert_eq!(cur.key(), binary_key);
        assert!(cur
            .get_value(|v| {
                calls += 1;
                assert_eq!(v, binary_value);
            })
            .unwrap());
        assert_eq!(calls, 1);
        {
            let mut tx = writer.start_transaction(0).unwrap();
            tx.upsert(b"a", b"second").unwrap();
            tx.commit().unwrap();
        }
        // a cursor, and a snapshot, stay on the state they were made on
        assert_eq!(cur.get(b"a").unwrap().as_deref(), Some(&b"first"[..]));
        assert_eq!(cur.key(), binary_key);
        assert!(cur.next().unwrap());
        assert_eq!(cur.key(), b"c");
        assert_eq!(
            copy.snapshot_cursor()
                .unwrap()
                .get(b"a")
                .unwrap()
                .as_deref(),
            Some(&b"first"[..])
        );
        assert_eq!(
            snapshot
                .snapshot_cursor()
                .unwrap()
                .get(b"a")
                .unwrap()
                .as_deref(),
            Some(&b"first"[..])
        );
        assert_eq!(
            writer
                .get_root(0)
                .unwrap()
                .snapshot_cursor()
                .unwrap()
                .get(b"a")
                .unwrap()
                .as_deref(),
            Some(&b"second"[..])
        );

        // On a reader thread, as in the C++: a new read session and a new
        // cursor see the commit.
        let seen = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let rs = db.start_read_session().unwrap();
                    let mut c = rs.create_cursor(0).unwrap();
                    c.get(b"a").unwrap()
                })
                .join()
                .unwrap()
        });
        assert_eq!(seen.as_deref(), Some(&b"second"[..]));
    }
    {
        let db = open::<E>(&path, OpenMode::OpenExisting, SyncMode::Fsync).unwrap();
        let rs = db.start_read_session().unwrap();
        let mut cur = rs.create_cursor(0).unwrap();
        assert_eq!(cur.get(b"a").unwrap().as_deref(), Some(&b"second"[..]));
        assert_eq!(cur.get(binary_key).unwrap().as_deref(), Some(binary_value));
        assert_eq!(cur.get(b"z").unwrap().as_deref(), Some(&big_value[..]));
    }
    {
        // `read_only` is available in the Large Engine (the Small Engine, not
        // ported, rejects it).
        let db = open::<E>(&path, OpenMode::ReadOnly, SyncMode::Fsync).unwrap();
        let rs = db.start_read_session().unwrap();
        let mut cur = rs.create_cursor(0).unwrap();
        assert_eq!(cur.get(b"a").unwrap().as_deref(), Some(&b"second"[..]));
        let mut seen: Vec<Vec<u8>> = Vec::new();
        let mut more = cur.seek_begin().unwrap();
        while more {
            seen.push(cur.key().to_vec());
            more = cur.next().unwrap();
        }
        assert_eq!(seen, keys);
        assert!(db.start_write_session().is_err());
    }
}

fn root_exchange_and_multi_root_rollback<E>()
where
    E: TestEngine,
    E::Error: Debug,
    E::Transaction: MultiRootTransaction<Tree = SnapshotFor<E>>,
    SnapshotFor<E>: Default,
{
    let temp = Scratch::new(&format!("multiroot-{}", E::NAME));
    let db = open::<E>(temp.path(), OpenMode::CreateOnly, SyncMode::Fsync).unwrap();
    let ws = db.start_write_session().unwrap();
    let key_of = |root: u32| {
        ws.get_root(root)
            .unwrap()
            .snapshot_cursor()
            .unwrap()
            .get(b"key")
            .unwrap()
    };
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"key", b"zero").unwrap();
        tx.open_root(1).unwrap().upsert(b"key", b"one").unwrap();
        tx.commit().unwrap();
    }
    let before = ws.get_root(0).unwrap();
    {
        let mut tx = ws.start_transaction(0).unwrap();
        let displaced = tx.primary().set_root(Default::default()).unwrap();
        tx.open_root(1).unwrap().set_root(displaced).unwrap();
        // the changes are the transaction's own until it commits
        assert_eq!(tx.primary().get(b"key").unwrap(), None);
        assert_eq!(
            tx.open_root(1).unwrap().get(b"key").unwrap().as_deref(),
            Some(&b"zero"[..])
        );
        // Abort both roots on scope exit.
    }
    assert_eq!(key_of(0).as_deref(), Some(&b"zero"[..]));
    assert_eq!(key_of(1).as_deref(), Some(&b"one"[..]));
    {
        let mut tx = ws.start_transaction(0).unwrap();
        let displaced = tx.primary().set_root(Default::default()).unwrap();
        tx.open_root(1).unwrap().set_root(displaced).unwrap();
        tx.commit().unwrap();
    }
    assert!(!ws
        .get_root(0)
        .unwrap()
        .snapshot_cursor()
        .unwrap()
        .seek_begin()
        .unwrap());
    assert_eq!(key_of(1).as_deref(), Some(&b"zero"[..]));
    assert_eq!(
        before
            .snapshot_cursor()
            .unwrap()
            .get(b"key")
            .unwrap()
            .as_deref(),
        Some(&b"zero"[..])
    );
}

const RANGE_CASES: [(u64, u64); 10] = [
    (0, READ_ALL),
    (0, 0),
    (1, 255),
    (127, 2),
    (1024, 4096),
    (65534, 9),
    (65535, 1),
    (65536, 1),
    (READ_ALL, READ_ALL),
    (7, READ_ALL),
];
fn range_of(payload: &[u8], offset: u64, length: u64) -> &[u8] {
    let start = offset.min(payload.len() as u64) as usize;
    let count = length.min((payload.len() - start) as u64) as usize;
    &payload[start..start + count]
}

/// C++ `check_reader`, for a transaction, a root editor, a snapshot.
fn check_reader<R>(reader: &R, payload: &[u8])
where
    R: RangeReader,
    R::Error: Debug,
{
    assert_eq!(
        reader.get_range(b"bytes", 0, READ_ALL).unwrap().as_deref(),
        Some(payload)
    );
    assert_eq!(
        reader.get_range(b"bytes", 7, READ_ALL).unwrap().as_deref(),
        Some(&payload[7..])
    );
    for (offset, length) in RANGE_CASES {
        let expected = range_of(payload, offset, length);
        assert_eq!(
            reader
                .get_range(b"bytes", offset, length)
                .unwrap()
                .as_deref(),
            Some(expected)
        );
        let mut calls = 0;
        assert!(reader
            .get_range_with(
                b"bytes",
                |value| {
                    calls += 1;
                    assert_eq!(value, expected);
                },
                offset,
                length
            )
            .unwrap());
        assert_eq!(calls, 1);
    }
    let mut calls = 0;
    assert_eq!(
        reader.get_range(b"empty", 0, READ_ALL).unwrap().as_deref(),
        Some(&b""[..])
    );
    assert!(reader.get_range(b"missing", 0, 0).unwrap().is_none());
    assert!(!reader
        .get_range_with(b"missing", |_| calls += 1, 0, 0)
        .unwrap());
    assert_eq!(calls, 0);
    assert!(reader
        .get_range_with(
            b"empty",
            |value| {
                calls += 1;
                assert!(value.is_empty());
            },
            READ_ALL,
            0
        )
        .unwrap());
    assert_eq!(calls, 1);
}
/// The same through a cursor's point reads.
fn check_cursor_reader<C>(cursor: &mut C, payload: &[u8])
where
    C: RangeCursor,
    C::Error: Debug,
{
    assert_eq!(cursor.get(b"bytes").unwrap().as_deref(), Some(payload));
    assert_eq!(
        cursor.get_range(b"bytes", 7, READ_ALL).unwrap().as_deref(),
        Some(&payload[7..])
    );
    for (offset, length) in RANGE_CASES {
        let expected = range_of(payload, offset, length);
        assert_eq!(
            cursor
                .get_range(b"bytes", offset, length)
                .unwrap()
                .as_deref(),
            Some(expected)
        );
        let mut calls = 0;
        assert!(cursor
            .get_range_with(
                b"bytes",
                |value| {
                    calls += 1;
                    assert_eq!(value, expected);
                },
                offset,
                length
            )
            .unwrap());
        assert_eq!(calls, 1);
    }
    let mut calls = 0;
    assert_eq!(
        cursor.get_range(b"empty", 0, READ_ALL).unwrap().as_deref(),
        Some(&b""[..])
    );
    assert!(cursor.get_range(b"missing", 0, 0).unwrap().is_none());
    assert!(!cursor
        .get_range_with(b"missing", |_| calls += 1, 0, 0)
        .unwrap());
    assert_eq!(calls, 0);
    assert!(cursor
        .get_range_with(
            b"empty",
            |v| {
                calls += 1;
                assert!(v.is_empty());
            },
            READ_ALL,
            0
        )
        .unwrap());
    assert_eq!(calls, 1);
}

fn value_ranges_preserve_full_reads_and_snapshots<E>()
where
    E: TestEngine + RangeEngine,
    E::Error: Debug,
    SnapshotFor<E>: RangeReader<Error = E::Error>,
{
    let temp = Scratch::new(&format!("ranges-{}", E::NAME));
    let db = open::<E>(temp.path(), OpenMode::CreateOnly, SyncMode::Fsync).unwrap();
    let ws = db.start_write_session().unwrap();
    let payload: Vec<u8> = (0..65535usize).map(|i| (i % 256) as u8).collect();
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"bytes", &payload).unwrap();
        tx.upsert(b"empty", b"").unwrap();
        check_reader(&tx, &payload);
        tx.commit().unwrap();
    }
    let snapshot = ws.get_root(0).unwrap();
    check_reader(&snapshot, &payload);
    let mut cur = snapshot.snapshot_cursor().unwrap();
    check_cursor_reader(&mut cur, &payload);
    assert!(cur.lower_bound(b"bytes").unwrap());
    assert_eq!(cur.value().unwrap().as_deref(), Some(&payload[..]));
    assert_eq!(
        cur.value_range(7, READ_ALL).unwrap().as_deref(),
        Some(&payload[7..])
    );
    for (offset, length) in RANGE_CASES {
        let expected = range_of(&payload, offset, length);
        assert_eq!(
            cur.value_range(offset, length).unwrap().as_deref(),
            Some(expected)
        );
        let mut calls = 0;
        assert!(cur
            .get_value_range(
                |value| {
                    calls += 1;
                    assert_eq!(value, expected);
                },
                offset,
                length
            )
            .unwrap());
        assert_eq!(calls, 1);
    }
    // The same address shows that a range callback borrows without copying
    // the payload. (The C++ compares inside nested callbacks; nothing writes
    // between these two reads, so the addresses can be compared after.)
    let mut whole_at = 0usize;
    assert!(cur
        .get_value(|whole| whole_at = whole.as_ptr() as usize)
        .unwrap());
    let mut part = (0usize, 0usize);
    assert!(cur
        .get_value_range(|p| part = (p.as_ptr() as usize, p.len()), 17, 31)
        .unwrap());
    assert_eq!(part, (whole_at + 17, 31));
    // A callback that fails (C++: throws) leaves the cursor usable.
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = cur.get_value_range(|_| std::panic::resume_unwind(Box::new("callback")), 1, 2);
    }));
    assert!(unwound.is_err());
    assert_eq!(
        cur.value_range(1, 2).unwrap().as_deref(),
        Some(&payload[1..3])
    );
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"bytes", b"new").unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(
        cur.get_range(b"bytes", 0, 3).unwrap().as_deref(),
        Some(&payload[..3])
    );
    let fresh = ws.get_root(0).unwrap();
    assert_eq!(
        fresh.get_range(b"bytes", 0, 3).unwrap().as_deref(),
        Some(&b"new"[..])
    );
    assert!(cur.seek_last().unwrap());
    assert!(!cur.next().unwrap());
    assert!(cur.value_range(0, READ_ALL).unwrap().is_none());
    assert!(!cur
        .get_value_range(|_| panic!("callback at end"), 0, READ_ALL)
        .unwrap());
    assert!(cur.seek_begin().unwrap());
    assert!(!cur.prev().unwrap());
    assert!(cur.value_range(0, READ_ALL).unwrap().is_none());
    assert!(!cur
        .get_value_range(|_| panic!("callback at rend"), 0, READ_ALL)
        .unwrap());
}

macro_rules! engine_tests {
    ($module:ident, $engine:ty) => {
        mod $module {
            use super::*;
            #[test]
            fn the_concepts_hold() {
                super::the_concepts_hold::<$engine>();
            }
            #[test]
            fn bytes_transactions_snapshots_bounds_reopen() {
                super::bytes_transactions_snapshots_bounds_reopen::<$engine>();
            }
            #[test]
            fn root_exchange_and_multi_root_rollback() {
                super::root_exchange_and_multi_root_rollback::<$engine>();
            }
            #[test]
            fn value_ranges_preserve_full_reads_and_snapshots() {
                super::value_ranges_preserve_full_reads_and_snapshots::<$engine>();
            }
        }
    };
}
engine_tests!(big_engine, BigEngine);

// ── the Large Engine's own cases ───────────────────────────────────────────────

#[test]
fn big_ranges_through_a_root_editor() {
    // C++ `check_reader(tx.primary())`
    let temp = Scratch::new("ranges-primary");
    let db = big::Database::open(
        temp.path(),
        OpenMode::CreateOnly,
        &BigEngine::config(SyncMode::None),
    )
    .unwrap();
    let ws = db.start_write_session().unwrap();
    let payload: Vec<u8> = (0..65535usize).map(|i| (i % 256) as u8).collect();
    let mut tx = ws.start_transaction(0).unwrap();
    tx.upsert(b"bytes", &payload).unwrap();
    tx.upsert(b"empty", b"").unwrap();
    check_reader(&tx.primary(), &payload);
    tx.commit().unwrap();
}

#[test]
fn big_read_only_open_says_so() {
    let temp = Scratch::new("read-only");
    let cfg = BigEngine::config(SyncMode::Fsync);
    {
        let db = big::Database::open(temp.path(), OpenMode::CreateOnly, &cfg).unwrap();
        let ws = db.start_write_session().unwrap();
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"a", b"second").unwrap();
        tx.commit().unwrap();
        assert!(!db.read_only());
        drop(ws);
        db.close().unwrap();
    }
    assert!(big::Database::closed_cleanly(temp.path()));
    let db = big::Database::open(temp.path(), OpenMode::ReadOnly, &cfg).unwrap();
    assert!(db.read_only());
    let rs = db.start_read_session().unwrap();
    assert_eq!(
        rs.create_cursor(0).unwrap().get(b"a").unwrap().as_deref(),
        Some(&b"second"[..])
    );
    assert!(rs.get_root(0).unwrap().get(b"a").unwrap().is_some());
}

#[test]
fn big_forwards_allocator_configuration() {
    let temp = Scratch::new("config");
    let mut cfg = BigEngine::config(SyncMode::Fsync);
    cfg.enable_read_cache = 1;
    cfg.read_cache_window_sec = 1234;
    let db = big::Database::open(temp.path(), OpenMode::CreateOnly, &cfg).unwrap();
    let actual = db.runtime_config().unwrap();
    // The allocator may lower this budget to the OS mlock limit.
    assert!(actual.max_pinned_cache_size_mb <= cfg.max_pinned_cache_size_mb);
    assert_eq!(actual.enable_read_cache, cfg.enable_read_cache);
    assert_eq!(actual.read_cache_window_sec, cfg.read_cache_window_sec);
    assert_eq!(actual.sync_mode, cfg.sync_mode);
    assert_eq!(cfg.sync_mode(), SyncMode::Fsync);
}

#[test]
fn big_widens_value_storage_and_retains_key_limits() {
    let temp = Scratch::new("limits");
    let db = big::Database::open(
        temp.path(),
        OpenMode::CreateOnly,
        &BigEngine::config(SyncMode::Fsync),
    )
    .unwrap();
    let ws = db.start_write_session().unwrap();
    let mut tx = ws.start_transaction(0).unwrap();
    tx.upsert(b"key", b"original").unwrap();
    let wide = vec![b'x'; 65536];
    tx.upsert(b"key", &wide).unwrap();
    assert_eq!(tx.get(b"key").unwrap().as_deref(), Some(&wide[..]));
    let over = vec![b'k'; 1025];
    assert!(matches!(
        tx.upsert(&over, b"value"),
        Err(psitri::Error::InvalidArgument(_))
    ));
    // the refusal changed nothing and the transaction goes on
    assert!(!tx.must_abort());
    assert_eq!(tx.remove(&over).unwrap(), -1);
    let limit = vec![b'k'; 1024];
    tx.upsert(&limit, b"limit").unwrap();
    tx.commit().unwrap();
    let cur = ws.get_root(0).unwrap().snapshot_cursor().unwrap();
    assert_eq!(cur.get(&over).unwrap(), None);
    assert_eq!(cur.get(b"key").unwrap().as_deref(), Some(&wide[..]));
    assert_eq!(cur.get(&limit).unwrap().as_deref(), Some(&b"limit"[..]));
    assert_eq!(BigEngine::MAX_VALUE_SIZE, u32::MAX as u64);
}
