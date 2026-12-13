//! Readers beside a writer, in one process, on other threads; with and without
//! the compactor.
//!
//! One writer thread applies random transactions to root 0 (upserts with values
//! of every storage class, removes, range removes; some transactions aborted)
//! and keeps a model of what is committed. After each commit it publishes, for
//! that commit's number, the checksum of every key and value of the model.
//!
//! N reader threads each loop: take a snapshot of the root together with the
//! number of the commit that published it, scan the snapshot from the first key
//! to the last, and compare what they read (count, key order, checksum of all
//! keys and values, and a point read of every 16th key) with what the writer
//! published for that commit. A reader keeps some snapshots for a while and
//! reads them again after the writer has committed many more (and, in the second
//! test, after the compactor has moved what they are made of), then releases
//! them, on its own thread.
//!
//! At the end every snapshot and session is released, the writer removes every
//! key, and the store must hold no object. The store is then closed and, when
//! the C++ generator is there, verified by it.
//!
//! Bounds: `PSITRI_STRESS_SECS` (default 60) of wall time in all, divided among
//! the seeds (`PSITRI_STRESS_SEEDS`, default `1,2,3`) and the two tests;
//! `PSITRI_STRESS_OPS` writer operations per seed at most (default 3,000,000);
//! `PSITRI_STRESS_READERS` reader threads (default 6). Every loop also stops at a
//! hard deadline (three times its share of the time plus a minute), where the
//! test fails instead of hanging.
mod common;
use common::*;
use sal_art_ref::{Database, OpenMode, OpenOptions, ABOVE_EVERY_KEY};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

/// The checksum of one entry. The checksum of a tree is the wrapping sum over
/// its entries, so that the writer keeps it up to date as it writes.
fn entry_sum(key: &[u8], value: &[u8]) -> u64 {
    let mut h = fnv1a(key) ^ 0x9E37_79B9_7F4A_7C15;
    h = h.rotate_left(23).wrapping_mul(0x1000_0000_01B3) ^ fnv1a(value);
    h ^ (key.len() as u64) << 32 ^ value.len() as u64
}

/// What the writer publishes for a commit: (entries, checksum).
type Published = Mutex<HashMap<u64, (u64, u64)>>;

struct Model {
    map: BTreeMap<Vec<u8>, Vec<u8>>,
    sum: u64,
}
impl Model {
    fn set(
        &mut self,
        key: &[u8],
        value: Option<Vec<u8>>,
        undo: &mut Vec<(Vec<u8>, Option<Vec<u8>>)>,
    ) {
        let old = match value {
            Some(v) => {
                self.sum = self.sum.wrapping_add(entry_sum(key, &v));
                self.map.insert(key.to_vec(), v)
            }
            None => self.map.remove(key),
        };
        if let Some(o) = &old {
            self.sum = self.sum.wrapping_sub(entry_sum(key, o));
        }
        undo.push((key.to_vec(), old));
    }
    fn roll_back(&mut self, undo: Vec<(Vec<u8>, Option<Vec<u8>>)>) {
        for (key, old) in undo.into_iter().rev() {
            if let Some(cur) = self.map.remove(&key) {
                self.sum = self.sum.wrapping_sub(entry_sum(&key, &cur));
            }
            if let Some(o) = old {
                self.sum = self.sum.wrapping_add(entry_sum(&key, &o));
                self.map.insert(key, o);
            }
        }
    }
}

fn random_key(r: &mut Rng) -> Vec<u8> {
    match r.below(10) {
        // counters: dense routers, pages that are rewritten again and again
        0..=5 => (r.below(40_000) as u32).to_be_bytes().to_vec(),
        // text under shared prefixes of some length
        6..=8 => {
            let mut k = format!("account/{:03}/", r.below(50)).into_bytes();
            let n = 1 + r.below(24) as usize;
            k.extend_from_slice(&r.text(n, 6));
            k
        }
        // long keys: records with their key outside the page
        _ => {
            let mut k = vec![b'L'; 180 + r.below(300) as usize];
            k.extend_from_slice(&(r.below(400) as u32).to_be_bytes());
            k
        }
    }
}
fn random_value(r: &mut Rng) -> Vec<u8> {
    let n = match r.below(200) {
        0 => 40_000 + r.below(200_000), // an allocation of its own, large
        1..=8 => 300 + r.below(3_000),  // a record of its own
        _ => r.below(120),              // in the page
    };
    r.bytes(n as usize)
}

