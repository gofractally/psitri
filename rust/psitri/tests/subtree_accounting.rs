//! The C++ engine's tests of transactions, savepoints, subtrees and their
//! reference accounting, case for case, against the Rust engine:
//!
//! * `libraries/sal_art_ref/test/radix_engine_tests.cpp`: "transactions,
//!   savepoints, multi-root", "many subtrees across tier transitions (no
//!   double-free)", "tree_handle open/create subtree, nested, multi-root",
//!   "first-class subtree values";
//! * `libraries/sal_art_ref/test/review_fixes_tests.cpp`: "aborting a
//!   savepoint undoes writes through subtrees opened before it", "a shared
//!   subtree outlives the write session it was taken through", "a subtree
//!   whose attach is refused is not leaked";
//! * `tests/api/large_engine_crash.cpp`: "aborting a savepoint after set_root
//!   restores the subtrees that were open".
//!
//! Where the C++ asserts on `object_count()` (nothing leaked, something
//! freed), so does this, with `Database::object_count`, after waiting for the
//! release thread as the C++ does (`wait_for_compactor`).
mod common;
use common::*;

use psitri::big::AnyValue;
use psitri::{big, BigEngine, OpenMode, SyncMode};
use std::collections::BTreeMap;

fn open(temp: &Scratch) -> big::Database {
    big::Database::open(
        temp.path(),
        OpenMode::CreateOnly,
        &<BigEngine as TestEngine>::config(SyncMode::None),
    )
    .unwrap()
}
fn get(tree: &big::Tree, key: &[u8]) -> Option<Vec<u8>> {
    tree.get(key).unwrap()
}
fn subtree(tree: &big::Tree, key: &[u8]) -> Option<big::Tree> {
    match tree.get_any(key).unwrap() {
        Some(AnyValue::Subtree(t)) => Some(t),
        _ => None,
    }
}
fn count_keys(tree: &big::Tree) -> usize {
    let mut c = tree.snapshot_cursor().unwrap();
    let mut n = 0;
    let mut more = c.seek_begin().unwrap();
    while more {
        n += 1;
        more = c.next().unwrap();
    }
    n
}
/// A detached tree of `n` keys `k0..` with value `v`.
fn built(ws: &big::WriteSession, n: usize) -> big::Tree {
    let mut edit = ws
        .start_write_transaction(ws.create_temporary_tree().unwrap())
        .unwrap();
    for i in 0..n {
        edit.upsert(format!("k{i}").as_bytes(), b"v").unwrap();
    }
    edit.get_tree().unwrap()
}

