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
    let len = if rng.below(8) == 0 {
        3000
    } else {
        1 + rng.below(40)
    };
    let salt = rng.next();
    (0..len)
        .map(|i| (i.wrapping_mul(31) ^ salt) as u8)
        .collect()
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
                assert_eq!(
                    committed(&db),
                    at_start,
                    "seed {seed}: nothing is seen before the commit"
                );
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
        assert_eq!(
            committed(&db),
            model,
            "seed {seed}: after a close and an open"
        );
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
        let mut edit = ws
            .start_write_transaction(ws.create_temporary_tree().unwrap())
            .unwrap();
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
    assert!(
        tx.get_any(b"tree").unwrap().is_none(),
        "the nested tree went with the frame"
    );
    {
        // the whole working tree replaced inside a frame that is given up
        let mut frame = tx.sub_transaction().unwrap();
        let displaced = frame
            .primary()
            .set_root(ws.create_temporary_tree().unwrap())
            .unwrap();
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
    assert_eq!(
        inner.get(b"inner").unwrap().as_deref(),
        Some(b"1".as_slice())
    );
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
    assert_eq!(
        committed(&db),
        Model::from([(b"a".to_vec(), b"1".to_vec())])
    );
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
    assert!(
        after_one > at_start,
        "the database's mode: the commit flushed"
    );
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

#[test]
fn a_commit_hands_back_the_tree_it_published_whatever_is_committed_next() {
    let temp = Scratch::new("sub-commit-tree");
    let db = open(&temp, OpenMode::CreateOnly, SyncMode::None);
    const CHAIN: u32 = 0;
    const SNAPSHOTS: u32 = 1;
    let ws = db.start_write_session().unwrap();
    {
        let mut tx = ws.start_transaction(CHAIN).unwrap();
        tx.upsert(b"height", b"0").unwrap();
        tx.commit().unwrap();
    }
    // Another thread is waiting for the root while this one holds it: its
    // commit follows this one's at once, before this thread does anything
    // else. The tree this commit hands back is this commit's all the same.
    let (started, waiting) = std::sync::mpsc::channel::<()>();
    let mut tx = ws.start_transaction(CHAIN).unwrap();
    let other = {
        let db = db.clone();
        std::thread::spawn(move || {
            let ws = db.start_write_session().unwrap();
            started.send(()).unwrap();
            let mut tx = ws.start_transaction(CHAIN).unwrap(); // waits
            tx.upsert(b"height", b"2").unwrap();
            tx.upsert(b"late", b"x").unwrap();
            tx.commit().unwrap();
        })
    };
    waiting.recv().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50)); // let it reach the wait
    tx.upsert(b"height", b"1").unwrap();
    let block_1 = tx.commit_tree().unwrap();
    other.join().unwrap();
    // the root has moved on
    assert_eq!(committed(&db)[b"height".as_slice()], b"2");
    // the tree has not
    let read = |tree: &big::Tree, key: &[u8]| tree.snapshot_cursor().unwrap().get(key).unwrap();
    assert_eq!(read(&block_1, b"height").as_deref(), Some(b"1".as_slice()));
    assert!(read(&block_1, b"late").is_none());
    // stored as block 1's snapshot under another root, and read back from there
    {
        let mut snap = ws.start_transaction(SNAPSHOTS).unwrap();
        snap.upsert_subtree(b"00000001/aa", &block_1).unwrap();
        snap.commit().unwrap();
    }
    drop(block_1);
    let rs = db.start_read_session().unwrap();
    let mut c = rs.create_cursor(SNAPSHOTS).unwrap();
    assert!(c.lower_bound(b"00000001/").unwrap());
    let state = c.subtree_cursor().unwrap().expect("the saved tree");
    assert_eq!(
        state.get(b"height").unwrap().as_deref(),
        Some(b"1".as_slice())
    );
    assert!(state.get(b"late").unwrap().is_none());
}

#[test]
fn a_speculative_run_reads_the_root_with_its_own_writes_and_leaves_nothing() {
    let temp = Scratch::new("sub-transient");
    let db = open(&temp, OpenMode::CreateOnly, SyncMode::None);
    let ws = db.start_write_session().unwrap();
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"a", b"1").unwrap();
        tx.upsert(b"b", b"2").unwrap();
        tx.commit().unwrap();
    }
    let before = committed(&db);
    // two at once, and the root's own transaction beside them: none waits
    let mut one = ws.start_transient_transaction(0).unwrap();
    let mut two = ws.start_transient_transaction(0).unwrap();
    one.upsert(b"a", b"one").unwrap();
    one.remove(b"b").unwrap();
    one.upsert(b"c", b"3").unwrap();
    two.upsert(b"a", b"two").unwrap();
    assert_eq!(one.get(b"a").unwrap().as_deref(), Some(b"one".as_slice()));
    assert!(one.get(b"b").unwrap().is_none());
    assert_eq!(two.get(b"a").unwrap().as_deref(), Some(b"two".as_slice()));
    assert_eq!(two.get(b"b").unwrap().as_deref(), Some(b"2".as_slice()));
    // ordered, with its changes applied
    let mut keys = Vec::new();
    let mut c = one.snapshot_cursor().unwrap();
    let mut more = c.seek_begin().unwrap();
    while more {
        keys.push(c.key().to_vec());
        more = c.next().unwrap();
    }
    assert_eq!(keys, vec![b"a".to_vec(), b"c".to_vec()]);
    // a block is applied meanwhile; the speculative runs go on reading the
    // root as it was when they began
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"b", b"changed").unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(two.get(b"b").unwrap().as_deref(), Some(b"2".as_slice()));
    drop(one);
    drop(two);
    let mut after = before.clone();
    after.insert(b"b".to_vec(), b"changed".to_vec());
    assert_eq!(
        committed(&db),
        after,
        "nothing of a speculative run is left"
    );
}

