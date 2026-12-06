//! `Transaction::sub_transaction` (the engine's own savepoints) and
//! `Transaction::commit_synced` (the sync of one commit given by the caller).
//!
//! The shape these are for: one transaction for a block, a frame for each of
//! the block's transactions (kept or given up on its own), frames inside
//! frames, and one commit at the end, which is the only thing a reader ever
//! sees.
mod common;
use common::*;

use psitri::{big, BigEngine, OpenMode, SyncMode};
use std::collections::BTreeMap;

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

fn config(sync: SyncMode) -> big::Config {
    <BigEngine as TestEngine>::config(sync)
}
fn open(temp: &Scratch, mode: OpenMode, sync: SyncMode) -> big::Database {
    big::Database::open(temp.path(), mode, &config(sync)).unwrap()
}
fn key(i: u64) -> Vec<u8> {
    format!("key-{i:05}").into_bytes()
}
fn value(rng: &mut Rng) -> Vec<u8> {
    // some in the page, some outside it
    let len = if rng.below(8) == 0 { 3000 } else { 1 + rng.below(40) };
    let salt = rng.next();
    (0..len).map(|i| (i.wrapping_mul(31) ^ salt) as u8).collect()
}
fn contents(tx: &big::Transaction) -> Model {
    let mut out = Model::new();
    let mut c = tx.snapshot_cursor().unwrap();
    let mut more = c.seek_begin().unwrap();
    while more {
        out.insert(c.key().to_vec(), c.value().unwrap().expect("a value"));
        more = c.next().unwrap();
    }
    out
}
fn committed(db: &big::Database) -> Model {
    let rs = db.start_read_session().unwrap();
    let mut out = Model::new();
    let mut c = rs.create_cursor(0).unwrap();
    let mut more = c.seek_begin().unwrap();
    while more {
        out.insert(c.key().to_vec(), c.value().unwrap().expect("a value"));
        more = c.next().unwrap();
    }
    out
}
/// Some writes and removes, to the transaction and to the model alike.
fn write_some(tx: &mut big::Transaction, model: &mut Model, rng: &mut Rng, keys: u64) {
    for _ in 0..1 + rng.below(40) {
        let k = key(rng.below(keys));
        if rng.below(4) == 0 {
            let was = model.remove(&k).is_some();
            assert_eq!(tx.remove(&k).unwrap(), if was { 0 } else { -1 });
        } else {
            let v = value(rng);
            tx.upsert(&k, &v).unwrap();
            model.insert(k, v);
        }
    }
}
/// A frame that writes, makes frames of its own down to `depth`, and is then
/// kept or given up. `model` is left as the transaction must then read.
fn frame_of(tx: &mut big::Transaction, model: &mut Model, rng: &mut Rng, depth: u32) {
    let before = model.clone();
    let mut frame = tx.sub_transaction().unwrap();
    write_some(&mut frame, model, rng, 300);
    for _ in 0..rng.below(3) {
        if depth > 0 {
            frame_of(&mut frame, model, rng, depth - 1);
            write_some(&mut frame, model, rng, 300);
        }
    }
    assert_eq!(&contents(&frame), model, "inside the frame, before it ends");
    match rng.below(3) {
        0 => frame.commit().unwrap(),
        1 => {
            frame.abort().unwrap();
            *model = before;
        }
        _ => {
            drop(frame); // dropped: given up
            *model = before;
        }
    }
    assert_eq!(&contents(tx), model, "after the frame ended");
}