#[test]
fn transactions_savepoints_multi_root() {
    let temp = Scratch::new("acct-txn");
    let db = open(&temp);
    let ws = db.start_write_session().unwrap();
    let root = |i: u32| ws.get_root(i).unwrap();

    // commit publishes; abort discards
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"a", b"1").unwrap();
        tx.upsert(b"b", b"2").unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(get(&root(0), b"a").as_deref(), Some(b"1".as_slice()));
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"c", b"3").unwrap();
        tx.abort().unwrap();
    }
    assert!(get(&root(0), b"c").is_none());
    assert_eq!(count_keys(&root(0)), 2);
    {
        let mut tx = ws.start_transaction(0).unwrap(); // dropped: aborted
        tx.upsert(b"d", b"4").unwrap();
    }
    assert!(get(&root(0), b"d").is_none());

    // savepoint: abort of the frame rolls back to it; the outer commit keeps the rest
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"e", b"5").unwrap();
        {
            let mut f = tx.sub_transaction().unwrap();
            f.upsert(b"f", b"6").unwrap();
            f.abort().unwrap();
        }
        {
            let mut f = tx.sub_transaction().unwrap();
            f.upsert(b"g", b"7").unwrap();
            f.commit().unwrap();
        }
        tx.commit().unwrap();
    }
    assert_eq!(get(&root(0), b"e").as_deref(), Some(b"5".as_slice()));
    assert!(get(&root(0), b"f").is_none());
    assert_eq!(get(&root(0), b"g").as_deref(), Some(b"7".as_slice()));

    // multi-root: roots are independent; an untouched root is empty
    assert_eq!(count_keys(&root(5)), 0);
    {
        let mut tx = ws.start_transaction(5).unwrap();
        tx.upsert(b"only-in-5", b"x").unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(
        get(&root(5), b"only-in-5").as_deref(),
        Some(b"x".as_slice())
    );
    assert!(get(&root(0), b"only-in-5").is_none());
    assert!(get(&root(5), b"a").is_none());

    // a subtree stored by a transaction, read back through the published root
    {
        let mut edit = ws
            .start_write_transaction(ws.create_temporary_tree().unwrap())
            .unwrap();
        edit.upsert(b"one", b"1").unwrap();
        edit.upsert(b"two", b"2").unwrap();
        let sub = edit.get_tree().unwrap();
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert_subtree(b"kids", &sub).unwrap();
        tx.commit().unwrap();
    }
    {
        let kids = subtree(&root(0), b"kids").expect("a subtree");
        assert_eq!(count_keys(&kids), 2);
        assert_eq!(get(&kids, b"two").as_deref(), Some(b"2".as_slice()));
    }

    // abort discards a stored subtree with no leak
    let before = settled_objects(&db);
    {
        let sub = built(&ws, 200);
        let mut tx = ws.start_transaction(2).unwrap();
        tx.upsert_subtree(b"tree", &sub).unwrap();
        drop(sub); // (the C++ moves it in: the record holds the only reference)
        tx.abort().unwrap(); // must release the whole subtree
    }
    assert_eq!(count_keys(&root(2)), 0);
    assert_eq!(
        settled_objects(&db),
        before,
        "the aborted subtree is fully released"
    );
}

#[test]
fn many_subtrees_across_tier_transitions_no_double_free() {
    let temp = Scratch::new("acct-scale");
    let db = open(&temp);
    let ws = db.start_write_session().unwrap();
    let mut oracle: BTreeMap<Vec<u8>, u32> = BTreeMap::new();
    let mut rng = Rng::new(5);
    // many keys that share prefixes: the root goes through its tiers, prefix
    // splits and collisions while it holds subtree records
    let mut tx = ws.start_transaction(0).unwrap();
    for i in 0..1500u32 {
        let len = 1 + rng.below(9);
        let k: Vec<u8> = (0..len).map(|_| b'a' + rng.below(4) as u8).collect();
        if oracle.contains_key(&k) {
            continue;
        }
        let mut edit = ws
            .start_write_transaction(ws.create_temporary_tree().unwrap())
            .unwrap();
        edit.upsert(b"v", i.to_string().as_bytes()).unwrap();
        tx.upsert_subtree(&k, &edit.get_tree().unwrap()).unwrap();
        oracle.insert(k, i);
    }
    tx.commit().unwrap();
    let root = ws.get_root(0).unwrap();
    for (k, i) in &oracle {
        let sub = subtree(&root, k).unwrap_or_else(|| panic!("{k:?} is a subtree"));
        assert_eq!(get(&sub, b"v").as_deref(), Some(i.to_string().as_bytes()));
    }
    assert_eq!(count_keys(&root), oracle.len());
    // and all of it given up: nothing is left, nothing freed twice
    drop(root);
    let mut tx = ws.start_transaction(0).unwrap();
    drop(tx.primary().set_root(big::Tree::default()).unwrap());
    tx.commit().unwrap();
    assert_eq!(settled_objects(&db), 0);
}

