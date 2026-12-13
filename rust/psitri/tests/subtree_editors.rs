//! `Transaction::open_subtree` / `create_subtree` (C++ `tree_handle`): trees
//! stored under keys of a root, edited in place inside the root's
//! transaction, written back when it commits, and covered by
//! `sub_transaction` frames.
//!
//! The shape this is for: a chain-state root whose databases are trees
//! under a few keys; a block is one transaction on the root; while a block
//! is produced, each of its transactions is a frame that is kept or given
//! up with everything it wrote in any database.
mod common;
use common::*;

use psitri::{big, BigEngine, OpenMode, SyncMode};
use std::collections::BTreeMap;

type Table = BTreeMap<Vec<u8>, Vec<u8>>;
/// Database name -> its rows.
type Model = BTreeMap<&'static [u8], Table>;
const DATABASES: [&[u8]; 3] = [b"native", b"service", b"write-only"];

fn config() -> big::Config {
    <BigEngine as TestEngine>::config(SyncMode::None)
}
fn open(temp: &Scratch, mode: OpenMode) -> big::Database {
    big::Database::open(temp.path(), mode, &config()).unwrap()
}
fn rows(mut c: big::Cursor) -> Table {
    let mut out = Table::new();
    let mut more = c.seek_begin().unwrap();
    while more {
        out.insert(c.key().to_vec(), c.value().unwrap().expect("a value"));
        more = c.next().unwrap();
    }
    out
}
/// The committed root: every database's rows.
fn committed(db: &big::Database) -> Model {
    let rs = db.start_read_session().unwrap();
    let mut out = Model::new();
    for name in DATABASES {
        let mut c = rs.create_cursor(0).unwrap();
        if c.lower_bound(name).unwrap() && c.key() == name {
            let sub = c.subtree_cursor().unwrap().expect("a database is a tree");
            out.insert(name, rows(sub));
        }
    }
    out
}
/// The transaction's view: every database through its editor.
fn working(tx: &mut big::Transaction) -> Model {
    let mut out = Model::new();
    for name in DATABASES {
        let editor = tx.open_subtree(name).unwrap();
        out.insert(name, rows(editor.snapshot_cursor().unwrap()));
    }
    out
}
fn key(i: u64) -> Vec<u8> {
    format!("row-{i:04}").into_bytes()
}
fn write_some(tx: &mut big::Transaction, model: &mut Model, rng: &mut Rng) {
    for _ in 0..1 + rng.below(30) {
        let name = DATABASES[rng.below(3) as usize];
        let k = key(rng.below(200));
        let mut editor = tx.open_subtree(name).unwrap();
        let table = model.entry(name).or_default();
        if rng.below(4) == 0 {
            let was = table.remove(&k).is_some();
            assert_eq!(editor.remove(&k).unwrap(), if was { 0 } else { -1 });
        } else {
            let len = if rng.below(10) == 0 {
                2500
            } else {
                1 + rng.below(30)
            };
            let salt = rng.next();
            let v: Vec<u8> = (0..len).map(|i| (i ^ salt) as u8).collect();
            editor.upsert(&k, &v).unwrap();
            assert_eq!(editor.get(&k).unwrap().as_deref(), Some(v.as_slice()));
            table.insert(k, v);
        }
    }
}
fn empty_model() -> Model {
    DATABASES.iter().map(|name| (*name, Table::new())).collect()
}

#[test]
fn blocks_produced_with_a_frame_for_each_transaction() {
    for seed in [11u64, 12, 13, 14, 15, 16] {
        let temp = Scratch::new(&format!("subtree-blocks-{seed}"));
        let mut rng = Rng::new(seed);
        let mut model = empty_model();
        {
            let db = open(&temp, OpenMode::CreateOnly);
            let ws = db.start_write_session().unwrap();
            for block in 0..4 {
                let at_start = model.clone();
                let mut tx = ws.start_transaction(0).unwrap();
                tx.upsert(b"head", &[block as u8]).unwrap(); // a plain row beside the trees
                for _ in 0..10 {
                    let before = model.clone();
                    let mut frame = tx.sub_transaction().unwrap();
                    write_some(&mut frame, &mut model, &mut rng);
                    // a frame inside it, half of the time given up
                    {
                        let inner_before = model.clone();
                        let mut inner = frame.sub_transaction().unwrap();
                        write_some(&mut inner, &mut model, &mut rng);
                        if rng.below(2) == 0 {
                            inner.abort().unwrap();
                            model = inner_before;
                        } else {
                            inner.commit().unwrap();
                        }
                    }
                    assert_eq!(working(&mut frame), model, "seed {seed}: inside the frame");
                    if rng.below(3) == 0 {
                        frame.abort().unwrap();
                        model = before;
                    } else {
                        frame.commit().unwrap();
                    }
                    assert_eq!(working(&mut tx), model, "seed {seed}: after the frame");
                }
                if block == 2 {
                    drop(tx); // the block is given up whole
                    model = at_start;
                } else {
                    tx.commit().unwrap();
                }
                let mut seen = committed(&db);
                for name in DATABASES {
                    seen.entry(name).or_default(); // (no block committed yet: no tree)
                }
                assert_eq!(seen, model, "seed {seed}, block {block}");
            }
            drop(ws);
            db.close().unwrap();
        }
        let db = open(&temp, OpenMode::OpenExisting);
        assert_eq!(
            committed(&db),
            model,
            "seed {seed}: after a close and an open"
        );
    }
}

