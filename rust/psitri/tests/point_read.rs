//! `get_point`: the point read with three outcomes (gofractally/psibase#2402).
//! What `get_with` does, and a key that holds a nested tree is reported as
//! such instead of as not found; no cursor is positioned, and it is counted
//! as `get_with` is. The cases are those of the C++
//! (`libraries/sal_art_ref/test/point_read_tests.cpp`).
mod common;
use common::*;

use psitri::adb::PointReader;
use psitri::big::PointRead;
use psitri::{big, OpenMode, SyncMode};
use sal::SessionOperation as Op;
use std::path::Path;

type Ops = [u64; sal::SESSION_OPERATION_COUNT];

fn open(dir: &Path) -> big::Database {
    let config = <psitri::BigEngine as TestEngine>::config(SyncMode::None);
    big::Database::open(dir, OpenMode::CreateOrOpen, &config).unwrap()
}
fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i % 23 + i / 4096 % 7) as u8))
        .collect()
}
const SMALL: &[u8] = b"a small value";
/// Out of line, in one allocation.
fn external() -> Vec<u8> {
    pattern(4_000, b'a')
}
/// Out of line, in several allocations.
fn chunked() -> Vec<u8> {
    pattern(80 << 20, b'A')
}
/// A key stored out of line.
fn long_key() -> Vec<u8> {
    let mut k = b"long/".to_vec();
    k.extend(std::iter::repeat_n(b'k', 700));
    k
}
fn long_sub() -> Vec<u8> {
    [&long_key()[..], b"/sub"].concat()
}

/// The outcome and what the callback was given, read both ways: through the
/// callback and into a buffer that is the caller's.
#[derive(PartialEq, Debug)]
enum Read {
    Missing,
    Found(Vec<u8>),
    Subtree,
}
fn found(v: &[u8]) -> Read {
    Read::Found(v.to_vec())
}
fn point<R: PointReader<Error: std::fmt::Debug>>(r: &R, key: &[u8]) -> Read {
    let mut given = None;
    let mut calls = 0;
    let result = r
        .get_point_with(key, |v| {
            given = Some(v.to_vec());
            calls += 1;
        })
        .unwrap();
    // the buffer form: the same answer; filled when found, untouched when not
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(b"what was there");
    let before = (out.as_ptr(), out.capacity());
    assert_eq!(r.get_point_into(key, &mut out).unwrap(), result);
    match result {
        PointRead::Found => {
            assert_eq!(calls, 1);
            let value = given.unwrap();
            assert_eq!(out, value);
            if value.len() <= 64 {
                assert_eq!((out.as_ptr(), out.capacity()), before, "no allocation");
            }
            Read::Found(value)
        }
        PointRead::NotFound | PointRead::Subtree => {
            assert_eq!(calls, 0, "the callback is for bytes only");
            assert_eq!(out, b"what was there");
            if result == PointRead::Subtree {
                Read::Subtree
            } else {
                Read::Missing
            }
        }
    }
}

fn build_subtree(ws: &big::WriteSession) -> big::Tree {
    let mut edit = ws
        .start_write_transaction(ws.create_temporary_tree().unwrap())
        .unwrap();
    edit.upsert(b"inner", b"inner value").unwrap();
    edit.upsert(b"inner/sub-empty", b"").unwrap();
    edit.get_tree().unwrap()
}
fn build(ws: &big::WriteSession) {
    let mut tx = ws.start_transaction(0).unwrap();
    for i in 0..2_000 {
        // enough keys for more than one page
        tx.upsert(
            format!("filler/{i}").as_bytes(),
            format!("filler value {i}").as_bytes(),
        )
        .unwrap();
    }
    tx.upsert(b"small", SMALL).unwrap();
    tx.upsert(b"external", &external()).unwrap();
    tx.upsert(b"chunked", &chunked()).unwrap();
    tx.upsert(b"empty", b"").unwrap();
    tx.upsert(&long_key(), b"under a long key").unwrap();
    tx.upsert_subtree(b"sub", &build_subtree(ws)).unwrap();
    tx.upsert_subtree(&long_sub(), &build_subtree(ws)).unwrap();
    tx.commit().unwrap();
}