#[test]
fn tree_handle_open_create_subtree_nested_multi_root() {
    let temp = Scratch::new("acct-handle");
    let db = open(&temp);
    let ws = db.start_write_session().unwrap();
    let root = |i: u32| ws.get_root(i).unwrap();
    {
        let mut tx = ws.start_transaction(0).unwrap();
        let mut s = tx.create_subtree(b"child").unwrap();
        s.upsert(b"a", b"1").unwrap();
        s.upsert(b"b", b"2").unwrap();
        tx.upsert(b"data", b"root").unwrap();
        tx.commit().unwrap();
    }
    {
        let mut tx = ws.start_transaction(0).unwrap();
        let mut s = tx.open_subtree(b"child").unwrap();
        assert_eq!(s.get(b"a").unwrap().as_deref(), Some(b"1".as_slice()));
        s.upsert(b"c", b"3").unwrap();
        s.remove(b"a").unwrap();
        tx.commit().unwrap();
    }
    {
        let sh = subtree(&root(0), b"child").expect("a subtree");
        assert_eq!(count_keys(&sh), 2); // b, c
        assert_eq!(get(&sh, b"c").as_deref(), Some(b"3".as_slice()));
        assert!(get(&sh, b"a").is_none());
        assert_eq!(get(&root(0), b"data").as_deref(), Some(b"root".as_slice()));
    }
    {
        // the same key twice: the same handle
        let mut tx = ws.start_transaction(0).unwrap();
        tx.open_subtree(b"child")
            .unwrap()
            .upsert(b"x", b"mod")
            .unwrap();
        assert_eq!(
            tx.open_subtree(b"child")
                .unwrap()
                .get(b"x")
                .unwrap()
                .as_deref(),
            Some(b"mod".as_slice())
        );
        tx.commit().unwrap();
    }
    assert_eq!(
        get(&subtree(&root(0), b"child").unwrap(), b"x").as_deref(),
        Some(b"mod".as_slice())
    );
    {
        // nested: an inner one created within a created outer one
        let mut tx = ws.start_transaction(0).unwrap();
        let mut outer = tx.create_subtree(b"outer").unwrap();
        outer.upsert(b"od", b"hi").unwrap();
        outer
            .create_subtree(b"inner")
            .unwrap()
            .upsert(b"deep", b"v")
            .unwrap();
        tx.commit().unwrap();
    }
    {
        let outer = subtree(&root(0), b"outer").expect("a subtree");
        assert_eq!(get(&outer, b"od").as_deref(), Some(b"hi".as_slice()));
        let inner = subtree(&outer, b"inner").expect("a subtree");
        assert_eq!(get(&inner, b"deep").as_deref(), Some(b"v".as_slice()));
    }
    {
        // several subtrees in one transaction
        let mut tx = ws.start_transaction(0).unwrap();
        tx.create_subtree(b"m1")
            .unwrap()
            .upsert(b"p", b"10")
            .unwrap();
        tx.create_subtree(b"m2")
            .unwrap()
            .upsert(b"q", b"20")
            .unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(
        get(&subtree(&root(0), b"m1").unwrap(), b"p").as_deref(),
        Some(b"10".as_slice())
    );
    assert_eq!(
        get(&subtree(&root(0), b"m2").unwrap(), b"q").as_deref(),
        Some(b"20".as_slice())
    );
    {
        // multi-root: a subtree in root 5, apart from root 0
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"in0", b"x").unwrap();
        let mut r5 = tx.open_root(5).unwrap();
        r5.upsert(b"top", b"5data").unwrap();
        r5.create_subtree(b"nested")
            .unwrap()
            .upsert(b"ik", b"iv")
            .unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(get(&root(5), b"top").as_deref(), Some(b"5data".as_slice()));
    assert_eq!(
        get(&subtree(&root(5), b"nested").unwrap(), b"ik").as_deref(),
        Some(b"iv".as_slice())
    );
    assert_eq!(get(&root(0), b"in0").as_deref(), Some(b"x".as_slice()));
    assert!(get(&root(5), b"in0").is_none());
}

#[test]
fn first_class_subtree_values() {
    let temp = Scratch::new("acct-values");
    let db = open(&temp);
    let ws = db.start_write_session().unwrap();
    let commit = |f: &mut dyn FnMut(&mut big::Transaction)| {
        let mut tx = ws.start_transaction(0).unwrap();
        f(&mut tx);
        tx.commit().unwrap();
    };
    let subkeys: BTreeMap<&[u8], &[u8]> = BTreeMap::from([
        (b"one".as_slice(), b"1".as_slice()),
        (b"three", b"3"),
        (b"two", b"2"),
    ]);
    commit(&mut |tx| {
        for (k, v) in [
            (b"alpha".as_slice(), b"A"),
            (b"beta", b"B"),
            (b"zeta", b"Z"),
        ] {
            tx.upsert(k, v).unwrap();
        }
        let mut edit = ws
            .start_write_transaction(ws.create_temporary_tree().unwrap())
            .unwrap();
        for (k, v) in &subkeys {
            edit.upsert(k, v).unwrap();
        }
        tx.upsert_subtree(b"mid", &edit.get_tree().unwrap())
            .unwrap();
    });
    // (1) "mid" is a subtree, not a byte value; byte keys are not subtrees
    let root = ws.get_root(0).unwrap();
    assert_eq!(get(&root, b"alpha").as_deref(), Some(b"A".as_slice()));
    assert!(
        get(&root, b"mid").is_none(),
        "a subtree is not a byte value"
    );
    assert!(subtree(&root, b"mid").is_some());
    assert!(subtree(&root, b"alpha").is_none());
    assert_eq!(count_keys(&subtree(&root, b"mid").unwrap()), 3);
    // (2) the parent in key order: "mid" shows as a subtree, the others as bytes
    {
        let mut c = root.snapshot_cursor().unwrap();
        let mut order = Vec::new();
        let mut more = c.seek_begin().unwrap();
        while more {
            order.push(c.key().to_vec());
            assert_eq!(c.is_subtree().unwrap(), c.key() == b"mid");
            more = c.next().unwrap();
        }
        assert_eq!(
            order,
            vec![
                b"alpha".to_vec(),
                b"beta".to_vec(),
                b"mid".to_vec(),
                b"zeta".to_vec()
            ]
        );
    }
    // (3) descend through the cursor and read the subtree: its keys
    {
        let mut c = root.snapshot_cursor().unwrap();
        assert!(c.lower_bound(b"mid").unwrap() && c.key() == b"mid");
        let mut sc = c.subtree_cursor().unwrap().expect("a subtree");
        let mut got = BTreeMap::new();
        let mut more = sc.seek_begin().unwrap();
        while more {
            got.insert(sc.key().to_vec(), sc.value().unwrap().unwrap());
            more = sc.next().unwrap();
        }
        let want: BTreeMap<Vec<u8>, Vec<u8>> = subkeys
            .iter()
            .map(|(k, v)| (k.to_vec(), v.to_vec()))
            .collect();
        assert_eq!(got, want);
    }
    drop(root);
    // (4) the subtree overwritten by a byte value: the old subtree is freed
    let before = settled_objects(&db);
    commit(&mut |tx| tx.upsert(b"mid", b"now-bytes").unwrap());
    let root = ws.get_root(0).unwrap();
    assert!(subtree(&root, b"mid").is_none());
    assert_eq!(get(&root, b"mid").as_deref(), Some(b"now-bytes".as_slice()));
    drop(root);
    assert!(
        settled_objects(&db) < before,
        "the subtree's root and leaves are released"
    );
    // (5) a byte key made a subtree, then removed: that frees the subtree too
    commit(&mut |tx| {
        let mut edit = ws
            .start_write_transaction(ws.create_temporary_tree().unwrap())
            .unwrap();
        edit.upsert(b"x", b"9").unwrap();
        tx.upsert_subtree(b"alpha", &edit.get_tree().unwrap())
            .unwrap();
    });
    assert!(subtree(&ws.get_root(0).unwrap(), b"alpha").is_some());
    let before = settled_objects(&db);
    commit(&mut |tx| assert_eq!(tx.remove(b"alpha").unwrap(), 0));
    let root = ws.get_root(0).unwrap();
    assert!(subtree(&root, b"alpha").is_none() && get(&root, b"alpha").is_none());
    drop(root);
    assert!(
        settled_objects(&db) < before,
        "removing the key freed the subtree"
    );
}

#[test]
fn aborting_a_savepoint_undoes_writes_through_subtrees_opened_before_it() {
    let temp = Scratch::new("acct-frame-subtree");
    let db = open(&temp);
    let ws = db.start_write_session().unwrap();
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.create_subtree(b"sub")
            .unwrap()
            .upsert(b"before", b"1")
            .unwrap();
        tx.commit().unwrap();
    }
    let mut tx = ws.start_transaction(0).unwrap();
    {
        let mut sub = tx.open_subtree(b"sub").unwrap();
        sub.upsert(b"in-tx", b"2").unwrap();
        sub.create_subtree(b"nested")
            .unwrap()
            .upsert(b"n1", b"3")
            .unwrap();
    }
    {
        let mut sp = tx.sub_transaction().unwrap();
        {
            let mut sub = sp.open_subtree(b"sub").unwrap(); // the handle opened before
            sub.upsert(b"in-frame", b"4").unwrap();
            sub.open_subtree(b"nested")
                .unwrap()
                .upsert(b"n2", b"5")
                .unwrap(); // and one below it
            sub.create_subtree(b"made-in-frame")
                .unwrap()
                .upsert(b"x", b"6")
                .unwrap();
        }
        sp.upsert(b"top-in-frame", b"7").unwrap();
        sp.abort().unwrap();
    }
    {
        let mut sub = tx.open_subtree(b"sub").unwrap();
        assert_eq!(sub.get(b"in-tx").unwrap().as_deref(), Some(b"2".as_slice()));
        assert!(sub.get(b"in-frame").unwrap().is_none());
        let nested = sub.open_subtree(b"nested").unwrap();
        assert_eq!(nested.get(b"n1").unwrap().as_deref(), Some(b"3".as_slice()));
        assert!(nested.get(b"n2").unwrap().is_none());
    }
    assert!(tx.get(b"top-in-frame").unwrap().is_none());
    {
        let mut sp = tx.sub_transaction().unwrap();
        sp.open_subtree(b"sub")
            .unwrap()
            .upsert(b"kept-by-commit", b"8")
            .unwrap();
        sp.commit().unwrap();
    }
    tx.commit().unwrap();
    let committed = subtree(&ws.get_root(0).unwrap(), b"sub").expect("a subtree");
    assert_eq!(count_keys(&committed), 4); // before, in-tx, nested, kept-by-commit
    assert_eq!(
        get(&committed, b"kept-by-commit").as_deref(),
        Some(b"8".as_slice())
    );
    assert!(get(&committed, b"in-frame").is_none());
    assert_eq!(count_keys(&subtree(&committed, b"nested").unwrap()), 1);
}