struct Outcome {
    commits: u64,
    aborts: u64,
    ops: u64,
    reads: u64,
    entries_read: u64,
    reread: u64,
    segments_at_end: u64,
    max_segments: u64,
}

fn run(seed: u64, compactor: bool, secs: u64, max_ops: u64, readers: u64) -> Outcome {
    let what = format!(
        "seed {seed}, {} the compactor",
        if compactor { "with" } else { "without" }
    );
    let scratch = Scratch::new(&format!("concurrent-{seed}-{}", compactor as u8));
    let dir = scratch.path().join("db");
    let options = OpenOptions {
        compactor,
        ..Default::default()
    };
    let db = Database::open_with_options(
        &dir,
        OpenMode::CreateNew,
        sal_art_ref::default_config(),
        options,
    )
    .unwrap();
    let started = Instant::now();
    let run_for = Duration::from_secs(secs);
    let hard_deadline = started + run_for * 3 + Duration::from_secs(60);
    let stop = AtomicBool::new(false);
    let failed = AtomicBool::new(false);
    let published: Published = Mutex::new(HashMap::from([(0, (0, 0))]));
    let latest = AtomicU64::new(0);
    let reads = AtomicU64::new(0);
    let entries_read = AtomicU64::new(0);
    let reread = AtomicU64::new(0);
    let max_segments = AtomicU64::new(0);

    // Reads one snapshot in full and compares it with what was published for
    // its commit. Panics (failing the test) on any difference.
    let verify = |tree: sal_art_ref::Tree<'_>, version: u64, who: &str| -> u64 {
        let expected = {
            // the writer publishes right after its commit returns: a reader can
            // be here first
            let wait_until = Instant::now() + Duration::from_secs(20);
            loop {
                if let Some(e) = published.lock().unwrap().get(&version).copied() {
                    break e;
                }
                assert!(
                    Instant::now() < wait_until,
                    "{what}: {who}: nothing was published for commit {version}"
                );
                std::thread::yield_now();
            }
        };
        let (mut count, mut sum) = (0u64, 0u64);
        let mut c = tree.cursor();
        let mut more = c
            .seek_begin()
            .unwrap_or_else(|e| panic!("{what}: {who}: seek: {e}"));
        let mut prev: Option<Vec<u8>> = None;
        while more {
            let key = c.key();
            let value = c
                .value()
                .unwrap_or_else(|e| panic!("{what}: {who}: value of {}: {e}", hex(key)))
                .unwrap_or_else(|| panic!("{what}: {who}: {} has no value", hex(key)));
            if let Some(p) = &prev {
                assert!(p.as_slice() < key, "{what}: {who}: keys out of order");
            }
            if count % 16 == 0 {
                let got = tree
                    .get(key)
                    .unwrap_or_else(|e| panic!("{what}: {who}: get {}: {e}", hex(key)));
                assert_eq!(
                    got.as_deref(),
                    Some(&*value),
                    "{what}: {who}: get and scan differ at {}",
                    hex(key)
                );
            }
            sum = sum.wrapping_add(entry_sum(key, &value));
            count += 1;
            prev = Some(key.to_vec());
            more = c
                .next()
                .unwrap_or_else(|e| panic!("{what}: {who}: next: {e}"));
        }
        assert_eq!(
            (count, sum),
            expected,
            "{what}: {who}: the snapshot of commit {version} is not what was committed \
             (entries, checksum)"
        );
        count
    };

    let model = std::thread::scope(|scope| {
        // a panic on any thread stops the others
        struct StopOnPanic<'a>(&'a AtomicBool, &'a AtomicBool);
        impl Drop for StopOnPanic<'_> {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    self.1.store(true, Ordering::Relaxed);
                    self.0.store(true, Ordering::Relaxed);
                }
            }
        }
        let mut handles = Vec::new();
        for reader in 0..readers {
            let (db, stop, failed, latest, reads, entries_read, reread, verify) = (
                &db,
                &stop,
                &failed,
                &latest,
                &reads,
                &entries_read,
                &reread,
                &verify,
            );
            let what = &what;
            handles.push(scope.spawn(move || {
                let _guard = StopOnPanic(stop, failed);
                let who = format!("reader {reader}");
                let mut r = Rng::new(seed * 1000 + reader + 1);
                let mut session = db.start_read_session();
                // snapshots kept to be read again later: (snapshot, commit)
                let mut kept = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    assert!(
                        Instant::now() < hard_deadline,
                        "{what}: {who}: hard deadline"
                    );
                    let (snapshot, version) = session.snapshot_versioned(0).unwrap();
                    assert!(
                        version <= latest.load(Ordering::Relaxed) + 1,
                        "{what}: {who}: a snapshot of a commit that has not happened"
                    );
                    let n = verify(session.snapshot_tree(&snapshot).unwrap(), version, &who);
                    reads.fetch_add(1, Ordering::Relaxed);
                    entries_read.fetch_add(n, Ordering::Relaxed);
                    if r.below(4) == 0 && kept.len() < 6 {
                        kept.push((snapshot, version));
                    } else {
                        session.release_snapshot(snapshot).unwrap();
                    }
                    // read an old snapshot again, now that the writer (and the
                    // compactor) have gone on, and give it back
                    if !kept.is_empty() && r.below(3) == 0 {
                        let (snapshot, version) =
                            kept.swap_remove(r.below(kept.len() as u64) as usize);
                        verify(session.snapshot_tree(&snapshot).unwrap(), version, &who);
                        reread.fetch_add(1, Ordering::Relaxed);
                        session.release_snapshot(snapshot).unwrap();
                    }
                    if r.below(8) == 0 {
                        std::thread::sleep(Duration::from_micros(r.below(2_000)));
                    }
                }
                for (snapshot, version) in kept {
                    verify(session.snapshot_tree(&snapshot).unwrap(), version, &who);
                    session.release_snapshot(snapshot).unwrap();
                }
                session.finish().unwrap();
            }));
        }

        let writer = {
            let (db, stop, failed, latest, published, max_segments) =
                (&db, &stop, &failed, &latest, &published, &max_segments);
            let what = &what;
            scope.spawn(move || {
                let _guard = StopOnPanic(stop, failed);
                let mut r = Rng::new(seed);
                let mut model = Model {
                    map: BTreeMap::new(),
                    sum: 0,
                };
                let mut ws = db.start_write_session().unwrap();
                let (mut ops, mut commits, mut aborts) = (0u64, 0u64, 0u64);
                while !stop.load(Ordering::Relaxed) && ops < max_ops && started.elapsed() < run_for
                {
                    assert!(
                        Instant::now() < hard_deadline,
                        "{what}: writer: hard deadline"
                    );
                    let mut undo = Vec::new();
                    let mut tx = ws.start_transaction(0).unwrap();
                    for _ in 0..1 + r.below(120) {
                        ops += 1;
                        match r.below(100) {
                            0..=71 => {
                                let (k, v) = (random_key(&mut r), random_value(&mut r));
                                tx.upsert(&k, &v).unwrap();
                                model.set(&k, Some(v), &mut undo);
                            }
                            72..=98 => {
                                // mostly keys that are there
                                let k = if r.below(4) != 0 && !model.map.is_empty() {
                                    let probe = random_key(&mut r);
                                    model
                                        .map
                                        .range(probe..)
                                        .next()
                                        .or_else(|| model.map.iter().next())
                                        .map(|(k, _)| k.clone())
                                        .unwrap()
                                } else {
                                    random_key(&mut r)
                                };
                                let was = tx.remove(&k).unwrap();
                                assert_eq!(was, model.map.contains_key(&k), "{what}: remove");
                                if was {
                                    model.set(&k, None, &mut undo);
                                }
                            }
                            _ => {
                                // a range of counters, or everything from a key on
                                let lo = (r.below(40_000) as u32).to_be_bytes().to_vec();
                                let hi = if r.below(40) == 0 {
                                    ABOVE_EVERY_KEY.to_vec()
                                } else {
                                    (u32::from_be_bytes(lo[..4].try_into().unwrap())
                                        + r.below(80) as u32)
                                        .to_be_bytes()
                                        .to_vec()
                                };
                                let n = tx.remove_range_counted(&lo, &hi).unwrap();
                                let gone: Vec<Vec<u8>> = if hi == ABOVE_EVERY_KEY {
                                    model
                                        .map
                                        .range(lo.clone()..)
                                        .map(|(k, _)| k.clone())
                                        .collect()
                                } else {
                                    model
                                        .map
                                        .range(lo.clone()..hi.clone())
                                        .map(|(k, _)| k.clone())
                                        .collect()
                                };
                                assert_eq!(n, gone.len() as u64, "{what}: range remove count");
                                for k in gone {
                                    model.set(&k, None, &mut undo);
                                }
                            }
                        }
                    }
                    if r.below(10) == 0 {
                        tx.abort().unwrap();
                        model.roll_back(undo);
                        aborts += 1;
                    } else {
                        let version = tx.commit_versioned().unwrap();
                        published
                            .lock()
                            .unwrap()
                            .insert(version, (model.map.len() as u64, model.sum));
                        latest.store(version, Ordering::Relaxed);
                        commits += 1;
                    }
                    if commits % 64 == 0 {
                        max_segments.fetch_max(ws.allocator().segment_count(), Ordering::Relaxed);
                    }
                }
                stop.store(true, Ordering::Relaxed);
                ws.finish().unwrap();
                (model, ops, commits, aborts)
            })
        };
        let result = writer.join();
        stop.store(true, Ordering::Relaxed);
        for h in handles {
            let _ = h.join();
        }
        assert!(
            !failed.load(Ordering::Relaxed),
            "{what}: a thread failed (see its panic above)"
        );
        result.unwrap()
    });
    let (model, ops, commits, aborts) = model;
    assert_eq!(
        db.allocator().session_count(),
        // (the compactor's session and the release thread's)
        2 * u32::from(compactor),
        "{what}: sessions left"
    );

    // The store as it is now: read once more against the whole model, then by
    // the C++ after a close.
    let segments_at_end = db.allocator().segment_count();
    {
        let mut rs = db.start_read_session();
        let (snapshot, version) = rs.snapshot_versioned(0).unwrap();
        assert_eq!(version, latest.load(Ordering::Relaxed));
        {
            let tree = rs.snapshot_tree(&snapshot).unwrap();
            let mut c = tree.cursor();
            let mut more = c.seek_begin().unwrap();
            for (k, v) in &model.map {
                assert!(more, "{what}: the final tree ends before {}", hex(k));
                assert_eq!(c.key(), k.as_slice(), "{what}: final key");
                assert_eq!(
                    c.value().unwrap().as_deref(),
                    Some(v.as_slice()),
                    "{what}: final value"
                );
                more = c.next().unwrap();
            }
            assert!(!more, "{what}: the final tree holds more than the model");
        }
        rs.release_snapshot(snapshot).unwrap();
        rs.finish().unwrap();
    }
    db.close().unwrap();
    if let Some(gen) = generator() {
        let mut e = Expected {
            shape: "concurrent".into(),
            seed,
            ..Default::default()
        };
        e.roots.insert(
            0,
            model
                .map
                .iter()
                .map(|(k, v)| (k.clone(), Val::Bytes(v.clone())))
                .collect(),
        );
        write_expected(&scratch.path().join("expected.txt"), &e);
        cpp_verify(&gen, scratch.path(), &what);
    } else {
        skipped("the C++ verification of the concurrency test's stores");
    }

    // Everything removed and released: no object is left.
    let db = Database::open_with_options(
        &dir,
        OpenMode::OpenExisting,
        sal_art_ref::default_config(),
        options,
    )
    .unwrap();
    {
        let mut ws = db.start_write_session().unwrap();
        let mut tx = ws.start_transaction(0).unwrap();
        let n = tx.remove_range_counted(b"", ABOVE_EVERY_KEY).unwrap();
        assert_eq!(n, model.map.len() as u64, "{what}: keys removed at the end");
        tx.commit().unwrap();
        // (what the writer left to the release thread is applied first)
        assert!(
            db.wait_for_releases(std::time::Duration::from_secs(60)),
            "{what}: releases pending"
        );
        assert_eq!(
            ws.total_allocated_objects(),
            0,
            "{what}: objects left after everything was removed and released"
        );
        ws.finish().unwrap();
    }
    db.close().unwrap();
    if let Some(gen) = generator() {
        let e = Expected {
            shape: "concurrent".into(),
            seed,
            ..Default::default()
        };
        write_expected(&scratch.path().join("expected.txt"), &e);
        assert_eq!(
            cpp_verify(&gen, scratch.path(), &what),
            0,
            "{what}: objects by the C++"
        );
    }
    Outcome {
        commits,
        aborts,
        ops,
        reads: reads.load(Ordering::Relaxed),
        entries_read: entries_read.load(Ordering::Relaxed),
        reread: reread.load(Ordering::Relaxed),
        segments_at_end,
        max_segments: max_segments.load(Ordering::Relaxed),
    }
}

