//! The first steps of the writer, checked by the C++: an empty store, and a store
//! with a few thousand keys.
mod common;
use common::*;
use sal_art_ref::{default_config, Database, OpenMode, SyncType};

#[test]
fn an_empty_store_and_a_small_one_are_accepted_by_the_cpp() {
    let Some(gen) = generator() else {
        skipped("writer_smoke");
        return;
    };
    // (a) create, close, reopen, close: nothing in it
    let scratch = Scratch::new("smoke-empty");
    let dir = scratch.path();
    let mut e = Expected {
        shape: "rust-empty".into(),
        seed: 0,
        ..Default::default()
    };
    Database::open(dir.join("db"), OpenMode::CreateNew)
        .unwrap()
        .close()
        .unwrap();
    {
        let db = Database::open(dir.join("db"), OpenMode::OpenExisting).unwrap();
        check_database("empty, reopened", &db, &e);
        db.close().unwrap();
    }
    write_expected(&dir.join("expected.txt"), &e);
    assert_eq!(cpp_verify(&gen, dir, "empty store"), 0);

    // (b) keys in pages and routers
    let scratch = Scratch::new("smoke-small");
    let dir = scratch.path();
    let mut r = Rng::new(7);
    e.shape = "rust-small".into();
    {
        let mut db = Database::open(dir.join("db"), OpenMode::CreateNew).unwrap();
        let mut ws = db.start_write_session().unwrap();
        let m = e.roots.entry(0).or_default();
        for round in 0..3 {
            let mut tx = ws.start_transaction(0).unwrap();
            for _ in 0..4000 {
                let klen = 1 + r.below(24) as usize;
                let k = r.bytes(klen);
                let vlen = r.below(60) as usize;
                let v = r.bytes(vlen);
                tx.upsert(&k, &v).unwrap();
                m.insert(k, Val::Bytes(v));
            }
            if round == 1 {
                tx.abort().unwrap();
                // (the model must forget the aborted round: rebuild it from the store)
                let tree = ws.tree(0).unwrap();
                let mut c = tree.cursor();
                let mut kept = Model::new();
                let mut more = c.seek_begin().unwrap();
                while more {
                    kept.insert(c.key().to_vec(), m[c.key()].clone());
                    more = c.next().unwrap();
                }
                // values of keys an aborted round overwrote are not known any more:
                // start the model again from what the store reads
                let mut c = tree.cursor();
                let mut more = c.seek_begin().unwrap();
                while more {
                    let v = c.value().unwrap().unwrap().into_owned();
                    kept.insert(c.key().to_vec(), Val::Bytes(v));
                    more = c.next().unwrap();
                }
                *m = kept;
            } else {
                tx.commit().unwrap();
            }
        }
        ws.finish().unwrap();
        check_database("small, before close", &db, &e);
        db.close().unwrap();
    }
    add_absent(&mut e, &mut r);
    write_expected(&dir.join("expected.txt"), &e);
    let objects = cpp_verify(&gen, dir, "small store");
    assert!(objects > 10, "{objects}");
    // the C++ recovery rewrote the control blocks: the Rust reads the same
    let db = Database::open_read_only(dir.join("db")).unwrap();
    check_database("small, after the C++ verified it", &db, &e);
}

