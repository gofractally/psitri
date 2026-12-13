//! Reference counts and the limits of a store.
//!
//! * `nothing_is_left_when_everything_is_removed`: after a workload that inserts
//!   keys of every kind, holds snapshots across later writes, removes everything
//!   and gives the snapshots back, the store holds no object at all; and at no
//!   point before that is an object freed that a snapshot still reaches.
//! * `a_full_store_refuses_writes_and_nothing_else`: with a small
//!   `max_database_size`, a write is refused with the storage-full error before
//!   anything changed; reads go on, removes succeed, commits succeed, and the
//!   store is one the C++ verifies.
mod common;
use common::shapes::{be32, continue_store, Store};
use common::*;
use sal_art_ref::{default_config, Database, Error, OpenMode, OpenOptions, ABOVE_EVERY_KEY};

#[test]
fn nothing_is_left_when_everything_is_removed() {
    let scratch = Scratch::new("refcounts");
    let dir = scratch.path();
    let mut r = Rng::new(99);
    let mut e = Expected {
        shape: "refcounts".into(),
        seed: 99,
        ..Default::default()
    };
    let mut st = Store::create(&dir.join("db"));
    // several roots, values of every storage class, a subtree, typed values
    for round in 0..3 {
        for root in [0u32, 7, 1023] {
            e.roots.entry(root).or_default();
        }
        continue_store(&mut st, &mut e, &mut r);
        if round == 1 {
            st.reopen();
        }
    }
    st.session(|ws| {
        let m = e.roots.get_mut(&7).unwrap();
        let mut tx = ws.start_transaction(7).unwrap();
        for i in 0..20_000u32 {
            tx.upsert(&be32(i), &be32(i)).unwrap();
            m.insert(be32(i), Val::Bytes(be32(i)));
        }
        tx.upsert_typed(b"typed", 7, b"token").unwrap();
        m.insert(b"typed".to_vec(), Val::Typed(7, b"token".to_vec()));
        let mut sub = Model::new();
        tx.create_subtree(b"sub", |s| {
            for i in 0..3000u32 {
                s.upsert(&be32(i * 3), &[9u8; 40])?;
                sub.insert(be32(i * 3), Val::Bytes(vec![9u8; 40]));
            }
            Ok(())
        })
        .unwrap();
        m.insert(b"sub".to_vec(), Val::Sub(1));
        tx.commit().unwrap();
        e.trees.insert(1, sub);
    });
    check_database("refcounts: filled", st.db(), &e);
    let filled = e.clone();
    let roots: Vec<u32> = e.roots.keys().copied().collect();
    st.session(|ws| {
        let objects_filled = ws.total_allocated_objects();
        assert!(objects_filled > 500, "{objects_filled}");
        // a snapshot of every root, then everything is removed and committed
        let snaps: Vec<_> = roots
            .iter()
            .map(|&root| (root, ws.get_root(root).unwrap()))
            .collect();
        for (i, &root) in roots.iter().enumerate() {
            let mut tx = ws.start_transaction(root).unwrap();
            let m = e.roots.get_mut(&root).unwrap();
            if i % 2 == 0 {
                let n = tx.remove_range_counted(b"", ABOVE_EVERY_KEY).unwrap();
                assert_eq!(n as usize, m.len());
            } else {
                // key by key, in a scattered order
                let mut keys: Vec<Vec<u8>> = m.keys().cloned().collect();
                for j in (1..keys.len()).rev() {
                    keys.swap(j, r.below(j as u64 + 1) as usize);
                }
                for k in keys {
                    assert!(tx.remove(&k).unwrap());
                }
            }
            m.clear();
            assert!(tx.tree().is_null(), "an emptied tree has no root node");
            tx.commit().unwrap();
        }
        // the roots are empty; the snapshots still read everything, so nothing
        // they reach was freed
        for (root, snap) in &snaps {
            assert!(ws.tree(*root).unwrap().is_null());
            check_tree(
                &format!("snapshot of root {root} after everything was removed"),
                ws.snapshot_tree(snap).unwrap(),
                &filled.roots[root],
                &filled,
            );
        }
        assert_eq!(ws.total_allocated_objects(), objects_filled);
        // the snapshots go: now nothing is left
        for (_, snap) in snaps {
            ws.release_snapshot(snap).unwrap();
        }
        // (what the writer left to the release thread is applied first)
        assert!(ws
            .allocator()
            .wait_for_releases(std::time::Duration::from_secs(60)));
        assert_eq!(
            ws.total_allocated_objects(),
            0,
            "objects are left after every key was removed and every snapshot released"
        );
        assert_eq!(ws.allocator_session().rr_used(), 0);
    });
    st.close();
    // the C++ agrees: no object allocated, none reachable, every root empty
    e.trees.clear();
    add_absent(&mut e, &mut r);
    write_expected(&dir.join("expected.txt"), &e);
    match generator() {
        Some(gen) => assert_eq!(cpp_verify(&gen, dir, "emptied store"), 0),
        None => skipped("the C++ check of the emptied store"),
    }
}