fn stress(compactor: bool) {
    let seeds: Vec<u64> = match std::env::var("PSITRI_STRESS_SEEDS") {
        Ok(s) => s.split(',').map(|x| x.trim().parse().unwrap()).collect(),
        Err(_) => vec![1, 2, 3],
    };
    // the time is shared by the two tests (which may run at the same moment)
    let secs = (env_u64("PSITRI_STRESS_SECS", 60) / 2 / seeds.len() as u64).max(1);
    let max_ops = env_u64("PSITRI_STRESS_OPS", 3_000_000);
    let readers = env_u64("PSITRI_STRESS_READERS", 6);
    for seed in seeds {
        let o = run(seed, compactor, secs, max_ops, readers);
        eprintln!(
            "concurrent seed {seed} compactor {compactor}: {secs} s, {} writer ops, {} commits, \
             {} aborts; {readers} readers took {} snapshots ({} entries read), read {} kept \
             snapshots again; segments: {} at the end, {} at most",
            o.ops,
            o.commits,
            o.aborts,
            o.reads,
            o.entries_read,
            o.reread,
            o.segments_at_end,
            o.max_segments
        );
        assert!(o.commits > 0 && o.reads > 0, "seed {seed}: nothing ran");
    }
}

#[test]
fn readers_beside_a_writer() {
    stress(false);
}

