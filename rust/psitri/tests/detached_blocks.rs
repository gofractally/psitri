//! Blocks built on detached trees and appended to a fork database: no root's
//! writer is held while a block is built, so forks are built at the same
//! time; the only top-root transaction is the short append.
//!
//! * The fork database is a top root: `<height>/<fork>/objective` and
//!   `<height>/<fork>/history` hold a block's trees, `head` names the head.
//! * A block is built by a thread with its own session: it takes its
//!   parent's two trees out of the fork database and edits copy-on-write
//!   clones of them with detached editors (a frame for each of the block's
//!   transactions, kept or given up). Nobody else edits those clones: a tree
//!   with one writer is a temporary tree set whole as a value, and only a
//!   tree that several writers read, modify and write is a top root.
//! * The builder itself then appends its block: one short transaction on
//!   the fork database that stores its two trees under the block's key. The
//!   commit syncs what that session wrote, the trees included: there is no
//!   separate sync and no hand-over to another session.
//! * A head-state top root is a read cache: set to the head's objective
//!   tree when the head moves, so a reader finds the head in one lookup.
mod common;
use common::*;

use psitri::big::AnyValue;
use psitri::{big, BigEngine, OpenMode, SyncMode};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Barrier, Mutex};

const FORKS: u32 = 0; // the fork database
const HEAD_CACHE: u32 = 1; // the head's objective state, for readers
type Model = BTreeMap<Vec<u8>, Vec<u8>>;

fn open(temp: &Scratch, mode: OpenMode) -> big::Database {
    big::Database::open(
        temp.path(),
        mode,
        &<BigEngine as TestEngine>::config(SyncMode::None),
    )
    .unwrap()
}
fn block_key(height: u32, fork: u8, what: &str) -> Vec<u8> {
    format!("{height:08}/{}/{what}", fork as char).into_bytes()
}
fn contents(mut c: big::Cursor) -> Model {
    let mut out = Model::new();
    let mut more = c.seek_begin().unwrap();
    while more {
        out.insert(c.key().to_vec(), c.value().unwrap().expect("a value"));
        more = c.next().unwrap();
    }
    out
}
fn subtree_of(tree: &big::Tree, key: &[u8]) -> big::Tree {
    match tree.get_any(key).unwrap() {
        Some(AnyValue::Subtree(t)) => t,
        _ => panic!("{} holds no tree", String::from_utf8_lossy(key)),
    }
}
/// What a block does to its parent's state and history, to the trees and to
/// the models alike: twelve transactions, each a frame, a third given up.
fn build_block(
    ws: &big::WriteSession,
    parent: (big::Tree, big::Tree),
    models: &mut (Model, Model),
    height: u32,
    fork: u8,
    seed: u64,
) -> (big::Tree, big::Tree) {
    let mut rng = Rng::new(seed);
    let mut state = ws.start_write_transaction(parent.0).unwrap();
    let mut history = ws.start_write_transaction(parent.1).unwrap();
    for t in 0..12u32 {
        let before = models.0.clone();
        let mut frame = state.sub_transaction().unwrap();
        for _ in 0..1 + rng.below(25) {
            let k = format!("acct{:04}", rng.below(500)).into_bytes();
            if rng.below(5) == 0 {
                let was = models.0.remove(&k).is_some();
                assert_eq!(frame.remove(&k).unwrap(), if was { 0 } else { -1 });
            } else {
                let len = if rng.below(12) == 0 {
                    2600
                } else {
                    8 + rng.below(40)
                };
                let v = vec![(height as u8) ^ fork ^ (t as u8); len as usize];
                frame.upsert(&k, &v).unwrap();
                models.0.insert(k, v);
            }
        }
        // a frame inside the frame, always given up
        {
            let mut inner = frame.sub_transaction().unwrap();
            inner.upsert(b"never", b"kept").unwrap();
            inner.abort().unwrap();
        }
        if rng.below(3) == 0 {
            frame.abort().unwrap(); // the transaction failed: nothing of it stays
            models.0 = before;
        } else {
            frame.commit().unwrap();
            // only a transaction that stays is recorded in the history
            let k = format!("{height:08}/{t:03}").into_bytes();
            let v = vec![fork; 30];
            history.upsert(&k, &v).unwrap();
            models.1.insert(k, v);
        }
    }
    let _ = ws;
    (state.get_tree().unwrap(), history.get_tree().unwrap())
}

