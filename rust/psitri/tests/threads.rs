//! The public interface on several threads, shaped like the psibase node
//! (`psitriStorage.cpp`, `usePsitri.cpp`): what is `Send`, who waits for whom,
//! and a stress test in which every read is checked.
//!
//! * `the_handles_cross_threads_as_the_node_moves_them`: a database shared
//!   between threads, sessions made on one thread and used on another, a
//!   shared tree read by a thread that did not make it and dropped there.
//! * `a_second_writer_waits_for_the_first`: two, then four threads take turns
//!   on one root with `start_transaction`, each starting from what the last
//!   one published (a counter read, increased and written: no update lost);
//!   `try_start_transaction` refuses while the root is held; a thread that
//!   asks for a root it is writing gets an error, at once, for
//!   `start_transaction`, `open_root` and `set_root`.
//! * `writers_readers_and_the_compactor`: the stress test. Three write
//!   sessions on three threads and three roots, each written the way the node
//!   writes that root; reader threads, each with its own read session, read
//!   committed roots, shared trees handed over by the writers, the writers'
//!   pending changes through `MergedCursor`, and changes of their own in a
//!   `DeltaStore`; the compactor runs. Every read is held to what the writer
//!   recorded for that commit. Afterwards: the C++ verifies the store, and
//!   with everything removed nothing is left allocated.
//!
//! Bounds: every loop ends at an operation count or a deadline, whichever
//! comes first, and every thread is joined (scoped threads).
//!
//! ```sh
//! cargo test -p psitri --test threads -- --nocapture
//! PSITRI_STRESS_SECS=60 PSITRI_STRESS_SEEDS=1,2,3,4 PSITRI_STRESS_READERS=8 \
//!   cargo test -p psitri --release --test threads writers_readers -- --nocapture
//! #   PSITRI_STRESS_SECS: seconds per seed (6);  PSITRI_STRESS_OPS: commits per writer at most (4000)
//! ```
mod common;

use common::*;
use psitri::prelude::*;
use psitri::{big, DeltaStore, Error, MergedCursor, OpenMode, PooledDeltaStore, SyncMode, View};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{mpsc, Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

fn config(sync: SyncMode) -> big::Config {
    let mut cfg = big::Config::default();
    cfg.set_sync_mode(sync);
    cfg.max_pinned_cache_size_mb = 128;
    cfg
}
fn env_number(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

// ── what crosses threads ───────────────────────────────────────────────────────

#[test]
fn the_handles_cross_threads_as_the_node_moves_them() {
    let temp = Scratch::new("threads-handles");
    let db = big::Database::open(temp.path(), OpenMode::CreateOnly, &config(SyncMode::None)).unwrap();

    // A write session made here, used on another thread (the node's cache
    // root has a writer thread with a session of its own), and given back.
    let ws = db.start_write_session().unwrap();
    let (ws, shared) = std::thread::spawn(move || {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"made on", b"the writer thread").unwrap();
        tx.commit().unwrap();
        let shared = ws.share(ws.get_root(0).unwrap());
        (ws, shared)
    })
    .join()
    .unwrap();

    // The shared tree: copied here, read on two other threads at once, each
    // through a read session of its own; the last copy is dropped on a thread
    // that has no session at all.
    let before = settled_objects(&db);
    assert!(before > 0);
    std::thread::scope(|scope| {
        for _ in 0..2 {
            let (db, shared) = (db.clone(), shared.clone());
            scope.spawn(move || {
                let rs = db.start_read_session().unwrap();
                let mut c = rs.borrow_cursor(&shared).unwrap();
                assert!(c.seek_begin().unwrap());
                assert_eq!(c.key(), b"made on");
                assert_eq!(c.value().unwrap().as_deref(), Some(&b"the writer thread"[..]));
                // adopted: a tree of this thread's session
                let tree = rs.adopt(&shared).unwrap();
                assert_eq!(tree.get(b"made on").unwrap().as_deref(), Some(&b"the writer thread"[..]));
            });
        }
    });
    // The root is replaced; the shared tree is the only holder of the old one.
    let mut tx = ws.start_transaction(0).unwrap();
    tx.remove(b"made on").unwrap();
    tx.commit().unwrap();
    assert_eq!(settled_objects(&db), before);
    std::thread::spawn(move || drop(shared)).join().unwrap();
    assert_eq!(settled_objects(&db), 0);

    // A read session made here and used on another thread; a tree and a
    // cursor of one thread's session read on another (they take turns on the
    // session); an editor moved between threads.
    let mut tx = ws.start_transaction(1).unwrap();
    for i in 0..500u32 {
        tx.upsert(&i.to_be_bytes(), &[i as u8; 40]).unwrap();
    }
    tx.commit().unwrap();
    let rs = db.start_read_session().unwrap();
    let tree = ws.get_root(1).unwrap();
    let mut cursor = tree.snapshot_cursor().unwrap();
    let mut edit = ws.start_write_transaction(tree.clone()).unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            assert_eq!(contents(rs.create_cursor(1).unwrap()).len(), 500);
        });
        scope.spawn(|| {
            assert!(cursor.lower_bound(&250u32.to_be_bytes()).unwrap());
            let mut n = 1;
            while cursor.next().unwrap() {
                n += 1;
            }
            assert_eq!(n, 250);
        });
        scope.spawn(|| {
            edit.upsert(b"added on a third thread", b"x").unwrap();
        });
        for i in 0..500u32 {
            assert_eq!(tree.get(&i.to_be_bytes()).unwrap().as_deref(), Some(&[i as u8; 40][..]));
        }
    });
    let edited = edit.get_tree().unwrap();
    assert_eq!(contents(edited.snapshot_cursor().unwrap()).len(), 501);
    assert_eq!(contents(tree.snapshot_cursor().unwrap()).len(), 500);
    drop((edited, tree, cursor, rs, ws));
    db.close().unwrap();
    assert!(big::Database::closed_cleanly(temp.path()));
}