#[test]
fn a_block_of_transactions_each_kept_or_given_up() {
    for seed in [1u64, 2, 3, 4, 5, 6, 7, 8] {
        let temp = Scratch::new(&format!("sub-block-{seed}"));
        let mut rng = Rng::new(seed);
        let mut model = Model::new();
        {
            let db = open(&temp, OpenMode::CreateOnly, SyncMode::None);
            let ws = db.start_write_session().unwrap();
            // three blocks: the second is given up whole
            for block in 0..3 {
                let at_start = model.clone();
                let mut tx = ws.start_transaction(0).unwrap();
                write_some(&mut tx, &mut model, &mut rng, 300);
                for _ in 0..12 {
                    frame_of(&mut tx, &mut model, &mut rng, 3);
                }
                assert_eq!(committed(&db), at_start, "seed {seed}: nothing is seen before the commit");
                if block == 1 {
                    tx.abort().unwrap();
                    model = at_start;
                } else {
                    tx.commit().unwrap();
                }
                assert_eq!(committed(&db), model, "seed {seed}, block {block}");
            }
            drop(ws);
            db.close().unwrap();
        }
        let db = open(&temp, OpenMode::OpenExisting, SyncMode::None);
        assert_eq!(committed(&db), model, "seed {seed}: after a close and an open");
    }
}

#[test]
fn frames_nest_to_any_depth_and_end_in_any_order_of_keep_and_give_up() {
    let temp = Scratch::new("sub-deep");
    let db = open(&temp, OpenMode::CreateOnly, SyncMode::None);
    let ws = db.start_write_session().unwrap();
    let mut tx = ws.start_transaction(0).unwrap();
    tx.upsert(b"base", b"0").unwrap();
    // 200 deep: every level writes its own key and one shared key; the levels
    // whose number is a multiple of 7 are given up, and with each of them
    // everything deeper, whatever the deeper frames did.
    fn descend(tx: &mut big::Transaction, level: u32, model: &mut Model) {
        if level == 200 {
            return;
        }
        let before = model.clone();
        let mut frame = tx.sub_transaction().unwrap();
        let k = format!("level-{level:03}").into_bytes();
        frame.upsert(&k, b"x").unwrap();
        frame.upsert(b"shared", &level.to_le_bytes()).unwrap();
        model.insert(k, b"x".to_vec());
        model.insert(b"shared".to_vec(), level.to_le_bytes().to_vec());
        descend(&mut frame, level + 1, model);
        if level % 7 == 0 {
            frame.abort().unwrap();
            *model = before;
        } else {
            frame.commit().unwrap();
        }
    }
    let mut model = Model::from([(b"base".to_vec(), b"0".to_vec())]);
    descend(&mut tx, 0, &mut model);
    // level 0 was given up: nothing but the base is left
    assert_eq!(model.len(), 1);
    assert_eq!(contents(&tx), model);
    // and again from level 1, so that something is kept
    descend(&mut tx, 1, &mut model);
    assert_eq!(model.len(), 1 + 6 + 1, "levels 1 to 6 and the shared key");
    assert_eq!(model[b"shared".as_slice()], 6u32.to_le_bytes());
    assert_eq!(contents(&tx), model);
    tx.commit().unwrap();
    assert_eq!(committed(&db), model);
}