#[test]
fn a_subtree_is_edited_in_place_and_written_back_at_commit() {
    let temp = Scratch::new("subtree-basic");
    let db = open(&temp, OpenMode::CreateOnly);
    let ws = db.start_write_session().unwrap();
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.create_subtree(b"service")
            .unwrap()
            .upsert(b"a", b"1")
            .unwrap();
        // asked for again by its key: the same editor, with what was written
        assert_eq!(
            tx.open_subtree(b"service")
                .unwrap()
                .get(b"a")
                .unwrap()
                .as_deref(),
            Some(b"1".as_slice())
        );
        assert_eq!(
            tx.create_subtree(b"service")
                .unwrap()
                .get(b"a")
                .unwrap()
                .as_deref(),
            Some(b"1".as_slice())
        );
        // the transaction's own read does not see the record until commit
        assert!(tx.get_any(b"service").unwrap().is_none());
        // two levels down
        let mut service = tx.open_subtree(b"service").unwrap();
        let mut table = service.create_subtree(b"table").unwrap();
        table.upsert(b"row", b"r").unwrap();
        table
            .create_subtree(b"index")
            .unwrap()
            .upsert(b"i", b"x")
            .unwrap();
        tx.commit().unwrap();
    }
    // committed: three trees, one inside the other
    let rs = db.start_read_session().unwrap();
    let service = {
        let mut c = rs.create_cursor(0).unwrap();
        assert!(c.lower_bound(b"service").unwrap());
        c.subtree_cursor().unwrap().unwrap()
    };
    assert_eq!(service.get(b"a").unwrap().as_deref(), Some(b"1".as_slice()));
    let table = {
        let mut c = service.clone();
        assert!(c.lower_bound(b"table").unwrap());
        c.subtree_cursor().unwrap().unwrap()
    };
    assert_eq!(table.get(b"row").unwrap().as_deref(), Some(b"r".as_slice()));
    let index = {
        let mut c = table.clone();
        assert!(c.lower_bound(b"index").unwrap());
        c.subtree_cursor().unwrap().unwrap()
    };
    assert_eq!(index.get(b"i").unwrap().as_deref(), Some(b"x".as_slice()));
    // a second transaction edits the innermost in place; a reader that held
    // the first commit goes on reading it
    {
        let mut tx = ws.start_transaction(0).unwrap();
        let mut service = tx.open_subtree(b"service").unwrap();
        let mut table = service.open_subtree(b"table").unwrap();
        let mut index = table.open_subtree(b"index").unwrap();
        assert_eq!(index.get(b"i").unwrap().as_deref(), Some(b"x".as_slice()));
        index.upsert(b"i", b"y").unwrap();
        index.upsert(b"j", b"z").unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(
        index.get(b"i").unwrap().as_deref(),
        Some(b"x".as_slice()),
        "the old snapshot"
    );
    let rs = db.start_read_session().unwrap();
    let mut c = rs.create_cursor(0).unwrap();
    assert!(c.lower_bound(b"service").unwrap());
    let mut c = c.subtree_cursor().unwrap().unwrap();
    assert!(c.lower_bound(b"table").unwrap());
    let mut c = c.subtree_cursor().unwrap().unwrap();
    assert_eq!(
        c.get(b"row").unwrap().as_deref(),
        Some(b"r".as_slice()),
        "its sibling row is as it was"
    );
    assert!(c.lower_bound(b"index").unwrap());
    let c = c.subtree_cursor().unwrap().unwrap();
    assert_eq!(c.get(b"i").unwrap().as_deref(), Some(b"y".as_slice()));
    assert_eq!(c.get(b"j").unwrap().as_deref(), Some(b"z".as_slice()));
}