#[test]
fn a_shared_subtree_outlives_the_write_session_it_was_taken_through() {
    let temp = Scratch::new("acct-shared");
    let db = open(&temp);
    let held = {
        let ws = db.start_write_session().unwrap();
        {
            let mut tx = ws.start_transaction(0).unwrap();
            tx.create_subtree(b"sub")
                .unwrap()
                .upsert(b"inside", b"v")
                .unwrap();
            tx.commit().unwrap();
        }
        let root = ws.get_root(0).unwrap();
        let mut c = root.snapshot_cursor().unwrap();
        assert!(c.lower_bound(b"sub").unwrap());
        assert!(c.is_subtree().unwrap());
        c.subtree().unwrap().expect("a subtree").share()
    }; // the write session is gone
    let copy = held.clone();
    let rs = db.start_read_session().unwrap();
    let mut c = rs.borrow_cursor(&copy).unwrap();
    assert!(c.seek_begin().unwrap());
    assert_eq!(c.key(), b"inside");
    drop(held);
    drop(copy);
}

#[test]
fn a_subtree_whose_attach_is_refused_is_not_leaked() {
    let temp = Scratch::new("acct-attach-leak");
    let db = open(&temp);
    let ws = db.start_write_session().unwrap();
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"base", b"v").unwrap();
        tx.commit().unwrap();
    }
    let baseline = settled_objects(&db);
    let too_long = vec![b'k'; 2000];
    let big_tree = |ws: &big::WriteSession| {
        let mut edit = ws
            .start_write_transaction(ws.create_temporary_tree().unwrap())
            .unwrap();
        for i in 0..500 {
            edit.upsert(format!("key{i}").as_bytes(), &[b'v'; 300])
                .unwrap();
        }
        edit.get_tree().unwrap()
    };
    {
        // a detached tree attached under a key that is refused
        let tree = big_tree(&ws);
        let mut tx = ws.start_transaction(0).unwrap();
        assert!(tx.upsert_subtree(&too_long, &tree).is_err());
        tx.abort().unwrap();
    }
    assert_eq!(settled_objects(&db), baseline);
    {
        // an opened child that cannot be written back at commit
        let mut tx = ws.start_transaction(0).unwrap();
        let mut child = tx.create_subtree(&too_long).unwrap();
        for i in 0..500 {
            child
                .upsert(format!("key{i}").as_bytes(), &[b'v'; 300])
                .unwrap();
        }
        assert!(tx.commit().is_err());
    }
    assert_eq!(settled_objects(&db), baseline);
    // and a plain write afterwards is a plain write
    let mut tx = ws.start_transaction(0).unwrap();
    tx.upsert(b"after", b"bytes").unwrap();
    tx.commit().unwrap();
    assert_eq!(
        get(&ws.get_root(0).unwrap(), b"after").as_deref(),
        Some(b"bytes".as_slice())
    );
}