#[test]
fn a_frame_gives_up_a_nested_tree_and_a_replaced_root_too() {
    let temp = Scratch::new("sub-trees");
    let db = open(&temp, OpenMode::CreateOnly, SyncMode::None);
    let ws = db.start_write_session().unwrap();
    // a tree to nest, built aside
    let nested = {
        let mut edit = ws.start_write_transaction(ws.create_temporary_tree().unwrap()).unwrap();
        edit.upsert(b"inner", b"1").unwrap();
        edit.get_tree().unwrap()
    };
    let mut tx = ws.start_transaction(0).unwrap();
    tx.upsert(b"plain", b"p").unwrap();
    {
        let mut frame = tx.sub_transaction().unwrap();
        frame.upsert_subtree(b"tree", &nested).unwrap();
        frame.remove(b"plain").unwrap();
        frame.abort().unwrap();
    }
    assert_eq!(tx.get(b"plain").unwrap().as_deref(), Some(b"p".as_slice()));
    assert!(tx.get_any(b"tree").unwrap().is_none(), "the nested tree went with the frame");
    {
        // the whole working tree replaced inside a frame that is given up
        let mut frame = tx.sub_transaction().unwrap();
        let displaced = frame.primary().set_root(ws.create_temporary_tree().unwrap()).unwrap();
        assert!(frame.get(b"plain").unwrap().is_none());
        drop(displaced);
        frame.abort().unwrap();
    }
    assert_eq!(tx.get(b"plain").unwrap().as_deref(), Some(b"p".as_slice()));
    {
        let mut frame = tx.sub_transaction().unwrap();
        frame.upsert_subtree(b"tree", &nested).unwrap();
        frame.commit().unwrap();
    }
    tx.commit().unwrap();
    drop(nested);
    let rs = db.start_read_session().unwrap();
    let mut c = rs.create_cursor(0).unwrap();
    assert!(c.lower_bound(b"tree").unwrap());
    assert!(c.is_subtree().unwrap());
    let inner = c.subtree_cursor().unwrap().expect("a nested tree");
    assert_eq!(inner.get(b"inner").unwrap().as_deref(), Some(b"1".as_slice()));
}

#[test]
fn a_frame_left_open_when_the_transaction_ends_does_nothing() {
    let temp = Scratch::new("sub-order");
    let db = open(&temp, OpenMode::CreateOnly, SyncMode::None);
    let ws = db.start_write_session().unwrap();
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"a", b"1").unwrap();
        tx.commit().unwrap();
    }
    {
        // a transaction dropped with frames written through and never ended
        let mut tx = ws.start_transaction(0).unwrap();
        let mut frame = tx.sub_transaction().unwrap();
        frame.upsert(b"b", b"2").unwrap();
        let mut deeper = frame.sub_transaction().unwrap();
        deeper.upsert(b"c", b"3").unwrap();
    }
    assert_eq!(committed(&db), Model::from([(b"a".to_vec(), b"1".to_vec())]));
    // the root is free again: the next transaction starts at once
    let mut tx = ws.start_transaction(0).unwrap();
    tx.upsert(b"d", b"4").unwrap();
    tx.commit().unwrap();
    assert_eq!(committed(&db).len(), 2);
}

#[test]
fn the_sync_of_one_commit_is_the_callers() {
    let temp = Scratch::new("sub-sync");
    // a store that flushes every commit
    let db = open(&temp, OpenMode::CreateOnly, SyncMode::Fsync);
    let ws = db.start_write_session().unwrap();
    let flushes = |db: &big::Database| db.commit_flushes().unwrap();
    let at_start = flushes(&db);
    let mut tx = ws.start_transaction(0).unwrap();
    tx.upsert(b"flushed", b"1").unwrap();
    tx.commit().unwrap();
    let after_one = flushes(&db);
    assert!(after_one > at_start, "the database's mode: the commit flushed");
    // the caller says none: published, not flushed
    let mut tx = ws.start_transaction(0).unwrap();
    tx.upsert(b"not-flushed", b"2").unwrap();
    tx.commit_synced(SyncMode::None).unwrap();
    let after_two = flushes(&db);
    assert_eq!(after_two, after_one, "no flush was made");
    assert_eq!(committed(&db).len(), 2, "and the commit is seen");
    // a mode given for one commit again, and its number
    let mut tx = ws.start_transaction(0).unwrap();
    tx.upsert(b"flushed-again", b"3").unwrap();
    let version = tx.commit_versioned_synced(SyncMode::Fsync).unwrap();
    assert!(version > 0);
    assert!(flushes(&db) > after_two);
    // and the database's mode is what a plain commit goes by, as before
    let mut tx = ws.start_transaction(0).unwrap();
    tx.upsert(b"plain", b"4").unwrap();
    tx.commit().unwrap();
    drop(ws);
    db.close().unwrap();
    let db = open(&temp, OpenMode::OpenExisting, SyncMode::Fsync);
    assert_eq!(committed(&db).len(), 4);
}
