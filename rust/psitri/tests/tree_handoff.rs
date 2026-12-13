//! Trees handed between threads (`SharedTree`), in the shape the node uses:
//! several threads each commit a top root of their own, hand the tree that
//! commit published to a collector, and the collector stores all of them
//! under one key of a snapshot root in one transaction; readers on other
//! threads read the snapshots meanwhile; old snapshots are pruned.
//!
//! What is checked: every snapshot holds, for each writer, exactly the state
//! that writer committed for that block (never a later one, never a torn
//! one); copies of a shared tree made and dropped on many threads, in any
//! order, cost one reference; and when every holder is gone, nothing is left
//! allocated and no release went wrong.
mod common;
use common::*;

use psitri::{big, BigEngine, OpenMode, SyncMode};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc;
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

const SNAPSHOTS: u32 = 9;
const WRITERS: u32 = 4; // roots 0..4: "objective" and three "event indexes"
const KEPT: u64 = 6;

fn open(temp: &Scratch, mode: OpenMode) -> big::Database {
    big::Database::open(
        temp.path(),
        mode,
        &<BigEngine as TestEngine>::config(SyncMode::None),
    )
    .unwrap()
}
/// What writer `w` holds after its block `block`: a function of both, so that
/// whoever finds a tree of that lineage knows what it must hold.
fn expected(w: u32, block: u64) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let mut out = BTreeMap::new();
    out.insert(b"~block".to_vec(), block.to_le_bytes().to_vec());
    // every block rewrites a tenth of 400 rows and the writer's own counter
    for row in 0..400u64 {
        let last = (0..=block).rev().find(|b| (row + b + w as u64) % 10 == 0);
        if let Some(b) = last {
            out.insert(
                format!("row{row:04}").into_bytes(),
                vec![(b as u8) ^ (w as u8); 20 + (row % 50) as usize],
            );
        }
    }
    out
}
fn apply_block(tx: &mut big::Transaction, w: u32, block: u64) {
    tx.upsert(b"~block", &block.to_le_bytes()).unwrap();
    for row in 0..400u64 {
        if (row + block + w as u64) % 10 == 0 {
            tx.upsert(
                format!("row{row:04}").as_bytes(),
                &vec![(block as u8) ^ (w as u8); 20 + (row % 50) as usize],
            )
            .unwrap();
        }
    }
}
fn contents(mut c: big::Cursor) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut more = c.seek_begin().unwrap();
    while more {
        out.insert(c.key().to_vec(), c.value().unwrap().expect("a value"));
        more = c.next().unwrap();
    }
    out
}
fn snapshot_key(block: u64, w: u32) -> Vec<u8> {
    format!("{block:010}/root{w}").into_bytes()
}