#[test]
fn aborting_a_savepoint_after_set_root_restores_the_subtrees_that_were_open() {
    let temp = Scratch::new("acct-set-root");
    let db = open(&temp);
    let ws = db.start_write_session().unwrap();
    let small = |salt: u8| {
        let mut edit = ws
            .start_write_transaction(ws.create_temporary_tree().unwrap())
            .unwrap();
        for i in 0..20u8 {
            edit.upsert(&[b'k', i], &[salt, i]).unwrap();
        }
        edit.get_tree().unwrap()
    };
    let rows = |tree: &big::Tree| {
        let mut c = tree.snapshot_cursor().unwrap();
        let mut out = Vec::new();
        let mut more = c.seek_begin().unwrap();
        while more {
            out.push((c.key().to_vec(), c.value().unwrap()));
            more = c.next().unwrap();
        }
        out
    };
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert_subtree(b"a", &small(1)).unwrap();
        tx.upsert_subtree(b"b", &small(2)).unwrap();
        tx.commit().unwrap();
    }
    let b_before = rows(&subtree(&ws.get_root(0).unwrap(), b"b").unwrap());
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.open_subtree(b"a")
            .unwrap()
            .upsert(b"edit", b"of a")
            .unwrap();
        {
            let mut frame = tx.sub_transaction().unwrap();
            // closes the handle on "a"
            drop(frame.primary().set_root(ws.get_root(0).unwrap()).unwrap());
            frame
                .open_subtree(b"b")
                .unwrap()
                .upsert(b"edit", b"of b, thrown away")
                .unwrap();
            frame.abort().unwrap();
        }
        tx.commit().unwrap();
    }
    let root = ws.get_root(0).unwrap();
    assert_eq!(
        rows(&subtree(&root, b"b").unwrap()),
        b_before,
        "subtree 'b' is what it was"
    );
    assert_eq!(
        get(&subtree(&root, b"a").unwrap(), b"edit").as_deref(),
        Some(b"of a".as_slice()),
        "the edit of 'a' made before the savepoint is kept"
    );
}