/// The same checks through any reader of the tree `build` makes.
fn check_committed<R: PointReader<Error: std::fmt::Debug>>(r: &R) {
    assert_eq!(point(r, b"small"), found(SMALL));
    assert_eq!(point(r, b"external"), found(&external()));
    assert!(point(r, b"chunked") == found(&chunked()));
    assert_eq!(point(r, b"empty"), found(b""));
    assert_eq!(point(r, &long_key()), found(b"under a long key"));
    assert_eq!(point(r, b"absent"), Read::Missing);
    assert_eq!(point(r, b""), Read::Missing);
    assert_eq!(point(r, b"sma"), Read::Missing); // a prefix of an existing key
    assert_eq!(point(r, b"small/more"), Read::Missing); // extends an existing key
    assert_eq!(point(r, b"sub"), Read::Subtree);
    assert_eq!(point(r, b"subtree"), Read::Missing); // extends the subtree's key
    assert_eq!(point(r, b"su"), Read::Missing); // a prefix of the subtree's key
    assert_eq!(point(r, &long_sub()), Read::Subtree); // a subtree under an out-of-line key
}

#[test]
fn bytes_not_found_and_subtree_through_every_read_handle() {
    let scratch = Scratch::new("point-handles");
    let db = open(&scratch.path().join("db"));
    let ws = db.start_write_session().unwrap();
    build(&ws);
    let rs = db.start_read_session().unwrap();

    // a read session's cursor, which keeps its position
    let mut c = rs.create_cursor(0).unwrap();
    check_committed(&c);
    assert!(c.lower_bound(b"filler/5").unwrap());
    let at = c.key().to_vec();
    assert_eq!(point(&c, b"small"), found(SMALL));
    assert_eq!(point(&c, b"sub"), Read::Subtree);
    assert_eq!(point(&c, b"absent"), Read::Missing);
    assert_eq!(c.key(), at);
    assert!(c.next().unwrap());
    assert!(c.key() > &at[..]);

    // a borrowed cursor on a shared tree
    let shared = ws.get_root(0).unwrap().share();
    check_committed(&rs.borrow_cursor(&shared).unwrap());

    // a tree, and the nested tree itself
    let tree = ws.get_root(0).unwrap();
    check_committed(&tree);
    let sub = tree.get_subtree(b"sub").unwrap().unwrap();
    assert_eq!(point(&sub, b"inner"), found(b"inner value"));
    assert_eq!(point(&sub, b"inner/sub-empty"), found(b""));
    assert_eq!(point(&sub, b"inner/"), Read::Missing);
    assert_eq!(point(&sub, b"small"), Read::Missing);
    // the empty tree
    assert_eq!(
        point(&ws.create_temporary_tree().unwrap(), b"small"),
        Read::Missing
    );

    // a transaction with nothing written yet, and its editor
    let mut tx = ws.start_transaction(0).unwrap();
    check_committed(&tx);
    check_committed(&tx.primary());
    tx.abort().unwrap();

    // every existing read answers as it did: a subtree is not found
    assert!(!tree.get_with(b"sub", |_| {}).unwrap());
    assert_eq!(tree.get(b"sub").unwrap(), None);
    assert!(tree.get_with(b"small", |_| {}).unwrap());
}

#[test]
fn a_transaction_reads_its_uncommitted_changes() {
    let scratch = Scratch::new("point-uncommitted");
    let db = open(&scratch.path().join("db"));
    let ws = db.start_write_session().unwrap();
    build(&ws);
    let rs = db.start_read_session().unwrap();

    fn check<R: PointReader<Error: std::fmt::Debug>>(r: &R) {
        assert_eq!(point(r, b"new"), found(b"inserted"));
        assert_eq!(point(r, b"new-external"), found(&external()));
        assert_eq!(point(r, b"small"), found(b"overwritten"));
        assert_eq!(point(r, b"external"), found(b"now small"));
        assert!(point(r, b"empty") == found(&chunked()));
        assert_eq!(point(r, b"chunked"), Read::Missing);
        assert_eq!(point(r, b"sub"), Read::Missing);
        assert_eq!(point(r, b"new-sub"), Read::Subtree);
        assert_eq!(point(r, b"new-su"), Read::Missing);
        assert_eq!(point(r, b"new-sub/"), Read::Missing);
        assert_eq!(point(r, b"filler/7"), Read::Subtree);
        assert_eq!(point(r, b"filler/70"), found(b"filler value 70"));
        assert_eq!(point(r, &long_sub()), found(b"bytes over a subtree"));
        assert_eq!(point(r, &long_key()), found(b"under a long key"));
    }
    // insert, overwrite, remove, subtree insert: the same through a
    // transaction and through the editor of a tree in no root
    macro_rules! uncommitted {
        ($tx:expr) => {{
            $tx.upsert(b"new", b"inserted").unwrap();
            $tx.upsert(b"new-external", &external()).unwrap();
            $tx.upsert(b"small", b"overwritten").unwrap();
            $tx.upsert(b"external", b"now small").unwrap();
            $tx.upsert(b"empty", &chunked()).unwrap();
            assert_eq!($tx.remove(b"chunked").unwrap(), 0);
            assert_eq!($tx.remove(b"sub").unwrap(), 0);
            $tx.upsert_subtree(b"new-sub", &build_subtree(&ws)).unwrap();
            $tx.upsert_subtree(b"filler/7", &build_subtree(&ws))
                .unwrap(); // a subtree over bytes
            $tx.upsert(&long_sub(), b"bytes over a subtree").unwrap();
        }};
    }

    // aborted: nothing of it is left
    {
        let mut tx = ws.start_transaction(0).unwrap();
        uncommitted!(tx);
        check(&tx);
        tx.abort().unwrap();
        check_committed(&ws.start_transaction(0).unwrap());
    }
    // a tree in no root
    {
        let mut wt = ws.start_write_transaction(ws.get_root(0).unwrap()).unwrap();
        check_committed(&wt);
        uncommitted!(wt);
        check(&wt);
        check(&wt.get_tree().unwrap());
        check_committed(&ws.get_root(0).unwrap()); // the root was not touched
    }
    // a transaction
    let mut tx = ws.start_transaction(0).unwrap();
    uncommitted!(tx);
    check(&tx);
    check(&tx.primary());
    check_committed(&rs.create_cursor(0).unwrap()); // nobody else sees them
    tx.commit().unwrap();
    check(&rs.create_cursor(0).unwrap()); // committed: a new snapshot has them
    check(&ws.get_root(0).unwrap());
}