#[test]
fn a_full_store_refuses_writes_and_nothing_else() {
    const SEGMENT: i64 = 32 << 20;
    let scratch = Scratch::new("full");
    let dir = scratch.path();
    let mut cfg = default_config();
    cfg.max_database_size = 8 * SEGMENT;
    cfg.min_free_disk_space = 0;
    let mut r = Rng::new(5);
    let mut e = Expected {
        shape: "full".into(),
        seed: 5,
        ..Default::default()
    };
    let m = e.roots.entry(0).or_default();
    // Without the compactor, so that the store's size at each step is exact: what
    // the compactor gives back is shown at the end.
    let no_compactor = OpenOptions {
        compactor: false,
        ..Default::default()
    };
    let db = Database::open_with_options(dir.join("db"), OpenMode::CreateNew, cfg, no_compactor)
        .unwrap();
    {
        let mut ws = db.start_write_session().unwrap();
        // fill it: megabyte values, a commit every few; when one is refused,
        // smaller ones, until those are refused too
        let mut written = 0u64;
        let mut refused_at = String::new();
        let mut small = false;
        let mut tx = ws.start_transaction(0).unwrap();
        loop {
            let k = r.bytes(12);
            let len = if small {
                60_000
            } else {
                900_000 + r.below(300_000) as usize
            };
            let v = r.bytes(len);
            match tx.upsert(&k, &v) {
                Ok(()) => {
                    written += v.len() as u64;
                    m.insert(k, Val::Bytes(v));
                }
                Err(Error::StorageFull(full)) => {
                    if small {
                        break;
                    }
                    // the C++ fields: the configured size is the bound in force
                    assert_eq!(full.which, sal::StorageBound::ConfiguredSize);
                    assert_eq!(full.limit_bytes, 8 * SEGMENT as u64);
                    assert!(full.size_bytes <= full.limit_bytes, "{full:?}");
                    assert_eq!(full.os_error, 0);
                    refused_at = full.what;
                    small = true;
                }
                Err(other) => panic!("a full store answered with {other}"),
            }
            assert!(written < 8 * SEGMENT as u64, "the limit was never enforced");
            if m.len() % 16 == 0 {
                tx.commit().unwrap();
                tx = ws.start_transaction(0).unwrap();
            }
        }
        eprintln!(
            "refused after {} MiB in {} values: {refused_at}",
            written >> 20,
            m.len()
        );
        // the reserve is four segments of eight: about half was writable
        assert!(
            written > 2 * SEGMENT as u64 && written < 5 * SEGMENT as u64,
            "{written}"
        );
        // the refusal came before anything changed: the transaction is usable and
        // reads what it read before
        assert!(!tx.must_abort());
        for (k, v) in m.iter().take(5) {
            let Val::Bytes(v) = v else { unreachable!() };
            assert!(tx.get(k).unwrap().as_deref() == Some(v.as_slice()));
        }
        // refused again, whatever needs as much room or more, existing key or new
        // (a write is admitted against what it announces: its value and the
        // budget of a path copy; a smaller one may still fit the segment)
        let first = m.keys().next().unwrap().clone();
        for (k, len) in [
            (first.clone(), 60_000usize),
            (r.bytes(9), 70_000),
            (r.bytes(9), 2_000_000),
        ] {
            assert!(matches!(
                tx.upsert(&k, &vec![1u8; len]),
                Err(Error::StorageFull { .. })
            ));
        }
        assert!(!tx.must_abort());
        // commits go on
        tx.commit().unwrap();
        let size_when_full = ws.allocator().storage().size_bytes;
        assert!(size_when_full <= 8 * SEGMENT as u64);
        // reads go on
        check_tree("full store", ws.tree(0).unwrap(), m, &Expected::default());
        // Use up what the active segment has left for ordinary writes: one-byte
        // updates and a commit each (a commit's sync header runs to the next
        // page), until even those are refused.
        let small_key = m.keys().next().unwrap().clone();
        let mut spins = 0;
        loop {
            let mut tx = ws.start_transaction(0).unwrap();
            match tx.upsert(&small_key, &[spins as u8]) {
                Ok(()) => {
                    m.insert(small_key.clone(), Val::Bytes(vec![spins as u8]));
                    tx.commit().unwrap();
                }
                Err(Error::StorageFull { .. }) => {
                    tx.commit().unwrap();
                    break;
                }
                Err(other) => panic!("{other}"),
            }
            spins += 1;
            assert!(spins < 10_000, "one-byte writes were never refused");
        }
        ws.start_transaction(0).unwrap().commit().unwrap();
        assert_eq!(ws.allocator().storage().size_bytes, size_when_full);
        // removes succeed: half of the keys one by one, a range, across commits.
        // The first needs a segment and gets one out of the reserve...
        let keys: Vec<Vec<u8>> = m.keys().cloned().collect();
        let mut tx = ws.start_transaction(0).unwrap();
        assert!(tx.remove(&keys[0]).unwrap());
        m.remove(&keys[0]);
        tx.commit().unwrap();
        assert_eq!(
            ws.allocator().storage().size_bytes,
            size_when_full + SEGMENT as u64,
            "a remove in a full store takes a segment of the reserve"
        );
        // ...which ordinary writes do not get into, empty as it is
        let mut tx = ws.start_transaction(0).unwrap();
        assert!(matches!(
            tx.upsert(b"x", b"y"),
            Err(Error::StorageFull { .. })
        ));
        for (i, k) in keys.iter().enumerate().take(keys.len() / 2).skip(1) {
            assert!(tx.remove(k).unwrap());
            m.remove(k);
            if i % 10 == 9 {
                tx.commit().unwrap();
                tx = ws.start_transaction(0).unwrap();
            }
        }
        let lower = keys[keys.len() / 2].clone();
        let upper = keys[keys.len() * 3 / 4].clone();
        let n = tx.remove_range_counted(&lower, &upper).unwrap();
        assert_eq!(n as usize, keys.len() * 3 / 4 - keys.len() / 2);
        m.retain(|k, _| !(k >= &lower && k < &upper));
        tx.commit().unwrap();
        check_tree(
            "full store, after removes",
            ws.tree(0).unwrap(),
            m,
            &Expected::default(),
        );
        // Without the compactor the space the removes freed stays where it is:
        // the store did not grow past its limit, and writes are still refused.
        assert!(ws.allocator().storage().size_bytes <= 8 * SEGMENT as u64);
        let mut tx = ws.start_transaction(0).unwrap();
        assert!(matches!(
            tx.upsert(b"more", &vec![0u8; 20_000_000]),
            Err(Error::StorageFull { .. })
        ));
        tx.abort().unwrap();
        ws.finish().unwrap();
    }
    db.close().unwrap();
    // reopened with the same limit: reads go on, writes are still refused
    {
        let db =
            Database::open_with_options(dir.join("db"), OpenMode::OpenExisting, cfg, no_compactor)
                .unwrap();
        check_database("full store, reopened", &db, &e);
        let mut ws = db.start_write_session().unwrap();
        let mut tx = ws.start_transaction(0).unwrap();
        assert!(matches!(
            tx.upsert(b"more", &vec![0u8; 20_000_000]),
            Err(Error::StorageFull { .. })
        ));
        tx.abort().unwrap();
        ws.finish().unwrap();
        db.close().unwrap();
    }
    // With the compactor the space the removes freed comes back: the same store,
    // under the same limit, takes the write it refused. (The compactor thread
    // does this by itself on a store that cannot grow; here it is called, so
    // that the test does not depend on when the thread gets to it.)
    {
        let db =
            Database::open_with_options(dir.join("db"), OpenMode::OpenExisting, cfg, no_compactor)
                .unwrap();
        let before = db.allocator().storage();
        let stats = db.compact_now(64 * 1024).unwrap();
        let after = db.allocator().storage();
        eprintln!(
            "full store compacted: {stats:?}; free segments {} -> {}",
            before.free_segments, after.free_segments
        );
        assert!(
            after.free_segments > before.free_segments + 1,
            "{before:?} {after:?}"
        );
        check_database("full store, compacted", &db, &e);
        let mut ws = db.start_write_session().unwrap();
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"reclaimed", &vec![3u8; 20_000_000]).unwrap();
        tx.commit().unwrap();
        ws.finish().unwrap();
        assert!(db.allocator().storage().size_bytes <= 8 * SEGMENT as u64);
        db.close().unwrap();
        e.roots
            .get_mut(&0)
            .unwrap()
            .insert(b"reclaimed".to_vec(), Val::Bytes(vec![3u8; 20_000_000]));
    }
    // the store is one the C++ accepts
    let mut r2 = Rng::new(6);
    add_absent(&mut e, &mut r2);
    write_expected(&dir.join("expected.txt"), &e);
    let Some(gen) = generator() else {
        skipped("the C++ check of the full store");
        return;
    };
    cpp_verify(&gen, dir, "full store");
    // and with the limit raised the Rust writes again
    let mut cfg = default_config();
    cfg.min_free_disk_space = 0;
    let db = Database::open_with(dir.join("db"), OpenMode::OpenExisting, cfg).unwrap();
    {
        let mut ws = db.start_write_session().unwrap();
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"more", &vec![7u8; 5_000_000]).unwrap();
        tx.commit().unwrap();
        ws.finish().unwrap();
    }
    db.close().unwrap();
    e.roots
        .get_mut(&0)
        .unwrap()
        .insert(b"more".to_vec(), Val::Bytes(vec![7u8; 5_000_000]));
    add_absent(&mut e, &mut r2);
    write_expected(&dir.join("expected.txt"), &e);
    cpp_verify(&gen, dir, "full store, limit raised");
}