// ── a second writer on a root ──────────────────────────────────────────────────

fn counter(value: Option<Vec<u8>>) -> u64 {
    value.map_or(0, |v| u64::from_le_bytes(v.try_into().unwrap()))
}

#[test]
fn a_second_writer_waits_for_the_first() {
    let temp = Scratch::new("threads-wait");
    let db = big::Database::open(temp.path(), OpenMode::CreateOnly, &config(SyncMode::None)).unwrap();
    let ws = db.start_write_session().unwrap();

    // The rule for one thread: asking for a root this thread is writing is an
    // error at once, never a wait: through the same session, another session,
    // `open_root` of another transaction, and `set_root`.
    {
        let other = db.start_write_session().unwrap();
        let started = Instant::now();
        let a = ws.start_transaction(0).unwrap();
        assert!(matches!(ws.start_transaction(0), Err(Error::InvalidArgument(_))));
        assert!(matches!(other.start_transaction(0), Err(Error::InvalidArgument(_))));
        assert!(matches!(ws.try_start_transaction(0), Err(Error::InvalidArgument(_))));
        assert!(matches!(other.set_root(0, &big::Tree::default()), Err(Error::InvalidArgument(_))));
        let mut b = other.start_transaction(1).unwrap();
        assert!(matches!(b.open_root(0), Err(Error::InvalidArgument(_))));
        assert!(matches!(b.try_open_root(0), Err(Error::InvalidArgument(_))));
        assert!(started.elapsed() < Duration::from_secs(5), "one of them waited");
        drop(a);
        // free again: the other session gets it
        b.open_root(0).unwrap().upsert(b"k", b"v").unwrap();
        b.commit().unwrap();
        let mut tx = other.start_transaction(0).unwrap();
        assert_eq!(tx.remove(b"k").unwrap(), 0);
        tx.commit().unwrap();
    }

    // Another thread holds the root: `try_` refuses, the plain call waits
    // until that thread commits, and then sees what it committed.
    {
        let (held_tx, held_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let committed = AtomicBool::new(false);
        let (db, ws, committed) = (&db, &ws, &committed);
        std::thread::scope(|scope| {
            let holder = scope.spawn(move || {
                let session = db.start_write_session().unwrap();
                let mut tx = session.start_transaction(5).unwrap();
                tx.upsert(b"who", b"the holder").unwrap();
                held_tx.send(()).unwrap();
                go_rx.recv_timeout(Duration::from_secs(30)).unwrap();
                // long enough that a waiter that did not wait would be seen
                std::thread::sleep(Duration::from_millis(150));
                committed.store(true, Relaxed);
                tx.commit().unwrap();
            });
            held_rx.recv_timeout(Duration::from_secs(30)).unwrap();
            assert!(matches!(ws.try_start_transaction(5), Err(Error::InvalidArgument(_))));
            // readers do not wait for the writer, and see the root as committed
            let rs = db.start_read_session().unwrap();
            assert!(rs.get_root(5).unwrap().get(b"who").unwrap().is_none());
            assert!(ws.get_root(5).unwrap().get(b"who").unwrap().is_none());
            go_tx.send(()).unwrap();
            let tx = ws.start_transaction(5).unwrap(); // waits
            assert!(committed.load(Relaxed), "the second writer did not wait");
            assert_eq!(tx.get(b"who").unwrap().as_deref(), Some(&b"the holder"[..]));
            tx.abort().unwrap();
            holder.join().unwrap();
        });
    }

    // No commit is lost: threads take turns on one root, each reading the
    // counter the last one published and writing one more. Half of them
    // publish with `set_root` on a second root that is read first, which
    // waits the same way when a transaction holds it.
    for threads in [2u64, 4] {
        let rounds = 300u64;
        let deadline = Instant::now() + Duration::from_secs(60);
        let before = counter(ws.get_root(9).unwrap().get(b"count").unwrap());
        let barrier = Barrier::new(threads as usize);
        std::thread::scope(|scope| {
            for t in 0..threads {
                let (db, barrier) = (&db, &barrier);
                scope.spawn(move || {
                    let session = db.start_write_session().unwrap();
                    barrier.wait();
                    for round in 0..rounds {
                        assert!(Instant::now() < deadline, "the writers did not finish in time");
                        let mut tx = session.start_transaction(9).unwrap();
                        let n = counter(tx.get(b"count").unwrap());
                        if round % 16 == t {
                            std::thread::yield_now(); // hold it a little
                        }
                        tx.upsert(b"count", &(n + 1).to_le_bytes()).unwrap();
                        if round % 5 == 4 {
                            // a second root, taken in ascending order by everyone
                            let mut other = tx.open_root(10).unwrap();
                            let m = counter(other.get(b"count").unwrap());
                            other.upsert(b"count", &(m + 1).to_le_bytes()).unwrap();
                        }
                        tx.commit().unwrap();
                    }
                });
            }
        });
        let after = counter(ws.get_root(9).unwrap().get(b"count").unwrap());
        assert_eq!(after - before, threads * rounds, "an update was lost");
    }
    assert_eq!(
        counter(ws.get_root(10).unwrap().get(b"count").unwrap()),
        (2 + 4) * 300 / 5
    );
    drop(ws);
    db.close().unwrap();
}

// ── the stress test ────────────────────────────────────────────────────────────

/// The node's roots (`psitriStorage.cpp:53-59`).
const TOP: u32 = 0; // published by a transaction that exchanges the root for an editor's tree
const LOCAL: u32 = 1; // published by `set_root`
const OWNED: u32 = 2; // written by the engine's own transaction

/// A commit as the writer that made it describes it.
struct Published {
    root: u32,
    version: u64,
    tree: big::SharedTree,
    model: Arc<Model>,
}
/// Changes a writer keeps aside, as a reader may see them before they are
/// folded into a tree (the node's block in progress).
struct Pending {
    base: big::SharedTree,
    changes: View,
    merged: Arc<Model>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct Digest {
    count: u64,
    hash: u64,
}
impl Digest {
    fn add(&mut self, key: &[u8], value: &[u8]) {
        self.count += 1;
        for part in [key, value] {
            for byte in (part.len() as u32).to_le_bytes().iter().chain(part) {
                self.hash = (self.hash ^ *byte as u64).wrapping_mul(0x100_0000_01b3);
            }
        }
    }
    fn of(model: &Model) -> Digest {
        let mut d = Digest::default();
        for (k, v) in model {
            d.add(k, v);
        }
        d
    }
    fn of_cursor(mut c: big::Cursor) -> Digest {
        let mut d = Digest::default();
        let mut more = c.seek_begin().unwrap();
        while more {
            let key = c.key().to_vec();
            assert!(c.get_value(|value| d.add(&key, value)).unwrap());
            more = c.next().unwrap();
        }
        d
    }
}

#[derive(Default)]
struct Counts {
    commits: AtomicU64,
    aborts: AtomicU64,
    committed_reads: AtomicU64,
    shared_reads: AtomicU64,
    pending_reads: AtomicU64,
    own_delta_reads: AtomicU64,
    entries_read: AtomicU64,
}

struct Shared {
    stop: AtomicBool,
    /// What each commit published: recorded before the commit is made, so a
    /// reader that sees the commit's number finds it here.
    digests: Mutex<HashMap<(u32, u64), Digest>>,
    handed: Mutex<VecDeque<Arc<Published>>>,
    pending: Mutex<VecDeque<Arc<Pending>>>,
    counts: Counts,
    deadline: Instant,
    ops: u64,
}
impl Shared {
    fn announce(&self, root: u32, version: u64, model: &Model) {
        self.digests.lock().unwrap().insert((root, version), Digest::of(model));
    }
    fn hand_over(&self, published: Published) {
        let mut handed = self.handed.lock().unwrap();
        handed.push_back(Arc::new(published));
        if handed.len() > 24 {
            handed.pop_front(); // (the last holder may be a reader: dropped there)
        }
    }
    fn done(&self, commits: u64) -> bool {
        commits >= self.ops || Instant::now() >= self.deadline || self.stop.load(Relaxed)
    }
}

fn stress_key(rng: &mut Rng) -> Vec<u8> {
    // about 3,000 keys under a handful of prefixes: several pages, and
    // neighbours that matter to a merge
    const PREFIXES: [&str; 5] = ["", "acct/", "acct/big/", "b", "zz/"];
    let mut key = PREFIXES[rng.below(5) as usize].as_bytes().to_vec();
    key.extend_from_slice(format!("{:03}", rng.below(600)).as_bytes());
    key
}
fn stress_value(rng: &mut Rng) -> Vec<u8> {
    let len = match rng.below(40) {
        0 => 20_000 + rng.below(30_000), // a record of its own
        1..=6 => 300 + rng.below(900),
        _ => rng.below(48),
    };
    let fill = b'a' + rng.below(26) as u8;
    let mut value = vec![fill; len as usize];
    for (i, b) in value.iter_mut().enumerate().take(8) {
        *b = (rng.0 >> (i * 8)) as u8;
    }
    value
}

/// The node's top root: changes kept aside in a `PooledDeltaStore` (readers
/// may look at them through a merged cursor), folded into a copy of the tree
/// by an editor, and published by a transaction that exchanges the root.
fn write_top(db: &big::Database, shared: &Shared, seed: u64) -> Model {
    let ws = db.start_write_session().unwrap();
    let mut rng = Rng::new(seed * 1000 + 1);
    let mut model = Model::new();
    let (tree, mut version) = ws.get_root_versioned(TOP).unwrap();
    let mut root = ws.share(tree);
    let mut commits = 0;
    while !shared.done(commits) {
        let mut pending = PooledDeltaStore::new();
        let mut next = model.clone();
        for _ in 0..1 + rng.below(40) {
            let key = stress_key(&mut rng);
            if rng.below(4) != 0 {
                let value = stress_value(&mut rng);
                pending.put(&key, &value).unwrap();
                next.insert(key, value);
            } else {
                pending.erase(&key);
                next.remove(&key);
            }
        }
        let next = Arc::new(next);
        {
            let mut queue = shared.pending.lock().unwrap();
            queue.push_back(Arc::new(Pending {
                base: root.clone(),
                changes: pending.freeze(),
                merged: next.clone(),
            }));
            if queue.len() > 8 {
                queue.pop_front();
            }
        }
        // `write_session::apply`
        let mut edit = ws.start_write_transaction(ws.adopt(&root)).unwrap();
        let view = pending.freeze();
        let mut it = view.begin();
        while !it.is_end() {
            let entry = it.value();
            if entry.removed {
                edit.remove(it.key()).unwrap();
            } else {
                edit.upsert(it.key(), entry.value()).unwrap();
            }
            it.advance();
        }
        let tree = edit.get_tree().unwrap();
        // `tx.primary().set_root(tree); tx.commit()`
        shared.announce(TOP, version + 1, &next);
        let mut tx = ws.start_transaction(TOP).unwrap();
        let displaced = tx.primary().set_root(tree.clone()).unwrap();
        drop(displaced);
        version = {
            let v = tx.commit_versioned().unwrap();
            assert_eq!(v, version + 1);
            v
        };
        root = ws.share(tree);
        model = (*next).clone();
        shared.hand_over(Published {
            root: TOP,
            version,
            tree: root.clone(),
            model: next,
        });
        commits += 1;
        shared.counts.commits.fetch_add(1, Relaxed);
    }
    model
}

/// The node's local and cache roots: an editor over the committed root, and
/// `set_root`, which publishes without a transaction.
fn write_local(db: &big::Database, shared: &Shared, seed: u64) -> Model {
    let ws = db.start_write_session().unwrap();
    let mut rng = Rng::new(seed * 1000 + 2);
    let mut model = Model::new();
    let mut version = ws.get_root_versioned(LOCAL).unwrap().1;
    let mut commits = 0;
    while !shared.done(commits) {
        let mut edit = ws.start_write_transaction(ws.get_root(LOCAL).unwrap()).unwrap();
        for _ in 0..1 + rng.below(25) {
            let key = stress_key(&mut rng);
            if rng.below(3) != 0 {
                let value = stress_value(&mut rng);
                edit.upsert(&key, &value).unwrap();
                model.insert(key, value);
            } else {
                assert_eq!(edit.remove(&key).unwrap() == 0, model.remove(&key).is_some());
            }
        }
        if rng.below(60) == 0 {
            // the cache root's `clear()`
            drop(edit);
            edit = ws.start_write_transaction(ws.create_temporary_tree().unwrap()).unwrap();
            model.clear();
        }
        let tree = edit.get_tree().unwrap();
        shared.announce(LOCAL, version + 1, &model);
        let v = ws.set_root_versioned(LOCAL, &tree, SyncMode::None).unwrap();
        assert_eq!(v, version + 1);
        version = v;
        shared.hand_over(Published {
            root: LOCAL,
            version,
            tree: ws.share(tree),
            model: Arc::new(model.clone()),
        });
        commits += 1;
        shared.counts.commits.fetch_add(1, Relaxed);
    }
    model
}

/// The engine's own transaction: upserts, removes and range removes on a
/// private copy, one in ten aborted.
fn write_owned(db: &big::Database, shared: &Shared, seed: u64) -> Model {
    let ws = db.start_write_session().unwrap();
    let mut rng = Rng::new(seed * 1000 + 3);
    let mut model = Model::new();
    let mut version = ws.get_root_versioned(OWNED).unwrap().1;
    let mut commits = 0;
    while !shared.done(commits) {
        let mut tx = ws.start_transaction(OWNED).unwrap();
        let mut next = model.clone();
        for _ in 0..1 + rng.below(30) {
            let key = stress_key(&mut rng);
            match rng.below(12) {
                0..=7 => {
                    let value = stress_value(&mut rng);
                    tx.upsert(&key, &value).unwrap();
                    next.insert(key, value);
                }
                8..=10 => {
                    assert_eq!(tx.remove(&key).unwrap() == 0, next.remove(&key).is_some());
                }
                _ => {
                    let mut upper = key.clone();
                    upper.push(b'9');
                    let doomed: Vec<Vec<u8>> =
                        next.range(key.clone()..upper.clone()).map(|(k, _)| k.clone()).collect();
                    assert_eq!(tx.remove_range_counted(&key, &upper).unwrap(), doomed.len() as u64);
                    for k in doomed {
                        next.remove(&k);
                    }
                }
            }
        }
        // the transaction reads its own writes
        let probe = stress_key(&mut rng);
        assert_eq!(tx.get(&probe).unwrap(), next.get(&probe).cloned());
        if rng.below(10) == 0 {
            tx.abort().unwrap();
            shared.counts.aborts.fetch_add(1, Relaxed);
            continue;
        }
        shared.announce(OWNED, version + 1, &next);
        let v = tx.commit_versioned().unwrap();
        assert_eq!(v, version + 1);
        version = v;
        model = next;
        if commits % 4 == 0 {
            let (tree, seen) = ws.get_root_versioned(OWNED).unwrap();
            assert_eq!(seen, version);
            shared.hand_over(Published {
                root: OWNED,
                version,
                tree: ws.share(tree),
                model: Arc::new(model.clone()),
            });
        }
        commits += 1;
        shared.counts.commits.fetch_add(1, Relaxed);
    }
    model
}

fn read(db: &big::Database, shared: &Shared, seed: u64, reader: u64) {
    let rs = db.start_read_session().unwrap();
    let mut rng = Rng::new(seed * 1000 + 100 + reader);
    // trees kept across later commits, with what they must still show
    let mut kept: VecDeque<(big::Tree, Digest)> = VecDeque::new();
    let empty = Digest::default();
    while !shared.stop.load(Relaxed) {
        match rng.below(6) {
            // a committed root, as this reader finds it now
            0 | 1 => {
                let root = rng.below(3) as u32;
                let (tree, version) = rs.get_root_versioned(root).unwrap();
                let got = Digest::of_cursor(tree.snapshot_cursor().unwrap());
                let expected = match version {
                    0 => empty,
                    _ => *shared
                        .digests
                        .lock()
                        .unwrap()
                        .get(&(root, version))
                        .unwrap_or_else(|| panic!("commit {version} of root {root} was never announced")),
                };
                assert_eq!(got, expected, "root {root} at commit {version}");
                shared.counts.committed_reads.fetch_add(1, Relaxed);
                shared.counts.entries_read.fetch_add(got.count, Relaxed);
                if rng.below(4) == 0 {
                    kept.push_back((tree, expected));
                }
            }
            // a shared tree a writer handed over: a cursor of this thread's
            // session on it, in both directions, and point reads
            2 | 3 => {
                let Some(published) = pick(&shared.handed, &mut rng) else {
                    continue;
                };
                require_same_scan(rs.borrow_cursor(&published.tree).unwrap(), &published.model);
                let tree = rs.adopt(&published.tree).unwrap();
                for _ in 0..8 {
                    let key = stress_key(&mut rng);
                    assert_eq!(
                        tree.get(&key).unwrap(),
                        published.model.get(&key).cloned(),
                        "root {} at commit {}",
                        published.root,
                        published.version
                    );
                }
                shared.counts.shared_reads.fetch_add(1, Relaxed);
                shared.counts.entries_read.fetch_add(2 * published.model.len() as u64, Relaxed);
            }
            // a writer's changes kept aside, merged over the tree they are on
            4 => {
                let Some(pending) = pick(&shared.pending, &mut rng) else {
                    continue;
                };
                let merged =
                    MergedCursor::new(pending.changes.clone(), rs.borrow_cursor(&pending.base).unwrap());
                require_same_scan(merged, &pending.merged);
                shared.counts.pending_reads.fetch_add(1, Relaxed);
                shared.counts.entries_read.fetch_add(2 * pending.merged.len() as u64, Relaxed);
            }
            // changes of this reader's own over a shared tree (a query's
            // subjective writes): a `DeltaStore` made and read on this thread
            _ => {
                let Some(published) = pick(&shared.handed, &mut rng) else {
                    continue;
                };
                let mut changes = DeltaStore::new();
                let mut model = (*published.model).clone();
                for _ in 0..1 + rng.below(30) {
                    let key = stress_key(&mut rng);
                    if rng.below(3) != 0 {
                        let value = stress_value(&mut rng);
                        changes.put(&key, &value).unwrap();
                        model.insert(key, value);
                    } else {
                        changes.erase(&key);
                        model.remove(&key);
                    }
                }
                let mut merged =
                    MergedCursor::new(changes.freeze(), rs.borrow_cursor(&published.tree).unwrap());
                for _ in 0..6 {
                    let probe = stress_key(&mut rng);
                    let found = merged.lower_bound(&probe).unwrap();
                    let expected = model.range(probe.clone()..).next();
                    assert_eq!(found.then(|| merged.key().to_vec()), expected.map(|(k, _)| k.clone()));
                    if found {
                        assert_eq!(merged.value().unwrap(), expected.map(|(_, v)| v.clone()));
                    }
                    let found = merged.upper_bound(&probe).unwrap();
                    let expected = model.range(..=probe.clone()).next_back();
                    assert_eq!(found.then(|| merged.key().to_vec()), expected.map(|(k, _)| k.clone()));
                    assert_eq!(merged.get(&probe).unwrap(), model.get(&probe).cloned());
                }
                require_same_scan(merged, &model);
                shared.counts.own_delta_reads.fetch_add(1, Relaxed);
                shared.counts.entries_read.fetch_add(2 * model.len() as u64, Relaxed);
            }
        }
        // a tree kept from before still shows what it showed
        if kept.len() > 6 || (!kept.is_empty() && rng.below(8) == 0) {
            let (tree, expected) = kept.pop_front().unwrap();
            assert_eq!(Digest::of_cursor(tree.snapshot_cursor().unwrap()), expected, "a kept tree changed");
        }
    }
}
fn pick<T>(queue: &Mutex<VecDeque<Arc<T>>>, rng: &mut Rng) -> Option<Arc<T>> {
    let queue = queue.lock().unwrap();
    match queue.len() {
        0 => None,
        n => Some(queue[rng.below(n as u64) as usize].clone()),
    }
}

fn hex(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "-".into();
    }
    bytes.iter().fold(String::new(), |mut s, b| {
        write!(s, "{b:02x}").unwrap();
        s
    })
}
fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x100_0000_01b3))
}
/// The generator's "expected" file for flat roots.
fn write_expected(file: &Path, roots: &BTreeMap<u32, Model>) {
    let mut out = String::from("shape rust-threads seed 0\n");
    for (index, model) in roots {
        writeln!(out, "root {index}").unwrap();
        for (k, v) in model {
            if v.len() > 256 {
                writeln!(out, "kvh {} {} {}", hex(k), v.len(), fnv1a64(v)).unwrap();
            } else {
                writeln!(out, "kv {} {}", hex(k), hex(v)).unwrap();
            }
        }
    }
    out.push_str("end\n");
    std::fs::write(file, out).unwrap();
}
/// `--verify`: the C++ reads the store as written and after `full_verify`, and
/// reports objects allocated and objects reachable.
fn cpp_verify(dir: &Path, roots: &BTreeMap<u32, Model>, what: &str) -> Option<(u64, u64)> {
    let gen = generator()?;
    let expected = dir.join("expected.txt");
    write_expected(&expected, roots);
    let out = run_generator(
        &gen,
        &["--verify", dir.join("db").to_str().unwrap(), expected.to_str().unwrap()],
        &dir.join("log"),
        what,
    );
    let line = out.lines().find(|l| l.starts_with("objects ")).expect("an object count");
    let counts: Vec<u64> = line.split(' ').skip(1).map(|n| n.parse().unwrap()).collect();
    Some((counts[0], counts[1]))
}

