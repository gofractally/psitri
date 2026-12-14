//! The sessions' I/O counters through the public interface
//! (gofractally/psitri#63): the bytes of keys and values handed to the
//! caller and given by the caller in writes that were made, and the sessions
//! by what they are for.
mod common;
use common::*;

use psitri::{big, OpenMode, SyncMode};
use std::path::Path;

fn open(dir: &Path) -> big::Database {
    let config = <psitri::BigEngine as TestEngine>::config(SyncMode::None);
    big::Database::open(dir, OpenMode::CreateOrOpen, &config).unwrap()
}
fn key(i: u32) -> Vec<u8> {
    format!("key-{i:08}").into_bytes()
}
fn value(i: u32) -> Vec<u8> {
    format!("value {i}").into_bytes()
}
/// (bytes read by users, bytes written by users) since the store was opened.
fn io(db: &big::Database) -> (u64, u64) {
    let io = db.health().unwrap().io;
    (io.user_read_bytes, io.user_write_bytes)
}

/// What `user_read_bytes` shows of `read` bytes handed over: all of them, or
/// nothing where the count is compiled out (sal's feature `user-read-bytes`,
/// by what the engine itself says of this build).
fn counted(read: u64) -> u64 {
    if big::USER_READ_BYTES_COUNTED {
        read
    } else {
        0
    }
}

#[test]
fn user_bytes_are_the_keys_and_values_handed_over_and_given() {
    let scratch = Scratch::new("io-user-bytes");
    let db = open(&scratch.path().join("db"));
    assert_eq!(io(&db), (0, 0));
    let (mut read, mut written) = (0u64, 0u64);

    let ws = db.start_write_session().unwrap();
    {
        let mut tx = ws.start_transaction(0).unwrap();
        for i in 0..100 {
            tx.upsert(&key(i), &value(i)).unwrap();
            written += (key(i).len() + value(i).len()) as u64;
        }
        assert_eq!(io(&db), (0, written));
        // a removal gives its key, whether or not the key was there
        assert_eq!(tx.remove(&key(3)).unwrap(), 0);
        assert_eq!(tx.remove(b"absent").unwrap(), -1);
        written += 12 + 6;
        // a range removal gives its two bounds
        assert_eq!(tx.remove_range_counted(&key(10), &key(20)).unwrap(), 10);
        written += 24;
        tx.upsert_typed(b"typed", 7, b"token").unwrap();
        written += 10;
        assert_eq!(io(&db), (0, written));

        // a read hands over the value it found; the key was the caller's
        assert_eq!(tx.get(&key(20)).unwrap(), Some(value(20)));
        read += value(20).len() as u64;
        assert_eq!(tx.get(&key(3)).unwrap(), None);
        assert!(tx.get_with(&key(21), |_| {}).unwrap());
        read += value(21).len() as u64;
        // part of a value: the part
        assert!(tx
            .get_range_with(&key(22), |v| assert_eq!(v, b"lue"), 2, 3)
            .unwrap());
        read += 3;
        assert!(matches!(
            tx.get_any(b"typed").unwrap(),
            Some(big::AnyValue::Typed { typenum: 7, .. })
        ));
        read += 5;
        assert_eq!(tx.remove(b"typed").unwrap(), 0);
        written += 5;
        assert_eq!(io(&db), (counted(read), written));
        tx.commit().unwrap();
    }
    assert_eq!(io(&db), (counted(read), written));

    let rs = db.start_read_session().unwrap();
    {
        let mut c = rs.create_cursor(0).unwrap();
        // a point read through a cursor: the value
        assert_eq!(c.get(&key(30)).unwrap(), Some(value(30)));
        read += value(30).len() as u64;
        assert_eq!(c.get(&key(5000)).unwrap(), None);

        // a move that lands on an entry hands over its key, once, however
        // often `key` is called; one that lands on none hands over nothing
        assert!(c.lower_bound(&key(20)).unwrap());
        assert_eq!(c.key(), key(20));
        assert_eq!(c.key(), key(20));
        read += 12;
        assert!(!c.lower_bound(b"zzz").unwrap());
        assert!(c.upper_bound(&key(25)).unwrap());
        read += 12;

        // A scan. Most steps are answered from what the cursor read ahead:
        // what it read ahead is not counted, what is handed over is.
        assert!(c.seek_begin().unwrap());
        read += 12; // key(0)
        let mut seen = 0u32;
        loop {
            seen += 1;
            if seen % 2 == 0 {
                let v = c.value().unwrap().unwrap();
                read += v.len() as u64;
            }
            if !c.next().unwrap() {
                break;
            }
            read += c.key().len() as u64;
        }
        // 100 keys less the one removed and the ten of the range
        assert_eq!(seen, 89);
        assert!(c.seek_last().unwrap());
        read += c.key().len() as u64;
        assert!(c.prev().unwrap());
        read += c.key().len() as u64;
        // (the size of a value is not the value)
        assert!(c.value_size().unwrap().is_some());
    }
    // the cursor is gone: what it still owed its session is counted
    assert_eq!(io(&db), (counted(read), written));

    // a tree read directly
    let tree = rs.get_root(0).unwrap();
    assert!(tree.get_with(&key(40), |_| {}).unwrap());
    read += value(40).len() as u64;
    assert_eq!(io(&db), (counted(read), written));

    drop((tree, rs, ws));
    db.close().unwrap();
}

