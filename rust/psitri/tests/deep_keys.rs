//! Keys that branch at every byte: `a^i b` for every `i < n`, and `a^n`.
//! A structure that keeps one level per byte of key has `n` levels for
//! these. The changes of a transaction, a tree, and a tree read through
//! changes are held to a `BTreeMap` for n = 128, 129 and 1,024 (the longest
//! key): put, put again, a removal of the deepest key and of others, point
//! reads, searches, and a walk both ways.
mod common;
use common::*;

use psitri::adb::{KvCursor, MergeableCursor};
use psitri::prelude::*;
use psitri::{big, DeltaStore, MergedCursor, OpenMode, SyncMode};
use std::collections::BTreeMap;
use std::fmt::Debug;

fn keys(n: usize) -> Vec<Vec<u8>> {
    let mut keys: Vec<Vec<u8>> = (0..n)
        .map(|i| {
            let mut key = vec![b'a'; i];
            key.push(b'b');
            key
        })
        .collect();
    keys.push(vec![b'a'; n]);
    keys
}

fn deepest(n: usize) -> Vec<u8> {
    vec![b'a'; n]
}

/// Everything a cursor shows, against the model: both walks, a point read
/// and both searches at every key and beside it.
fn same<C>(make: &dyn Fn() -> C, model: &Model, all: &[Vec<u8>], what: &str)
where
    C: MergeableCursor,
    C::Error: Debug,
{
    require_same_scan(make(), model);
    let mut cursor = make();
    let mut back = Vec::new();
    let mut more = cursor.seek_last().unwrap();
    while more {
        back.push(cursor.key().to_vec());
        more = cursor.prev().unwrap();
    }
    let want: Vec<Vec<u8>> = model.keys().rev().cloned().collect();
    assert_eq!(back.len(), want.len(), "{what}: the walk backwards");
    assert!(back == want, "{what}: the walk backwards");
    for key in all {
        let mut cursor = make();
        assert_eq!(cursor.get(key).unwrap().as_ref(), model.get(key), "{what}: get");
        let at_or_after = model.range::<Vec<u8>, _>(key..).next().map(|(k, _)| k.clone());
        let mut cursor = make();
        let found = cursor.lower_bound(key).unwrap();
        assert_eq!(found.then(|| cursor.key().to_vec()), at_or_after, "{what}: lower_bound");
        let at_or_before = model.range::<Vec<u8>, _>(..=key).next_back().map(|(k, _)| k.clone());
        let mut cursor = make();
        let found = cursor.upper_bound(key).unwrap();
        assert_eq!(found.then(|| cursor.key().to_vec()), at_or_before, "{what}: upper_bound");
    }
}

fn value(key: &[u8], round: u8) -> Vec<u8> {
    vec![round, key.len() as u8, (key.len() >> 8) as u8]
}

/// The changes alone: put, put again, removals (tombstones), in a store
/// with marks taken on the way.
fn changes(n: usize) {
    let all = keys(n);
    let nothing = Model::new();
    let empty = || common_empty(&nothing);
    let mut store = DeltaStore::new();
    let mut shown: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let show = |store: &DeltaStore, shown: &Model, what: &str| {
        let view = store.freeze();
        same(&|| MergedCursor::new(view.clone(), empty()), shown, &all, what);
    };
    for key in &all {
        store.put(key, &value(key, 1)).unwrap();
        shown.insert(key.clone(), value(key, 1));
    }
    show(&store, &shown, "put");
    let mark = store.save();
    for key in &all {
        store.put(key, &value(key, 2)).unwrap();
        shown.insert(key.clone(), value(key, 2));
    }
    show(&store, &shown, "put again");
    // the deepest key, then every third
    store.erase(&deepest(n));
    shown.remove(&deepest(n));
    show(&store, &shown, "the deepest removed");
    store.put(&deepest(n), b"back").unwrap();
    shown.insert(deepest(n), b"back".to_vec());
    for key in all.iter().step_by(3) {
        store.erase(key);
        shown.remove(key);
    }
    show(&store, &shown, "every third removed");
    store.restore(&mark);
    let first: Model = all.iter().map(|k| (k.clone(), value(k, 1))).collect();
    show(&store, &first, "back at the mark");
}

fn common_empty(model: &Model) -> psitri::EmptyCursor {
    assert!(model.is_empty());
    psitri::EmptyCursor
}

/// A tree, and the tree read through changes that remove and replace.
fn tree(n: usize) {
    let all = keys(n);
    let temp = Scratch::new("deep-keys");
    let mut cfg = big::Config::default();
    cfg.set_sync_mode(SyncMode::None);
    let db = big::Database::open(temp.path(), OpenMode::CreateOnly, &cfg).unwrap();
    let ws = db.start_write_session().unwrap();
    let mut tree = ws.create_temporary_tree().unwrap();
    let mut model = Model::new();
    for round in [1, 2] {
        let mut edit = ws.start_write_transaction(tree).unwrap();
        for key in &all {
            edit.upsert(key, &value(key, round)).unwrap();
            model.insert(key.clone(), value(key, round));
        }
        tree = edit.get_tree().unwrap();
        same(&|| tree.snapshot_cursor().unwrap(), &model, &all, "the tree");
    }
    // through changes: the deepest key removed, others removed and replaced
    let mut store = DeltaStore::new();
    let mut shown = model.clone();
    store.erase(&deepest(n));
    shown.remove(&deepest(n));
    let view = store.freeze();
    same(&|| MergedCursor::new(view.clone(), tree.snapshot_cursor().unwrap()), &shown, &all, "the deepest removed in the changes");
    for (i, key) in all.iter().enumerate() {
        match i % 4 {
            0 => {
                store.erase(key);
                shown.remove(key);
            }
            1 => {
                store.put(key, b"changed").unwrap();
                shown.insert(key.clone(), b"changed".to_vec());
            }
            _ => {}
        }
    }
    let view = store.freeze();
    same(&|| MergedCursor::new(view.clone(), tree.snapshot_cursor().unwrap()), &shown, &all, "the tree through changes");
    // and in the tree itself
    let mut edit = ws.start_write_transaction(tree).unwrap();
    assert!(edit.remove(&deepest(n)).unwrap() >= 0);
    model.remove(&deepest(n));
    for key in all.iter().step_by(3) {
        edit.remove(key).unwrap();
        model.remove(key);
    }
    let tree = edit.get_tree().unwrap();
    same(&|| tree.snapshot_cursor().unwrap(), &model, &all, "the tree after removals");
}

#[test]
fn keys_that_branch_at_every_byte_in_the_changes() {
    for n in [128, 129, 1024] {
        changes(n);
    }
}

#[test]
fn keys_that_branch_at_every_byte_in_a_tree_and_through_changes() {
    for n in [128, 129, 1024] {
        tree(n);
    }
}