#[test]
fn writers_readers_and_the_compactor() {
    let seconds = env_number("PSITRI_STRESS_SECS", 6);
    let ops = env_number("PSITRI_STRESS_OPS", 4000);
    let readers = env_number("PSITRI_STRESS_READERS", 4);
    let seeds: Vec<u64> = std::env::var("PSITRI_STRESS_SEEDS")
        .unwrap_or_else(|_| "1,2,3".into())
        .split(',')
        .map(|s| s.trim().parse().unwrap())
        .collect();
    for seed in seeds {
        let temp = Scratch::new(&format!("threads-stress-{seed}"));
        let dir = temp.path();
        let cfg = config(SyncMode::None);
        let db = big::Database::open(&dir.join("db"), OpenMode::CreateOnly, &cfg).unwrap();
        let shared = Shared {
            stop: AtomicBool::new(false),
            digests: Mutex::new(HashMap::new()),
            handed: Mutex::new(VecDeque::new()),
            pending: Mutex::new(VecDeque::new()),
            counts: Counts::default(),
            deadline: Instant::now() + Duration::from_secs(seconds),
            ops,
        };
        let started = Instant::now();
        let mut largest = 0u64;
        let models: Vec<Model> = std::thread::scope(|scope| {
            let (db, shared) = (&db, &shared);
            let writers = [
                scope.spawn(move || write_top(db, shared, seed)),
                scope.spawn(move || write_local(db, shared, seed)),
                scope.spawn(move || write_owned(db, shared, seed)),
            ];
            let readers: Vec<_> = (0..readers)
                .map(|r| scope.spawn(move || read(db, shared, seed, r)))
                .collect();
            // the store's size while they run (and a stop for everybody when a
            // thread has failed, so that nothing runs to its bound for nothing)
            while writers.iter().any(|w| !w.is_finished()) {
                // (a reader only ends before it is told to by failing)
                if readers.iter().any(|r| r.is_finished()) {
                    shared.stop.store(true, Relaxed);
                }
                largest = largest.max(db.usage().unwrap().size_bytes);
                std::thread::sleep(Duration::from_millis(20));
            }
            let models: Vec<_> = writers.into_iter().map(|w| w.join()).collect();
            shared.stop.store(true, Relaxed);
            let read: Vec<_> = readers.into_iter().map(|r| r.join()).collect();
            for r in read {
                r.unwrap();
            }
            models.into_iter().map(|m| m.unwrap()).collect()
        });
        let c = &shared.counts;
        eprintln!(
            "seed {seed}: {:.1} s, {} commits ({} aborted transactions), reads checked: {} committed \
             roots, {} shared trees, {} pending merges, {} own deltas ({} entries); segment file at \
             most {} MiB",
            started.elapsed().as_secs_f64(),
            c.commits.load(Relaxed),
            c.aborts.load(Relaxed),
            c.committed_reads.load(Relaxed),
            c.shared_reads.load(Relaxed),
            c.pending_reads.load(Relaxed),
            c.own_delta_reads.load(Relaxed),
            c.entries_read.load(Relaxed),
            largest >> 20
        );
        assert!(c.commits.load(Relaxed) >= 3, "the writers did nothing");
        assert!(c.committed_reads.load(Relaxed) > 0 && c.shared_reads.load(Relaxed) > 0);

        // What is there in the end is what the writers say.
        let roots: BTreeMap<u32, Model> =
            [TOP, LOCAL, OWNED].into_iter().zip(models).collect();
        {
            let rs = db.start_read_session().unwrap();
            for (root, model) in &roots {
                require_same_scan(rs.create_cursor(*root).unwrap(), model);
            }
        }
        // Everything handed over is given up; the store closes cleanly.
        drop(shared);
        db.close().unwrap();
        match cpp_verify(dir, &roots, "after the stress") {
            Some((allocated, reachable)) => assert_eq!(allocated, reachable, "seed {seed}: leaked"),
            None => skipped("threads: the C++ verification of the stressed store"),
        }

        // With everything removed nothing is left allocated.
        let db = big::Database::open(&dir.join("db"), OpenMode::OpenExisting, &cfg).unwrap();
        {
            let ws = db.start_write_session().unwrap();
            let mut tx = ws.start_transaction(TOP).unwrap();
            tx.remove_range_counted(b"", psitri::ABOVE_EVERY_KEY).unwrap();
            tx.commit().unwrap();
            ws.set_root(LOCAL, &big::Tree::default()).unwrap();
            let mut tx = ws.start_transaction(OWNED).unwrap();
            tx.primary().set_root(big::Tree::default()).unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(settled_objects(&db), 0, "seed {seed}");
        db.close().unwrap();
        let empty: BTreeMap<u32, Model> =
            [TOP, LOCAL, OWNED].into_iter().map(|r| (r, Model::new())).collect();
        if let Some(counts) = cpp_verify(dir, &empty, "after everything was removed") {
            assert_eq!(counts, (0, 0), "seed {seed}");
        }
    }
}

// ── write sessions that start together ─────────────────────────────────────────

/// The C++ `tests/api/root_writer_stress.cpp`, "write sessions that start
/// together are all granted their first write" (the engine's
/// `allocator::grant_metadata`, fixed there in 7c82bb90: sessions that asked
/// for their first grant of control blocks at the same moment were told that
/// the store was full, on an empty disk). Here: forty threads, each with a
/// write session of its own, wait at a barrier and then each make their
/// first write, to a root of their own, on a new store; three stores. None
/// may be refused, and every root has its row afterwards.
#[test]
fn write_sessions_that_start_together_all_get_their_first_write() {
    const THREADS: usize = 40;
    for round in 0..3 {
        let temp = Scratch::new(&format!("threads-first-write-{round}"));
        let db = big::Database::open(temp.path(), OpenMode::CreateOnly, &config(SyncMode::None)).unwrap();
        let barrier = Barrier::new(THREADS);
        let refused: Vec<String> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..THREADS)
                .map(|index| {
                    let (db, barrier) = (&db, &barrier);
                    scope.spawn(move || -> Result<(), String> {
                        // The session is made before the barrier whatever
                        // comes of it: a thread that did not wait would
                        // leave the others waiting.
                        let session = db.start_write_session();
                        barrier.wait();
                        let session = session.map_err(|e| format!("thread {index}: no session: {e}"))?;
                        let mut tx = session
                            .start_transaction(index as u32)
                            .map_err(|e| format!("thread {index}: no transaction: {e}"))?;
                        tx.upsert(b"first", format!("write of {index}").as_bytes())
                            .map_err(|e| format!("thread {index}: upsert: {e}"))?;
                        tx.commit().map_err(|e| format!("thread {index}: commit: {e}"))?;
                        Ok(())
                    })
                })
                .collect();
            threads
                .into_iter()
                .filter_map(|thread| thread.join().expect("a writer panicked").err())
                .collect()
        });
        assert!(
            refused.is_empty(),
            "round {round}: {} of {THREADS} sessions were refused their first write: {:?}",
            refused.len(),
            &refused[..refused.len().min(3)]
        );
        let reader = db.start_read_session().unwrap();
        for index in 0..THREADS {
            let root = reader.get_root(index as u32).unwrap();
            assert_eq!(
                root.get(b"first").unwrap().as_deref(),
                Some(format!("write of {index}").as_bytes()),
                "round {round}, root {index}"
            );
        }
    }
}