#[test]
fn two_forks_are_built_at_once_and_appended_in_one_short_transaction() {
    let heights: u32 = std::env::var("FORK_HEIGHTS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(25);
    let temp = Scratch::new("detached-forks");
    let db = open(&temp, OpenMode::CreateOnly);
    let mut models: BTreeMap<(u32, u8), (Model, Model)> = BTreeMap::new();
    // genesis: an empty state and history under height 0 of both forks
    {
        let ws = db.start_write_session().unwrap();
        let mut tx = ws.start_transaction(FORKS).unwrap();
        for fork in [b'a', b'b'] {
            tx.upsert_subtree(
                &block_key(0, fork, "objective"),
                &ws.create_temporary_tree().unwrap(),
            )
            .unwrap();
            tx.upsert_subtree(
                &block_key(0, fork, "history"),
                &ws.create_temporary_tree().unwrap(),
            )
            .unwrap();
            models.insert((0, fork), Default::default());
        }
        tx.upsert(b"head", &block_key(0, b'a', "")).unwrap();
        tx.commit().unwrap();
    }
    // readers of the head cache and of saved blocks, throughout
    let stop = Arc::new(AtomicBool::new(false));
    let published: Arc<Mutex<BTreeMap<(u32, u8), (Model, Model)>>> =
        Arc::new(Mutex::new(models.clone()));
    let readers: Vec<_> = (0..2u64)
        .map(|n| {
            let (db, stop, published) = (db.clone(), stop.clone(), published.clone());
            std::thread::spawn(move || {
                let rs = db.start_read_session().unwrap();
                let mut rng = Rng::new(70 + n);
                let mut checked = 0u64;
                while !stop.load(Relaxed) {
                    // The model first, the key and its content under one lock:
                    // what was published by then is in the root read after it,
                    // unless it has been pruned meanwhile (then it is skipped).
                    let ((height, fork), expect) = {
                        let p = published.lock().unwrap();
                        let at = rng.below(p.len() as u64) as usize;
                        let (k, v) = p.iter().nth(at).unwrap();
                        (*k, v.clone())
                    };
                    let forks = rs.get_root(FORKS).unwrap();
                    let Some(AnyValue::Subtree(state)) = forks
                        .get_any(&block_key(height, fork, "objective"))
                        .unwrap()
                    else {
                        continue; // pruned between the two reads
                    };
                    let Some(AnyValue::Subtree(history)) =
                        forks.get_any(&block_key(height, fork, "history")).unwrap()
                    else {
                        continue;
                    };
                    assert_eq!(contents(state.snapshot_cursor().unwrap()), expect.0);
                    assert_eq!(contents(history.snapshot_cursor().unwrap()), expect.1);
                    checked += 1;
                }
                checked
            })
        })
        .collect();

    let collector = db.start_write_session().unwrap();
    for height in 1..=heights {
        // both forks' builders start together, each from its own parent, and
        // each appends its own block: two short transactions on the fork
        // database, one after the other, in whichever order they arrive
        let go = Arc::new(Barrier::new(2));
        let builders: Vec<_> = [b'a', b'b']
            .into_iter()
            .map(|fork| {
                let (db, go, published) = (db.clone(), go.clone(), published.clone());
                let mut m = models[&(height - 1, fork)].clone();
                std::thread::spawn(move || {
                    let ws = db.start_write_session().unwrap();
                    let forks = ws.get_root(FORKS).unwrap();
                    let parent = (
                        subtree_of(&forks, &block_key(height - 1, fork, "objective")),
                        subtree_of(&forks, &block_key(height - 1, fork, "history")),
                    );
                    drop(forks);
                    go.wait();
                    let (state, history) = build_block(
                        &ws,
                        parent,
                        &mut m,
                        height,
                        fork,
                        (height as u64) << 8 | fork as u64,
                    );
                    // the append: the only time a root's writer is held
                    {
                        let mut tx = ws.start_transaction(FORKS).unwrap();
                        tx.upsert_subtree(&block_key(height, fork, "objective"), &state)
                            .unwrap();
                        tx.upsert_subtree(&block_key(height, fork, "history"), &history)
                            .unwrap();
                        // (the model first: a reader that sees the commit finds its model)
                        published.lock().unwrap().insert((height, fork), m.clone());
                        tx.commit().unwrap();
                    }
                    // the builder goes on writing in the same session afterwards
                    let mut scratch = ws
                        .start_write_transaction(ws.adopt(&state.clone().share()))
                        .unwrap();
                    for i in 0..200u32 {
                        scratch
                            .upsert(format!("acct{i:04}").as_bytes(), b"scribbled over")
                            .unwrap();
                    }
                    drop(scratch);
                    (fork, state.share(), m)
                })
            })
            .collect();
        let built: Vec<_> = builders.into_iter().map(|b| b.join().unwrap()).collect();
        // the head alternates between the forks; old blocks are pruned
        let head_fork = if height % 2 == 0 { b'a' } else { b'b' };
        {
            let mut tx = collector.start_transaction(FORKS).unwrap();
            tx.upsert(b"head", &block_key(height, head_fork, ""))
                .unwrap();
            if height > 4 {
                for fork in [b'a', b'b'] {
                    for what in ["objective", "history"] {
                        assert_eq!(tx.remove(&block_key(height - 5, fork, what)).unwrap(), 0);
                    }
                }
                let mut p = published.lock().unwrap();
                p.remove(&(height - 5, b'a'));
                p.remove(&(height - 5, b'b'));
            }
            tx.commit().unwrap();
        }
        // the head cache: the head's objective tree, as a top root of its own
        let head_state = built.iter().find(|b| b.0 == head_fork).unwrap().1.clone();
        collector
            .set_root(HEAD_CACHE, &collector.adopt(&head_state))
            .unwrap();
        for (fork, _, m) in built {
            models.insert((height, fork), m);
        }
        assert_eq!(
            contents(
                collector
                    .get_root(HEAD_CACHE)
                    .unwrap()
                    .snapshot_cursor()
                    .unwrap()
            ),
            models[&(height, head_fork)].0,
            "height {height}: the head cache is the head's state"
        );
    }
    stop.store(true, Relaxed);
    let checked: u64 = readers.into_iter().map(|r| r.join().unwrap()).sum();
    assert!(checked > 0);

    // what is left: the last five heights of both forks, exact; `head` names one
    let forks = collector.get_root(FORKS).unwrap();
    for height in heights.saturating_sub(4)..=heights {
        for fork in [b'a', b'b'] {
            let m = &models[&(height, fork)];
            assert_eq!(
                &contents(
                    subtree_of(&forks, &block_key(height, fork, "objective"))
                        .snapshot_cursor()
                        .unwrap()
                ),
                &m.0
            );
            assert_eq!(
                &contents(
                    subtree_of(&forks, &block_key(height, fork, "history"))
                        .snapshot_cursor()
                        .unwrap()
                ),
                &m.1
            );
            assert!(!m.0.contains_key(b"never".as_slice()));
        }
    }
    assert!(
        forks
            .get(&block_key(1, b'a', "objective"))
            .unwrap()
            .is_none()
            || heights <= 5
    );
    drop(forks);
    println!(
        "{heights} heights x 2 forks built side by side; readers checked {checked} saved blocks"
    );
    // everything given up: nothing left, no release went wrong
    collector
        .set_root(HEAD_CACHE, &big::Tree::default())
        .unwrap();
    assert!(settled_objects(&db) > 0);
    collector.set_root(FORKS, &big::Tree::default()).unwrap();
    assert_eq!(settled_objects(&db), 0);
}

#[test]
fn a_fork_database_built_this_way_reopens_as_it_was() {
    let temp = Scratch::new("detached-reopen");
    let mut models = (Model::new(), Model::new());
    {
        let db = open(&temp, OpenMode::CreateOnly);
        let ws = db.start_write_session().unwrap();
        let mut parent = (
            ws.create_temporary_tree().unwrap(),
            ws.create_temporary_tree().unwrap(),
        );
        for height in 1..=10u32 {
            let (state, history) =
                build_block(&ws, parent, &mut models, height, b'a', height as u64);
            let mut tx = ws.start_transaction(FORKS).unwrap();
            tx.upsert_subtree(&block_key(height, b'a', "objective"), &state)
                .unwrap();
            tx.upsert_subtree(&block_key(height, b'a', "history"), &history)
                .unwrap();
            tx.upsert(b"head", &block_key(height, b'a', "")).unwrap();
            tx.commit().unwrap();
            parent = (state, history);
        }
        drop(parent);
        drop(ws);
        db.close().unwrap();
    }
    let db = open(&temp, OpenMode::OpenExisting);
    let rs = db.start_read_session().unwrap();
    let forks = rs.get_root(FORKS).unwrap();
    let head = forks.get(b"head").unwrap().expect("a head");
    assert_eq!(head, block_key(10, b'a', ""));
    let mut key = head.clone();
    key.extend_from_slice(b"objective");
    assert_eq!(
        contents(subtree_of(&forks, &key).snapshot_cursor().unwrap()),
        models.0
    );
    let mut key = head;
    key.extend_from_slice(b"history");
    assert_eq!(
        contents(subtree_of(&forks, &key).snapshot_cursor().unwrap()),
        models.1
    );
}

#[test]
fn a_speculative_block_is_the_same_path_abandoned() {
    // validation of a block that is not kept: built exactly as a kept one
    // is, on clones of the parent's trees, and then dropped where the kept
    // one is appended. Nothing of it is left, and the parent is as it was.
    let temp = Scratch::new("detached-speculative");
    let db = open(&temp, OpenMode::CreateOnly);
    let ws = db.start_write_session().unwrap();
    let mut models = (Model::new(), Model::new());
    let parent = build_block(
        &ws,
        (
            ws.create_temporary_tree().unwrap(),
            ws.create_temporary_tree().unwrap(),
        ),
        &mut models,
        1,
        b'a',
        1,
    );
    {
        let mut tx = ws.start_transaction(FORKS).unwrap();
        tx.upsert_subtree(&block_key(1, b'a', "objective"), &parent.0)
            .unwrap();
        tx.upsert_subtree(&block_key(1, b'a', "history"), &parent.1)
            .unwrap();
        tx.commit().unwrap();
    }
    drop(parent);
    let baseline = settled_objects(&db);
    // several at once, on other threads, while this one appends nothing
    let runs: Vec<_> = (0..4u64)
        .map(|n| {
            let db = db.clone();
            let mut scratch_models = models.clone();
            std::thread::spawn(move || {
                let ws = db.start_write_session().unwrap();
                let forks = ws.get_root(FORKS).unwrap();
                let parent = (
                    subtree_of(&forks, &block_key(1, b'a', "objective")),
                    subtree_of(&forks, &block_key(1, b'a', "history")),
                );
                drop(forks);
                let built = build_block(&ws, parent, &mut scratch_models, 2, b'a', 100 + n);
                // read back as built, then abandoned
                assert_eq!(
                    contents(built.0.snapshot_cursor().unwrap()),
                    scratch_models.0
                );
                drop(built);
            })
        })
        .collect();
    for r in runs {
        r.join().unwrap();
    }
    assert_eq!(
        settled_objects(&db),
        baseline,
        "nothing of an abandoned block is left"
    );
    let forks = ws.get_root(FORKS).unwrap();
    assert_eq!(
        contents(
            subtree_of(&forks, &block_key(1, b'a', "objective"))
                .snapshot_cursor()
                .unwrap()
        ),
        models.0
    );
    assert_eq!(
        contents(
            subtree_of(&forks, &block_key(1, b'a', "history"))
                .snapshot_cursor()
                .unwrap()
        ),
        models.1
    );
}