#[test]
fn frames_and_editors_given_up_leak_nothing() {
    // (not a C++ case: the accounting of the paths this port added, by the
    // C++ method: the count after is the count before)
    let temp = Scratch::new("acct-frames");
    let db = open(&temp);
    let ws = db.start_write_session().unwrap();
    {
        let mut tx = ws.start_transaction(0).unwrap();
        for i in 0..300 {
            tx.upsert(format!("row{i}").as_bytes(), &[7; 40]).unwrap();
        }
        let mut sub = tx.create_subtree(b"sub").unwrap();
        for i in 0..300 {
            sub.upsert(format!("s{i}").as_bytes(), &[9; 40]).unwrap();
        }
        tx.commit().unwrap();
    }
    let baseline = settled_objects(&db);
    let mut rng = Rng::new(99);
    for round in 0..40 {
        let mut tx = ws.start_transaction(0).unwrap();
        // frames nested four deep, all given up one way or another
        fn churn(tx: &mut big::Transaction, rng: &mut Rng, depth: u32) {
            let mut frame = tx.sub_transaction().unwrap();
            for _ in 0..20 {
                let k = format!("row{}", rng.below(600));
                if rng.below(3) == 0 {
                    frame.remove(k.as_bytes()).unwrap();
                } else {
                    frame
                        .upsert(k.as_bytes(), &[rng.below(250) as u8; 60])
                        .unwrap();
                }
                let s = format!("s{}", rng.below(600));
                let mut sub = frame.open_subtree(b"sub").unwrap();
                sub.upsert(s.as_bytes(), &[1; 3000]).unwrap(); // (a value outside the page)
                sub.create_subtree(b"deeper")
                    .unwrap()
                    .upsert(s.as_bytes(), b"x")
                    .unwrap();
            }
            if depth > 0 {
                churn(&mut frame, rng, depth - 1);
            }
            match rng.below(3) {
                0 => frame.abort().unwrap(),
                1 => drop(frame),
                _ => frame.commit().unwrap(), // kept in a transaction that is itself given up
            }
        }
        churn(&mut tx, &mut rng, 4);
        if round % 2 == 0 {
            tx.abort().unwrap();
        } else {
            drop(tx);
        }
        assert_eq!(settled_objects(&db), baseline, "round {round}");
    }
    // and everything given up leaves nothing at all
    let mut tx = ws.start_transaction(0).unwrap();
    drop(tx.primary().set_root(big::Tree::default()).unwrap());
    tx.commit().unwrap();
    assert_eq!(settled_objects(&db), 0);
}