/// A cursor that still owes its session counts when it is dropped settles
/// them inside the session and leaves the session as it found it: holding no
/// read lock. (A session that kept one while it sits idle would keep every
/// segment the compactor empties from being used again.)
#[test]
fn a_cursor_that_settles_at_its_drop_leaves_no_read_lock() {
    let scratch = Scratch::new("io-settle-lock");
    let db = open(&scratch.path().join("db"));
    let ws = db.start_write_session().unwrap();
    {
        let mut tx = ws.start_transaction(0).unwrap();
        for i in 0..200 {
            tx.upsert(&key(i), &value(i)).unwrap();
        }
        tx.commit().unwrap();
    }
    let rs = db.start_read_session().unwrap();
    let mut read = 0u64;
    {
        let mut c = rs.create_cursor(0).unwrap();
        assert!(c.seek_begin().unwrap());
        loop {
            read += c.key().len() as u64;
            read += c.value().unwrap().unwrap().len() as u64;
            if !c.next().unwrap() {
                break;
            }
        }
        // (the last steps and values came from what the cursor had read
        // ahead: it owes them, and settles at its drop)
    }
    assert_eq!(io(&db).0, counted(read));
    // The writer's segment is closed and compacted: an emptied segment goes
    // to the recycle queue, behind whatever position a session holds locked.
    drop(ws);
    let stats = db.compact_now(0).unwrap();
    assert!(stats.segments > 0, "{stats:?}");
    let h = db.health().unwrap();
    assert_eq!(
        h.oldest_reader_lag, 0,
        "a session holds a read lock: {} segments wait",
        h.recycled_queue_depth
    );
    drop(rs);
    db.close().unwrap();
}

#[test]
fn a_write_is_counted_when_it_was_made() {
    let scratch = Scratch::new("io-user-writes");
    let db = open(&scratch.path().join("db"));
    let ws = db.start_write_session().unwrap();
    // a write that is refused gave nothing
    {
        let mut tx = ws.start_transaction(0).unwrap();
        assert!(tx.upsert(&[b'k'; 2000], b"value").is_err());
        assert_eq!(io(&db), (0, 0));
        let _ = tx.abort();
    }
    assert_eq!(io(&db), (0, 0));
    // The key a subtree is opened under is written when the subtree is
    // written back into its parent: at the commit, deepest first.
    let mut written = 0u64;
    {
        let mut tx = ws.start_transaction(0).unwrap();
        let mut service = tx.create_subtree(b"service").unwrap();
        service.upsert(b"a", b"1").unwrap();
        written += 2;
        service
            .create_subtree(b"table")
            .unwrap()
            .upsert(b"row", b"r")
            .unwrap();
        written += 4;
        assert_eq!(io(&db), (0, written));
        tx.commit().unwrap();
        written += (b"table".len() + b"service".len()) as u64;
    }
    assert_eq!(io(&db), (0, written));
    // and a subtree that is given up wrote no key
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.create_subtree(b"other")
            .unwrap()
            .upsert(b"b", b"2")
            .unwrap();
        written += 2;
        tx.abort().unwrap();
    }
    assert_eq!(io(&db), (0, written));
    // What the store's sessions allocated for all of it (objects, sync
    // headers): the other side of the write amplification.
    let io = db.health().unwrap().io;
    assert!(io.allocated_bytes > 0);
    assert!(io.background_allocated_bytes <= io.allocated_bytes);
    drop(ws);
    db.close().unwrap();
}

#[test]
fn read_and_write_sessions_are_counted_as_what_the_user_started() {
    let scratch = Scratch::new("io-user-kinds");
    let db = open(&scratch.path().join("db"));
    let kinds = || {
        // A sample's figures are loaded one after another: while the store's
        // own threads start their sessions, the kinds need not add up to the
        // numbers in use. Once the store is quiet they do.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let h = db.health().unwrap();
            let by_kind = (h.read_sessions, h.write_sessions, h.background_sessions);
            if by_kind.0 + by_kind.1 + by_kind.2 == h.sessions {
                return (h.read_sessions, h.write_sessions);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{by_kind:?} never add up to {} sessions",
                h.sessions
            );
            std::thread::yield_now();
        }
    };
    // (the database's own session and its threads' are background sessions)
    assert_eq!(kinds(), (0, 0));
    assert!(db.health().unwrap().background_sessions >= 1);
    let ws = db.start_write_session().unwrap();
    assert_eq!(kinds(), (0, 1));
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"k", b"v").unwrap();
        tx.commit().unwrap();
    }
    // a read session becomes one of the store's at its first read
    let rs = db.start_read_session().unwrap();
    let rs2 = db.start_read_session().unwrap();
    assert_eq!(kinds(), (0, 1));
    assert!(rs.get_root(0).unwrap().get_with(b"k", |_| {}).unwrap());
    assert_eq!(kinds(), (1, 1));
    assert!(rs2.get_root(0).unwrap().get_with(b"k", |_| {}).unwrap());
    assert_eq!(kinds(), (2, 1));
    drop((rs, rs2, ws));
    db.close().unwrap();
}