#[test]
fn readers_beside_a_writer_and_the_compactor() {
    stress(true);
}

/// Two writers on two roots, each with a reader of the other's root: sessions
/// allocate from the same store at once (segments, control blocks) and a root
/// has one writer at a time.
#[test]
fn two_writers_on_two_roots() {
    let scratch = Scratch::new("concurrent-two-writers");
    let dir = scratch.path().join("db");
    let db = Database::open(&dir, OpenMode::CreateNew).unwrap();
    let rounds = env_u64("PSITRI_TWO_WRITER_COMMITS", 300);
    let deadline = Instant::now() + Duration::from_secs(120);
    let models: Vec<BTreeMap<Vec<u8>, Vec<u8>>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..2u32)
            .map(|root| {
                let db = &db;
                scope.spawn(move || {
                    let mut r = Rng::new(77 + root as u64);
                    let mut m = BTreeMap::new();
                    let mut ws = db.start_write_session().unwrap();
                    let mut rs = db.start_read_session();
                    for _ in 0..rounds {
                        assert!(Instant::now() < deadline, "two writers: deadline");
                        let mut tx = ws.start_transaction(root).unwrap();
                        for _ in 0..40 {
                            let (k, v) = (random_key(&mut r), random_value(&mut r));
                            tx.upsert(&k, &v).unwrap();
                            m.insert(k, v);
                        }
                        tx.commit().unwrap();
                        // the other writer's root, whatever it is at this moment
                        let snap = rs.snapshot(1 - root).unwrap();
                        let mut c = rs.snapshot_tree(&snap).unwrap().cursor();
                        let mut more = c.seek_begin().unwrap();
                        let mut n = 0;
                        while more && n < 500 {
                            c.value().unwrap();
                            n += 1;
                            more = c.next().unwrap();
                        }
                        drop(c);
                        rs.release_snapshot(snap).unwrap();
                    }
                    // a root has one transaction at a time
                    let tx = ws.start_transaction(root).unwrap();
                    let mut other = db.start_write_session().unwrap();
                    assert!(other.start_transaction(root).is_err());
                    tx.abort().unwrap();
                    other.start_transaction(root).unwrap().abort().unwrap();
                    other.finish().unwrap();
                    ws.finish().unwrap();
                    rs.finish().unwrap();
                    m
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut e = Expected {
        shape: "two-writers".into(),
        seed: 0,
        ..Default::default()
    };
    for (root, m) in models.iter().enumerate() {
        e.roots.insert(
            root as u32,
            m.iter()
                .map(|(k, v)| (k.clone(), Val::Bytes(v.clone())))
                .collect(),
        );
    }
    check_database("two writers", &db, &e);
    db.close().unwrap();
    if let Some(gen) = generator() {
        write_expected(&scratch.path().join("expected.txt"), &e);
        cpp_verify(&gen, scratch.path(), "two writers");
    }
}

/// A second transaction on a root waits for the first, as in the C++
/// (`_write_mutex`), and starts from what the first published: four writers
/// take turns on one root, each reading a counter and writing one more; no
/// update is lost. `try_start_transaction` does not wait.
#[test]
fn a_second_writer_on_a_root_waits_for_the_first() {
    let scratch = Scratch::new("concurrent-waiting-writers");
    let dir = scratch.path().join("db");
    let db = Database::open(&dir, OpenMode::CreateNew).unwrap();
    let rounds = env_u64("PSITRI_TWO_WRITER_COMMITS", 300);
    let deadline = Instant::now() + Duration::from_secs(120);
    let busy_seen = std::sync::atomic::AtomicU64::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            let (db, busy_seen) = (&db, &busy_seen);
            scope.spawn(move || {
                let mut ws = db.start_write_session().unwrap();
                for round in 0..rounds {
                    assert!(Instant::now() < deadline, "waiting writers: deadline");
                    if round % 8 == 0 {
                        // without the wait: either the root, or "busy"
                        match ws.try_start_transaction(0).unwrap() {
                            Some(tx) => tx.abort().unwrap(),
                            None => {
                                busy_seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }
                    let mut tx = ws.start_transaction(0).unwrap();
                    let n = tx
                        .get(b"count")
                        .unwrap()
                        .map_or(0, |v| u64::from_le_bytes(v[..].try_into().unwrap()));
                    tx.upsert(b"count", &(n + 1).to_le_bytes()).unwrap();
                    tx.commit().unwrap();
                }
                ws.finish().unwrap();
            });
        }
    });
    let mut ws = db.start_write_session().unwrap();
    let tree = ws.tree(0).unwrap();
    let count = u64::from_le_bytes(tree.get(b"count").unwrap().unwrap()[..].try_into().unwrap());
    assert_eq!(count, 4 * rounds, "an update was lost");
    eprintln!(
        "4 writers x {rounds} commits on one root: none lost; try_start_transaction found the \
         root busy {} times",
        busy_seen.load(std::sync::atomic::Ordering::Relaxed)
    );
    ws.finish().unwrap();
    db.close().unwrap();
}