#[test]
fn an_aborted_transaction_leaves_its_subtrees_as_they_were() {
    let temp = Scratch::new("subtree-abort");
    let db = open(&temp, OpenMode::CreateOnly);
    let ws = db.start_write_session().unwrap();
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.create_subtree(b"service")
            .unwrap()
            .upsert(b"a", b"1")
            .unwrap();
        tx.commit().unwrap();
    }
    let before = committed(&db);
    {
        let mut tx = ws.start_transaction(0).unwrap();
        let mut service = tx.open_subtree(b"service").unwrap();
        service.upsert(b"a", b"changed").unwrap();
        service
            .create_subtree(b"deeper")
            .unwrap()
            .upsert(b"x", b"y")
            .unwrap();
        tx.create_subtree(b"native")
            .unwrap()
            .upsert(b"n", b"1")
            .unwrap();
        tx.abort().unwrap();
    }
    assert_eq!(committed(&db), before);
    {
        // dropped, with a frame open too
        let mut tx = ws.start_transaction(0).unwrap();
        let mut frame = tx.sub_transaction().unwrap();
        frame
            .open_subtree(b"service")
            .unwrap()
            .upsert(b"a", b"again")
            .unwrap();
    }
    assert_eq!(committed(&db), before);
    // the root is free: the next transaction starts and commits
    let mut tx = ws.start_transaction(0).unwrap();
    tx.open_subtree(b"service")
        .unwrap()
        .upsert(b"b", b"2")
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(committed(&db)[b"service".as_slice()].len(), 2);
}

#[test]
fn a_key_that_holds_no_tree_opens_as_an_empty_one() {
    let temp = Scratch::new("subtree-absent");
    let db = open(&temp, OpenMode::CreateOnly);
    let ws = db.start_write_session().unwrap();
    let mut tx = ws.start_transaction(0).unwrap();
    tx.upsert(b"service", b"a plain value").unwrap();
    // absent, and a value: both open empty
    assert!(tx
        .open_subtree(b"native")
        .unwrap()
        .snapshot_cursor()
        .unwrap()
        .seek_begin()
        .map(|m| !m)
        .unwrap());
    let mut service = tx.open_subtree(b"service").unwrap();
    assert!(service.get(b"x").unwrap().is_none());
    service.upsert(b"x", b"1").unwrap();
    tx.commit().unwrap();
    // at commit the trees replaced what the keys held (the untouched one is
    // an empty tree)
    let seen = committed(&db);
    assert_eq!(
        seen[b"service".as_slice()],
        Table::from([(b"x".to_vec(), b"1".to_vec())])
    );
    assert_eq!(seen[b"native".as_slice()], Table::new());
}

#[test]
fn a_frame_restores_open_subtrees_by_key_even_after_the_root_was_replaced() {
    let temp = Scratch::new("subtree-set-root");
    let db = open(&temp, OpenMode::CreateOnly);
    let ws = db.start_write_session().unwrap();
    let mut tx = ws.start_transaction(0).unwrap();
    tx.create_subtree(b"service")
        .unwrap()
        .upsert(b"a", b"1")
        .unwrap();
    {
        let mut frame = tx.sub_transaction().unwrap();
        frame
            .open_subtree(b"service")
            .unwrap()
            .upsert(b"a", b"in the frame")
            .unwrap();
        frame
            .create_subtree(b"opened-in-the-frame")
            .unwrap()
            .upsert(b"x", b"y")
            .unwrap();
        // the whole working tree replaced: every open subtree is closed
        let displaced = frame
            .primary()
            .set_root(ws.create_temporary_tree().unwrap())
            .unwrap();
        drop(displaced);
        assert!(
            frame
                .open_subtree(b"service")
                .unwrap()
                .get(b"a")
                .unwrap()
                .is_none(),
            "a new, empty editor"
        );
        frame.abort().unwrap();
    }
    // as at the savepoint: `service` open with what it held then, the other gone
    assert_eq!(
        tx.open_subtree(b"service")
            .unwrap()
            .get(b"a")
            .unwrap()
            .as_deref(),
        Some(b"1".as_slice())
    );
    tx.commit().unwrap();
    let seen = committed(&db);
    assert_eq!(
        seen[b"service".as_slice()],
        Table::from([(b"a".to_vec(), b"1".to_vec())])
    );
    let rs = db.start_read_session().unwrap();
    let c = rs.create_cursor(0).unwrap();
    assert!(c.get(b"opened-in-the-frame").unwrap().is_none());
    assert!(!{
        let mut c = c.clone();
        c.lower_bound(b"opened-in-the-frame").unwrap() && c.key() == b"opened-in-the-frame"
    });
}

#[test]
fn the_tree_a_commit_hands_back_holds_the_subtrees_written_back() {
    let temp = Scratch::new("subtree-commit-tree");
    let db = open(&temp, OpenMode::CreateOnly);
    let ws = db.start_write_session().unwrap();
    let mut tx = ws.start_transaction(0).unwrap();
    tx.create_subtree(b"service")
        .unwrap()
        .upsert(b"a", b"1")
        .unwrap();
    let published = tx.commit_tree().unwrap();
    let mut c = published.snapshot_cursor().unwrap();
    assert!(c.lower_bound(b"service").unwrap());
    let sub = c
        .subtree_cursor()
        .unwrap()
        .expect("written back before the tree was taken");
    assert_eq!(sub.get(b"a").unwrap().as_deref(), Some(b"1".as_slice()));
}