#[test]
fn references_that_code_never_gives_back_are_given_back_once() {
    // (not a C++ case: the owned reference's own guarantee: savepoints whose
    // frames are forgotten are given up when their session ends: once, not
    // twice and not never)
    let temp = Scratch::new("acct-forgotten");
    let db = open(&temp);
    {
        let ws = db.start_write_session().unwrap();
        let mut tx = ws.start_transaction(0).unwrap();
        for i in 0..2000 {
            tx.upsert(format!("row{i}").as_bytes(), &[3; 60]).unwrap();
        }
        tx.commit().unwrap();
    }
    let baseline = settled_objects(&db);
    for round in 0..10 {
        let ws = db.start_write_session().unwrap();
        {
            let mut tx = ws.start_transaction(0).unwrap();
            let mut frame = tx.sub_transaction().unwrap();
            for i in 0..500 {
                frame
                    .upsert(format!("row{}", i * 3 + round).as_bytes(), &[9; 3000])
                    .unwrap();
                frame
                    .open_subtree(b"sub")
                    .unwrap()
                    .upsert(&[i as u8], b"x")
                    .unwrap();
            }
            let mut inner = frame.sub_transaction().unwrap();
            inner.upsert(b"inner", b"1").unwrap();
            // never ended: their destructors do not run
            std::mem::forget(inner);
            std::mem::forget(frame);
            // (The transaction itself is ended: dropped in the first five
            // rounds, committed in the rest. A transaction handle that is
            // forgotten keeps its session alive, as any forgotten handle of
            // a shared object does: not something a reference type can undo.)
            if round >= 5 {
                tx.commit().unwrap();
            }
        }
        // the session ends with two savepoints still in it
        drop(ws);
        if round < 5 {
            // nothing was committed: the store holds what it held
            assert_eq!(settled_objects(&db), baseline, "round {round}");
        }
    }
    // (A committed round leaves a tree of another shape, so its count is not
    // the baseline's. What says nothing is held back is that giving the
    // root up leaves nothing at all.)
    {
        let ws = db.start_write_session().unwrap();
        let mut tx = ws.start_transaction(0).unwrap();
        assert_eq!(tx.get(b"inner").unwrap().as_deref(), Some(b"1".as_slice()));
        drop(tx.primary().set_root(big::Tree::default()).unwrap());
        tx.commit().unwrap();
    }
    assert_eq!(settled_objects(&db), 0);
    // the root is free and reads as before
    let ws = db.start_write_session().unwrap();
    let mut tx = ws.start_transaction(0).unwrap();
    tx.upsert(b"after", b"1").unwrap();
    tx.commit().unwrap();
}