#[test]
fn a_speculative_run_starts_while_a_block_holds_the_root() {
    let temp = Scratch::new("sub-transient-during");
    let db = open(&temp, OpenMode::CreateOnly, SyncMode::None);
    let ws = db.start_write_session().unwrap();
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"height", b"1").unwrap();
        tx.commit().unwrap();
    }
    // the block's transaction, open on this thread for the whole test
    let mut block = ws.start_transaction(0).unwrap();
    block.upsert(b"height", b"2").unwrap();
    // another thread starts and finishes a speculative run meanwhile: it does
    // not wait for the block, and it reads what was last committed
    let seen = {
        let db = db.clone();
        std::thread::spawn(move || {
            let ws = db.start_write_session().unwrap();
            let mut spec = ws.start_transient_transaction(0).unwrap();
            spec.upsert(b"mine", b"x").unwrap();
            (spec.get(b"height").unwrap(), spec.get(b"mine").unwrap())
        })
        .join()
        .unwrap()
    };
    assert_eq!(
        seen.0.as_deref(),
        Some(b"1".as_slice()),
        "the last committed state, not the block's"
    );
    assert_eq!(seen.1.as_deref(), Some(b"x".as_slice()));
    block.commit().unwrap();
    assert_eq!(
        committed(&db),
        Model::from([(b"height".to_vec(), b"2".to_vec())])
    );
}

#[test]
fn every_blocks_tree_saved_under_another_root_stays_that_blocks_state() {
    // The fork/snapshot shape: a chain root written block after block with
    // no flush, the tree each commit hands back stored under
    // "blocknum/objective" of a snapshot root, and, at the end, a switch
    // back to an earlier block by setting the chain root to its saved tree.
    let temp = Scratch::new("sub-snapshots");
    const CHAIN: u32 = 0;
    const SNAPSHOTS: u32 = 3;
    const BLOCKS: u64 = 60;
    let mut rng = Rng::new(77);
    let mut model = Model::new();
    let mut states: Vec<Model> = Vec::new();
    let name = |block: u64| format!("{block:08}/objective").into_bytes();
    let saved = |db: &big::Database, block: u64| -> Model {
        let rs = db.start_read_session().unwrap();
        let mut c = rs.create_cursor(SNAPSHOTS).unwrap();
        assert!(c.lower_bound(&name(block)).unwrap() && c.key() == name(block).as_slice());
        let mut sub = c.subtree_cursor().unwrap().expect("a saved tree");
        let mut out = Model::new();
        let mut more = sub.seek_begin().unwrap();
        while more {
            out.insert(sub.key().to_vec(), sub.value().unwrap().unwrap());
            more = sub.next().unwrap();
        }
        out
    };
    {
        let db = open(&temp, OpenMode::CreateOnly, SyncMode::None);
        let ws = db.start_write_session().unwrap();
        for block in 0..BLOCKS {
            let mut tx = ws.start_transaction(CHAIN).unwrap();
            write_some(&mut tx, &mut model, &mut rng, 400);
            let tree = tx.commit_tree_synced(SyncMode::None).unwrap();
            let mut snap = ws.start_transaction(SNAPSHOTS).unwrap();
            snap.upsert_subtree(&name(block), &tree).unwrap();
            snap.commit_synced(SyncMode::None).unwrap();
            states.push(model.clone());
        }
        // every saved tree is its own block's state, after all the later writes
        for block in 0..BLOCKS {
            assert_eq!(saved(&db, block), states[block as usize], "block {block}");
        }
        // switch back to block 20 and build two blocks on it
        let rs = db.start_read_session().unwrap();
        let mut c = rs.create_cursor(SNAPSHOTS).unwrap();
        assert!(c.lower_bound(&name(20)).unwrap());
        let ancestor = c.subtree().unwrap().expect("a saved tree");
        let ancestor = ws.adopt(&ancestor.share());
        let mut tx = ws.start_transaction(CHAIN).unwrap();
        drop(tx.primary().set_root(ancestor).unwrap());
        let mut fork = states[20].clone();
        assert_eq!(contents(&tx), fork);
        write_some(&mut tx, &mut fork, &mut rng, 400);
        tx.commit().unwrap();
        assert_eq!(committed(&db), fork);
        // the saved trees are untouched by the fork's writes, block 20's included
        for block in [0, 19, 20, 21, BLOCKS - 1] {
            assert_eq!(
                saved(&db, block),
                states[block as usize],
                "block {block} after the switch"
            );
        }
        model = fork;
        drop(rs);
        drop(ws);
        db.close().unwrap();
    }
    let db = open(&temp, OpenMode::OpenExisting, SyncMode::None);
    assert_eq!(committed(&db), model);
    for block in [0, 20, BLOCKS - 1] {
        assert_eq!(
            saved(&db, block),
            states[block as usize],
            "block {block} after a reopen"
        );
    }
}