#[test]
fn counted_as_the_callback_get_and_as_no_cursor_operation() {
    let scratch = Scratch::new("point-counts");
    let db = open(&scratch.path().join("db"));
    let ws = db.start_write_session().unwrap();
    build(&ws);
    let before: Ops = db.health().unwrap().operations;
    let mut expect = before;
    let same = |what: &str, expect: &Ops| {
        let now = db.health().unwrap().operations;
        for (i, name) in sal::SESSION_OPERATION_NAMES.iter().enumerate() {
            assert_eq!(now[i], expect[i], "{what}: {name}");
        }
    };
    // found, not found, subtree, and the buffer form: one count each
    fn four<R: PointReader<Error: std::fmt::Debug>>(r: &R) {
        assert_eq!(
            r.get_point_with(b"small", |_| {}).unwrap(),
            PointRead::Found
        );
        assert_eq!(
            r.get_point_with(b"absent", |_| {}).unwrap(),
            PointRead::NotFound
        );
        assert_eq!(
            r.get_point_with(b"sub", |_| {}).unwrap(),
            PointRead::Subtree
        );
        assert_eq!(
            r.get_point_into(b"small", &mut Vec::new()).unwrap(),
            PointRead::Found
        );
    }

    let rs = db.start_read_session().unwrap();
    {
        let c = rs.create_cursor(0).unwrap();
        four(&c);
        expect[Op::CursorGet as usize] += 4;
        same("a cursor", &expect);
        // the callback get, for comparison: the same kind
        assert!(c.get_with(b"small", |_| {}).unwrap());
        assert!(!c.get_with(b"sub", |_| {}).unwrap());
        expect[Op::CursorGet as usize] += 2;
        same("a cursor's get_with", &expect);
    }
    {
        let shared = ws.get_root(0).unwrap().share();
        four(&rs.borrow_cursor(&shared).unwrap());
        expect[Op::CursorGet as usize] += 4;
    }
    four(&ws.get_root(0).unwrap());
    expect[Op::CursorGet as usize] += 4;
    same("a borrowed cursor and a tree", &expect);
    {
        let mut tx = ws.start_transaction(0).unwrap();
        four(&tx);
        four(&tx.primary());
        expect[Op::TxnGet as usize] += 8;
        assert!(tx.get_with(b"small", |_| {}).unwrap());
        expect[Op::TxnGet as usize] += 1;
        tx.abort().unwrap();
    }
    {
        let wt = ws.start_write_transaction(ws.get_root(0).unwrap()).unwrap();
        four(&wt);
        expect[Op::TxnGet as usize] += 4;
    }
    same("the transactions", &expect);
    // and nothing else moved: no find, no lower bound, no seek, no value read
    let now = db.health().unwrap().operations;
    for op in [
        Op::CursorFind,
        Op::CursorLowerBound,
        Op::CursorUpperBound,
        Op::CursorSeek,
        Op::CursorNext,
        Op::CursorPrev,
        Op::CursorValue,
        Op::CursorValueSize,
    ] {
        assert_eq!(now[op as usize], before[op as usize], "{op:?}");
    }
}