/// `sync_mode` fsync: every commit protects, `msync`s and `fsync`s what it wrote;
/// what was synced is never written again (a page changed after a commit moves).
/// The C++ then recovers the store as after a power loss: from the sync headers
/// and the root information in them alone.
#[test]
fn a_durable_store_survives_the_cpp_power_loss_recovery() {
    let Some(gen) = generator() else {
        skipped("writer_smoke (fsync)");
        return;
    };
    for sync in [SyncType::Fsync, SyncType::MsyncSync, SyncType::None] {
        let scratch = Scratch::new(&format!("smoke-sync-{}", sync as i32));
        let dir = scratch.path();
        let mut cfg = default_config();
        cfg.sync_mode = sync as i32;
        let mut r = Rng::new(31 + sync as u64);
        let mut e = Expected {
            shape: "rust-durable".into(),
            seed: sync as u64,
            ..Default::default()
        };
        for session in 0..3 {
            let mut db = Database::open_with(dir.join("db"), OpenMode::CreateOrOpen, cfg).unwrap();
            let mut ws = db.start_write_session().unwrap();
            for commit in 0..12 {
                let root = [0u32, 3, 900][commit % 3];
                let m = e.roots.entry(root).or_default();
                let mut tx = ws.start_transaction(root).unwrap();
                for i in 0..400 {
                    let klen = 1 + r.below(20) as usize;
                    let k = r.bytes(klen);
                    let vlen = match i {
                        7 => 300_000,
                        8 if commit == 5 => 34 * 1024 * 1024,
                        _ => r.below(200) as usize,
                    };
                    let v = r.bytes(vlen);
                    tx.upsert(&k, &v).unwrap();
                    m.insert(k, Val::Bytes(v));
                }
                // updates and removes of what earlier commits wrote (synced pages)
                let keys: Vec<Vec<u8>> = m.keys().step_by(7).cloned().collect();
                for (i, k) in keys.iter().enumerate() {
                    if i % 2 == 0 {
                        assert!(tx.remove(k).unwrap());
                        m.remove(k);
                    } else {
                        tx.upsert(k, b"again").unwrap();
                        m.insert(k.clone(), Val::Bytes(b"again".to_vec()));
                    }
                }
                tx.commit().unwrap();
                if commit == 6 {
                    // an aborted transaction between commits leaves nothing
                    let mut tx = ws.start_transaction(root).unwrap();
                    tx.upsert(b"aborted", b"never").unwrap();
                    tx.abort().unwrap();
                }
            }
            ws.finish().unwrap();
            check_database(&format!("{sync:?} session {session}"), &db, &e);
            db.close().unwrap();
        }
        add_absent(&mut e, &mut r);
        write_expected(&dir.join("expected.txt"), &e);
        cpp_verify_power_loss(&gen, dir, &format!("{sync:?}: power-loss recovery"));
        cpp_verify(&gen, dir, &format!("{sync:?}: full_verify after it"));
        let db = Database::open_read_only(dir.join("db")).unwrap();
        check_database(&format!("{sync:?}: after both recoveries"), &db, &e);
    }
}

/// A new `header` file is, byte for byte, what the C++ constructor of
/// `mapped_memory::allocator_state` leaves (`psitri_interop_gen --fresh-header`),
/// apart from the stamp (which the C++ stores after constructing), the default
/// configuration (which every opener replaces with its own) and the time of
/// construction.
#[test]
fn a_new_header_is_what_the_cpp_constructs() {
    let Some(gen) = generator() else {
        skipped("writer_smoke (fresh header)");
        return;
    };
    let scratch = Scratch::new("fresh-header");
    let out = run_generator(&gen, &["--fresh-header"], scratch.path(), "fresh header");
    let mut lines = out.lines();
    let size: usize = lines
        .next()
        .and_then(|l| l.strip_prefix("size "))
        .unwrap()
        .parse()
        .unwrap();
    let mut cpp = vec![0u8; size];
    for line in lines {
        let (at, bytes) = line.split_once(' ').unwrap();
        let at: usize = at.parse().unwrap();
        let bytes = unhex(bytes);
        cpp[at..at + bytes.len()].copy_from_slice(&bytes);
    }
    let mut rust = sal::allocator::fresh_header_image();
    assert_eq!(rust.len(), size, "sizeof(allocator_state)");
    let masked = [
        (0usize, 16usize), // magic and layout: stored by the opener, after construction
        (24, 64),          // runtime_config
        (
            sal::mapped_memory::allocator_state::cache_difficulty::LAST_UPDATE,
            8,
        ),
    ];
    for (at, len) in masked {
        cpp[at..at + len].fill(0);
        rust[at..at + len].fill(0);
    }
    if let Some(at) = (0..size).find(|&i| cpp[i] != rust[i]) {
        panic!(
            "a new header differs from the C++'s at byte {at}: {:02x?} against {:02x?}",
            &rust[at..(at + 16).min(size)],
            &cpp[at..(at + 16).min(size)]
        );
    }
}