#[test]
fn threads_commit_their_roots_and_a_collector_saves_every_blocks_trees() {
    let blocks: u64 = std::env::var("HANDOFF_BLOCKS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(120);
    let temp = Scratch::new("handoff-node");
    let db = open(&temp, OpenMode::CreateOnly);
    let stop = Arc::new(AtomicBool::new(false));
    let saved_upto = Arc::new(AtomicU64::new(0)); // blocks < this are in the snapshot root
    let pruned_below = Arc::new(AtomicU64::new(0));
    let failures = Arc::new(Mutex::new(Vec::<String>::new()));

    // the writers: one thread, one session, one root each; all apply block b
    // at the same time and hand the tree their commit published to the collector
    let start = Arc::new(Barrier::new(WRITERS as usize + 1));
    let done = Arc::new(Barrier::new(WRITERS as usize + 1));
    let (to_collector, from_writers) = mpsc::channel::<(u32, u64, big::SharedTree)>();
    let writers: Vec<_> = (0..WRITERS)
        .map(|w| {
            let (db, start, done, tx_out) = (
                db.clone(),
                start.clone(),
                done.clone(),
                to_collector.clone(),
            );
            std::thread::spawn(move || {
                let ws = db.start_write_session().unwrap();
                for block in 0..blocks {
                    start.wait();
                    let mut tx = ws.start_transaction(w).unwrap();
                    apply_block(&mut tx, w, block);
                    let tree = tx.commit_tree().unwrap();
                    // copies made and dropped here cost nothing more
                    let shared = tree.share();
                    let extra: Vec<_> = (0..3).map(|_| shared.clone()).collect();
                    tx_out.send((w, block, shared)).unwrap();
                    drop(extra);
                    done.wait();
                }
            })
        })
        .collect();
    drop(to_collector);

    // readers: any saved block, every writer's tree in it, whole and exact
    let readers: Vec<_> = (0..3u64)
        .map(|n| {
            let (db, stop, saved_upto, pruned_below, failures) =
                (db.clone(), stop.clone(), saved_upto.clone(), pruned_below.clone(), failures.clone());
            std::thread::spawn(move || {
                let rs = db.start_read_session().unwrap();
                let mut rng = Rng::new(900 + n);
                let mut checked = 0u64;
                while !stop.load(Relaxed) {
                    let upto = saved_upto.load(Relaxed);
                    if upto == 0 {
                        std::thread::yield_now();
                        continue;
                    }
                    // a snapshot of the snapshot root: what it holds stays whatever is pruned
                    let snaps = rs.get_root(SNAPSHOTS).unwrap();
                    let low = pruned_below.load(Relaxed);
                    let block = low + rng.below((upto - low).max(1));
                    let w = rng.below(WRITERS as u64) as u32;
                    let mut c = snaps.snapshot_cursor().unwrap();
                    if !(c.lower_bound(&snapshot_key(block, w)).unwrap() && c.key() == snapshot_key(block, w).as_slice()) {
                        continue; // pruned between the two loads
                    }
                    let got = contents(c.subtree_cursor().unwrap().expect("a saved tree"));
                    if got != expected(w, block) {
                        failures.lock().unwrap().push(format!(
                            "reader {n}: block {block} of writer {w} holds block {:?} with {} rows, expected {} rows",
                            got.get(b"~block".as_slice()),
                            got.len(),
                            expected(w, block).len()
                        ));
                        return checked;
                    }
                    checked += 1;
                }
                checked
            })
        })
        .collect();

    // the collector: after the writers of a block have joined, ONE transaction
    // on the snapshot root stores all their trees and prunes the oldest block
    {
        let ws = db.start_write_session().unwrap();
        for block in 0..blocks {
            start.wait();
            done.wait();
            let mut trees: Vec<(u32, big::SharedTree)> = Vec::new();
            for _ in 0..WRITERS {
                let (w, b, shared) = from_writers.recv().unwrap();
                assert_eq!(b, block);
                trees.push((w, shared));
            }
            let mut snap = ws.start_transaction(SNAPSHOTS).unwrap();
            for (w, shared) in &trees {
                // the three ways a session comes by a tree it did not write:
                // adopt of what the writer shared; adopt of a copy a reader
                // made; its own get_root (only right while the writer is idle,
                // which it is here: it waits at the barrier)
                let tree = match (block + *w as u64) % 3 {
                    0 => ws.adopt(shared),
                    1 => {
                        let rs = db.start_read_session().unwrap();
                        let through_reader = rs.adopt(shared).unwrap().share();
                        ws.adopt(&through_reader)
                    }
                    _ => ws.get_root(*w).unwrap(),
                };
                snap.upsert_subtree(&snapshot_key(block, *w), &tree)
                    .unwrap();
            }
            if block >= KEPT {
                pruned_below.store(block - KEPT + 1, Relaxed);
                for w in 0..WRITERS {
                    assert_eq!(snap.remove(&snapshot_key(block - KEPT, w)).unwrap(), 0);
                }
            }
            snap.commit_synced(SyncMode::None).unwrap();
            saved_upto.store(block + 1, Relaxed);
            drop(trees); // the collector's copies: the last ones the writers made
        }
    }
    for w in writers {
        w.join().unwrap();
    }
    stop.store(true, Relaxed);
    let checked: u64 = readers.into_iter().map(|r| r.join().unwrap()).sum();
    let failures = failures.lock().unwrap().clone();
    assert!(failures.is_empty(), "{failures:#?}");
    assert!(checked > 0, "the readers checked nothing");

    // every block still saved is exact, for every writer; pruned ones are gone
    let ws = db.start_write_session().unwrap();
    {
        let snaps = ws.get_root(SNAPSHOTS).unwrap();
        let mut c = snaps.snapshot_cursor().unwrap();
        let mut keys = Vec::new();
        let mut more = c.seek_begin().unwrap();
        while more {
            keys.push(c.key().to_vec());
            more = c.next().unwrap();
        }
        let want: Vec<Vec<u8>> = (blocks.saturating_sub(KEPT)..blocks)
            .flat_map(|b| (0..WRITERS).map(move |w| snapshot_key(b, w)))
            .collect();
        assert_eq!(keys, want);
        for block in blocks.saturating_sub(KEPT)..blocks {
            for w in 0..WRITERS {
                let mut c = snaps.snapshot_cursor().unwrap();
                assert!(c.lower_bound(&snapshot_key(block, w)).unwrap());
                assert_eq!(
                    contents(c.subtree_cursor().unwrap().unwrap()),
                    expected(w, block),
                    "block {block} writer {w}"
                );
            }
        }
    }
    let stats = db.release_stats().unwrap();
    println!(
        "{blocks} blocks x {WRITERS} roots: readers checked {checked} snapshots; release: queued {}, posted {}, \
         destroyed {} inline / {} by the release thread",
        stats.queued, stats.posted, stats.destroyed_inline, stats.destroyed_background
    );
    // every holder gone: the writers' roots, then the snapshots: nothing is left
    for w in 0..WRITERS {
        ws.set_root(w, &big::Tree::default()).unwrap();
    }
    assert!(
        settled_objects(&db) > 0,
        "the snapshots still hold the last blocks"
    );
    ws.set_root(SNAPSHOTS, &big::Tree::default()).unwrap();
    assert_eq!(settled_objects(&db), 0);
}

#[test]
fn copies_of_a_shared_tree_made_and_dropped_on_many_threads_cost_one_reference() {
    let temp = Scratch::new("handoff-copies");
    let db = open(&temp, OpenMode::CreateOnly);
    let ws = db.start_write_session().unwrap();
    {
        let mut tx = ws.start_transaction(0).unwrap();
        for i in 0..5000 {
            tx.upsert(format!("key{i:05}").as_bytes(), &[i as u8; 40])
                .unwrap();
        }
        tx.commit().unwrap();
    }
    let with_tree = settled_objects(&db);
    let shared = ws.get_root(0).unwrap().share();
    // the root gives the tree up: the handles are its only holders
    ws.set_root(0, &big::Tree::default()).unwrap();
    assert_eq!(settled_objects(&db), with_tree, "held by the handles");
    let threads: Vec<_> = (0..8u64)
        .map(|n| {
            let (db, shared) = (db.clone(), shared.clone());
            std::thread::spawn(move || {
                let mut rng = Rng::new(n);
                let rs = db.start_read_session().unwrap();
                let ws = db.start_write_session().unwrap();
                let mut held = vec![shared];
                for _ in 0..2000 {
                    match rng.below(5) {
                        0 | 1 => held.push(held[rng.below(held.len() as u64) as usize].clone()),
                        2 if held.len() > 1 => {
                            held.swap_remove(rng.below(held.len() as u64) as usize);
                        }
                        3 => {
                            // read through a copy
                            let mut c = rs.borrow_cursor(&held[0]).unwrap();
                            assert!(c.lower_bound(b"key02500").unwrap());
                            assert_eq!(c.key(), b"key02500");
                        }
                        _ => {
                            // a session's own tree from a copy, and back
                            let own = ws.adopt(&held[0]);
                            assert!(own.get(b"key00000").unwrap().is_some());
                            held.push(own.share());
                        }
                    }
                }
                held.len()
            })
        })
        .collect();
    let copies: usize = threads.into_iter().map(|t| t.join().unwrap()).sum();
    assert!(copies > 0);
    // all thread copies are gone; the first handle still holds everything
    assert_eq!(
        settled_objects(&db),
        with_tree,
        "one handle left: still all of it"
    );
    assert_eq!(db.pending_releases().unwrap(), 0);
    drop(shared);
    assert_eq!(settled_objects(&db), 0, "the last copy gone: nothing left");
    let _ = Duration::ZERO;
}
