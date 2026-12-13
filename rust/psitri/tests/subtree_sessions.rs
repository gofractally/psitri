//! `tests/api/subtree_sessions.inc`, case for case, against the Rust Large
//! Engine: roots written by write sessions of their own, stored as subtrees by
//! another session.
//!
//! The pattern: every writer thread has a write session and a root of its own,
//! and the writers run at the same time. What a writer has committed is
//! read-only, and a session that did not write it stores it as a VALUE of a
//! tree of its own (a subtree), which adds a reference. The cases check, with
//! readers running beside the writers:
//!
//!  1. two sessions on two threads each publish their own root, concurrently;
//!  2. a third session, on a third thread, stores the committed roots of the
//!     first two as subtrees of its root, obtaining them in each way the API
//!     offers (`get_root` through its own session, `adopt` of a `SharedTree`
//!     the writer shared, `adopt` of a `SharedTree` a read session took);
//!  3. what was stored stays as it was while the session that built it writes
//!     new versions of its root, after that session is destroyed, and after its
//!     root is emptied;
//!  4. two trees (forks) hold different committed versions of one root as
//!     subtrees; dropping one releases only what the other does not hold;
//!  5. all of it is there after a clean close and reopen and after the process
//!     is killed with every thread at work; when the last holder is removed
//!     nothing stays allocated;
//!  6. readers on other threads see only whole committed versions throughout.
//!
//! Every version k of a writer's root is a function of (seed, root, k) and
//! carries k under "~seq", so whoever finds a tree of that lineage anywhere, at
//! any time, knows what it must hold: the content hash of each version is
//! computed from a model before anything runs.
//!
//! # What stands in for the C++ audit
//!
//! The C++ cases call `audit_clean`: a walk from every root slot that compares
//! each control block's count with the references the walk found, the shared
//! branch-set counters, and the segments' free-space accounting. The Rust
//! engine exposes no such walk to a test of the public interface
//! (`psitri::big::Database` does not hand out its allocator while it is open).
//! Where the C++ audits, this file does what can be done ([`settled`]): it
//! waits for the release thread, and requires that no deferred release went
//! wrong (`release_errors`, `entries_still_shared`,
//! `entries_without_location`). Beyond that:
//!
//! * the end of every taking-apart is exact, as in C++: 0 objects allocated
//!   once every holder is gone (a reference too many anywhere leaves objects);
//! * a clean close and reopen shows the same object count;
//! * on a copy of the store the workload left and closed, one tree is made
//!   that holds every root as a subtree, and `sal_art_ref`'s walk of that tree
//!   ("every object the tree reaches", each counted once) must find exactly as
//!   many objects as are allocated ([`audit_copy`]): nothing is allocated that
//!   no root reaches, and nothing reachable is missing.
//!
//! Not checked: that each object's count equals the references to it (a count
//! that is too high shows only once its holders are gone, as objects left; one
//! that is too low as a release error or a failed read).
//!
//! # Processes
//!
//! The C++ forks a child for each part. Here the test binary is run again with
//! [`child`] as its entry point (`STS_STAGE` names the part), so that a
//! failure, a hang or a kill takes the child and not the tests. In the
//! `[death]` case the child kills itself (`SIGKILL`) with both writers, the
//! collector and the readers at work, as the C++ child does.
//!
//! Environment: `LGE_CRASH_SEED` seeds the workload.
//!   `STS_PUBLICATIONS`  publications per writer in a life that is not killed (default 300)
//!   `STS_DEATHS`        how many times the store is killed in the death case (default 2, at most 3)
//!   `LGE_CRASH_DB_MB`   the store's size limit (default 1024)
mod common;

use common::*;
use psitri::prelude::*;
use psitri::{big, OpenMode, SyncMode, ABOVE_EVERY_KEY};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const TOP_ROOT: u32 = 0;
const ROOT_A: u32 = 1;
const ROOT_B: u32 = 2;
const FORK_X: u32 = 5;
const FORK_Y: u32 = 6;
/// A root the workload does not use: the audit's tree of every root.
const AUDIT_ROOT: u32 = 9;
/// Revisions the top root keeps.
const WINDOW: u64 = 8;
/// Versions of a lineage the model knows.
const MAX_SEQ: u64 = 900;
const KEYSPACE: u64 = 6000;
const SEQ_KEY: &[u8] = b"~seq";
const N_KEY: &[u8] = b"~n";

fn env_u64(name: &str, fallback: u64) -> u64 {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => v
            .parse()
            .unwrap_or_else(|_| panic!("{name}={v}: not a number")),
        _ => fallback,
    }
}

/// C++ `mix`.
fn mix(a: u64, b: u64, c: u64) -> u64 {
    let mut x = a.wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ b.wrapping_add(0xBF58_476D_1CE4_E5B9)
            .wrapping_mul(0x94D0_49BB_1331_11EB)
        ^ c.wrapping_add(0x2545_F491_4F6C_DD1D)
            .wrapping_mul(0xD6E8_FEB8_6659_FD93);
    x ^= x >> 31;
    x = x.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^ (x >> 29)
}
/// C++ `hash_bytes`.
fn hash_bytes(s: &[u8]) -> u64 {
    let mut h = 0x243F_6A88_85A3_08D3u64 ^ s.len() as u64;
    let mut words = s.chunks_exact(8);
    for w in &mut words {
        h = (h ^ u64::from_le_bytes(w.try_into().unwrap())).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        h ^= h >> 32;
    }
    let mut tail = [0u8; 8];
    tail[..words.remainder().len()].copy_from_slice(words.remainder());
    h = (h ^ u64::from_le_bytes(tail)).wrapping_mul(0xD6E8_FEB8_6659_FD93);
    h ^ (h >> 29)
}

fn seed() -> u64 {
    env_u64("LGE_CRASH_SEED", 1) + 0x5357
}
fn publications() -> u64 {
    env_u64("STS_PUBLICATIONS", 300)
}
fn u64_bytes(v: u64) -> [u8; 8] {
    v.to_le_bytes()
}
fn data_key(i: u32) -> Vec<u8> {
    format!("k/{:08x}", mix(i as u64, 77, 0) as u32).into_bytes()
}
fn rev_key(n: u64, which: char) -> Vec<u8> {
    format!("rev/{n:06}/{which}").into_bytes()
}

/// The node's configuration (psibase: read cache off, nothing pinned, never
/// synced), on a store capped small (C++ `store_config`).
fn store_config() -> big::Config {
    let mut cfg = big::Config::default();
    cfg.set_sync_mode(SyncMode::None);
    cfg.enable_read_cache = 0;
    cfg.max_pinned_cache_size_mb = 0;
    cfg.max_database_size = (env_u64("LGE_CRASH_DB_MB", 1024) as i64) << 20;
    cfg
}

/// Publication k of `root`: each key it writes, with its value (`None`: the
/// key is removed). The same calls on the store and on the model.
///
/// (The C++ draws from `std::mt19937_64`; this draws from the tests' own
/// generator. The versions differ from the C++ ones, their shape does not.)
fn publication(root: u32, k: u64, mut write: impl FnMut(&[u8], Option<&[u8]>)) {
    let mut rng = Rng::new(mix(seed(), root as u64, k));
    let ops = 20 + rng.next() % 60;
    for _ in 0..ops {
        let r = rng.next();
        let key = data_key((r % KEYSPACE) as u32);
        if (r >> 32) % 10 < 7 {
            let size = if (r >> 40) % 32 == 0 {
                1000 + (r >> 44) % 3000
            } else {
                (r >> 44) % 120
            } as usize;
            let v: Vec<u8> = (0..size)
                .map(|j| {
                    ((r >> 36) as usize)
                        .wrapping_add(j * 7)
                        .wrapping_add(j >> 8) as u8
                })
                .collect();
            write(&key, Some(&v));
        } else {
            write(&key, None);
        }
    }
    write(SEQ_KEY, Some(&u64_bytes(k)));
}
fn publish(tx: &mut big::Transaction, root: u32, k: u64) {
    publication(root, k, |key, value| match value {
        Some(v) => tx.upsert(key, v).unwrap(),
        None => {
            tx.remove(key).unwrap();
        }
    });
}

/// The content hash ([`content_hash`]'s) of every version of both lineages:
/// `[root - ROOT_A][version]`.
fn expected() -> &'static [Vec<u64>; 2] {
    static TABLE: OnceLock<[Vec<u64>; 2]> = OnceLock::new();
    TABLE.get_or_init(|| {
        [ROOT_A, ROOT_B].map(|root| {
            let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
            let mut hashes = Vec::new();
            for k in 0..=MAX_SEQ {
                if k != 0 {
                    publication(root, k, |key, value| match value {
                        Some(v) => {
                            model.insert(key.to_vec(), v.to_vec());
                        }
                        None => {
                            model.remove(key);
                        }
                    });
                }
                let mut h = 0x1234;
                for (key, value) in &model {
                    h = mix(h, hash_bytes(key), 0);
                    h = mix(h, hash_bytes(value), 1);
                }
                hashes.push(h);
            }
            hashes
        })
    })
}

/// C++ `content_hash`: every key and value a cursor shows, trees inside trees
/// included; the number of keys is added to `keys`.
fn content_hash(c: &mut big::Cursor, keys: &mut u64) -> u64 {
    let mut h = 0x1234;
    let mut ok = c.seek_begin().unwrap();
    while ok {
        *keys += 1;
        h = mix(h, hash_bytes(c.key()), 0);
        if c.is_subtree().unwrap() {
            let mut sub = c.subtree().unwrap().unwrap().snapshot_cursor().unwrap();
            let mut n = 0;
            h = mix(h, content_hash(&mut sub, &mut n), 2);
        } else {
            let v = c.value().unwrap().expect("a key without a readable value");
            h = mix(h, hash_bytes(&v), 1);
        }
        ok = c.next().unwrap();
    }
    h
}
fn as_u64(value: Option<Vec<u8>>, key: &[u8]) -> u64 {
    match value {
        None => 0,
        Some(v) => u64::from_le_bytes(v.as_slice().try_into().unwrap_or_else(|_| {
            panic!(
                "bookkeeping key {} is not 8 bytes",
                String::from_utf8_lossy(key)
            )
        })),
    }
}
/// C++ `stored_u64`.
fn stored_u64(c: &big::Cursor, key: &[u8]) -> u64 {
    as_u64(c.get(key).unwrap(), key)
}
/// C++ `stored_seq`.
fn stored_seq(t: &big::Tree, key: &[u8]) -> u64 {
    as_u64(t.get(key).unwrap(), key)
}

/// A tree of one of the lineages, wherever it was found: which version it
/// says it is, and that it holds exactly that version.
fn version_of(c: &mut big::Cursor, root: u32, place: &str) -> u64 {
    let seq = stored_u64(c, SEQ_KEY);
    assert!(seq <= MAX_SEQ, "{place}: says it is version {seq}");
    let mut keys = 0;
    let hash = content_hash(c, &mut keys);
    assert!(
        hash == expected()[(root - ROOT_A) as usize][seq as usize],
        "{place}: does not hold what version {seq} of root {root} held ({keys} keys)"
    );
    seq
}

/// A subtree of the top root: its key and the version it holds.
type Holder = (Vec<u8>, u64);
#[derive(Debug, Default, Clone, PartialEq)]
struct Summary {
    /// Revisions the top root has taken.
    n: u64,
    /// Its subtrees, in key order.
    held: Vec<Holder>,
    seq_a: u64,
    seq_b: u64,
    /// The version of root a each fork holds.
    x: Option<u64>,
    y: Option<u64>,
}
#[derive(Clone, Copy)]
struct Expect {
    /// The top root holds exactly its last `WINDOW` revisions.
    whole_window: bool,
    /// No holder is ahead of the root it was taken from.
    roots_ahead: bool,
}
const WHOLE: Expect = Expect {
    whole_window: true,
    roots_ahead: true,
};
fn lineage_of(key: &[u8]) -> u32 {
    if key.last() == Some(&b'a') {
        ROOT_A
    } else {
        ROOT_B
    }
}
fn text(key: &[u8]) -> String {
    String::from_utf8_lossy(key).into_owned()
}

/// Everything the store holds of the pattern, each tree checked against its
/// version.
fn verify(rs: &big::ReadSession, when: &str, e: Expect) -> Summary {
    let mut out = Summary::default();
    {
        let mut c = rs.create_cursor(TOP_ROOT).unwrap();
        out.n = stored_u64(&c, N_KEY);
        let mut ok = c.seek_begin().unwrap();
        while ok {
            let key = c.key().to_vec();
            if key != N_KEY {
                assert!(
                    key.len() == 12
                        && key.starts_with(b"rev/")
                        && matches!(key.last(), Some(b'a' | b'b')),
                    "{when}: the top root has a key that is not a revision's"
                );
                assert!(
                    c.is_subtree().unwrap(),
                    "{when}: {} is not a subtree",
                    text(&key)
                );
                // through this reader's own session
                let mut sub = c.subtree_cursor().unwrap().unwrap();
                let seq = version_of(
                    &mut sub,
                    lineage_of(&key),
                    &format!("{when}: {}", text(&key)),
                );
                out.held.push((key, seq));
            }
            ok = c.next().unwrap();
        }
        if e.whole_window {
            let mut want = Vec::new();
            for n in out.n.saturating_sub(WINDOW)..out.n {
                want.push(rev_key(n, 'a'));
                want.push(rev_key(n, 'b'));
            }
            let same = want.len() == out.held.len()
                && want
                    .iter()
                    .zip(&out.held)
                    .all(|(want, held)| *want == held.0);
            assert!(
                same,
                "{when}: the top root, at {} revisions, holds {} subtrees that are not those of \
                 its last revisions",
                out.n,
                out.held.len()
            );
        }
    }
    let fork = |root: u32| -> Option<u64> {
        // (C++ `find("x")`)
        let mut c = rs.create_cursor(root).unwrap();
        if !c.lower_bound(b"x").unwrap() || c.key() != b"x" {
            return None;
        }
        let place = format!("{when}: fork {root}");
        assert!(
            c.is_subtree().unwrap(),
            "{place} holds a value where its subtree was"
        );
        // through this reader's own session
        let mut sub = c.subtree_cursor().unwrap().unwrap();
        Some(version_of(&mut sub, ROOT_A, &place))
    };
    out.x = fork(FORK_X);
    out.y = fork(FORK_Y);
    // The lineages' own roots last: they only move forward.
    {
        let mut a = rs.create_cursor(ROOT_A).unwrap();
        out.seq_a = version_of(&mut a, ROOT_A, &format!("{when}: root {ROOT_A}"));
        let mut b = rs.create_cursor(ROOT_B).unwrap();
        out.seq_b = version_of(&mut b, ROOT_B, &format!("{when}: root {ROOT_B}"));
    }
    if e.roots_ahead {
        for (key, seq) in &out.held {
            let root = if lineage_of(key) == ROOT_A {
                out.seq_a
            } else {
                out.seq_b
            };
            assert!(
                *seq <= root,
                "{when}: {} holds a version its root has not published",
                text(key)
            );
        }
        assert!(
            out.x.map_or(true, |x| x <= out.seq_a) && out.y.map_or(true, |y| y <= out.seq_a),
            "{when}: a fork holds a version its root has not published"
        );
    }
    out
}
fn verify_now(db: &big::Database, when: &str, e: Expect) -> Summary {
    let rs = db.start_read_session().unwrap();
    verify(&rs, when, e)
}

/// C++ `throttle`: the writers pause while the segment file is large (the
/// compactor's chance to catch up).
fn throttle(db: &big::Database) {
    const SEGMENT_LIMIT_FOR_WRITERS: u64 = 24;
    let file = db.directory().join("segs");
    for i in 0..2000 {
        match std::fs::metadata(&file) {
            Ok(m) if m.len() >= SEGMENT_LIMIT_FOR_WRITERS * (32 << 20) => {}
            _ => return,
        }
        std::thread::sleep(Duration::from_millis(1));
        if i > 60 {
            return; // the file never shrinks while open: a pause is all there is
        }
    }
}

/// The writers of root a and b, the session that stores their roots as
/// subtrees, and readers, each on a thread of its own with a session of its
/// own.
struct Workload<'a> {
    db: &'a big::Database,
    stop_writers: AtomicBool,
    stop_collector: AtomicBool,
    stop_readers: AtomicBool,
    /// The version each writer last committed.
    published: [AtomicU64; 2],
    /// Revisions stored in this life.
    revisions: AtomicU64,
    reads: AtomicU64,
    writers_running: AtomicU32,
    /// What each writer shared after its last commit.
    latest: Mutex<[Option<big::SharedTree>; 2]>,
    /// Where each revision is reported once its commit has returned.
    ack: Option<Mutex<std::fs::File>>,
}
impl<'a> Workload<'a> {
    fn new(db: &'a big::Database, ack: Option<std::fs::File>) -> Self {
        Workload {
            db,
            stop_writers: AtomicBool::new(false),
            stop_collector: AtomicBool::new(false),
            stop_readers: AtomicBool::new(false),
            published: [AtomicU64::new(0), AtomicU64::new(0)],
            revisions: AtomicU64::new(0),
            reads: AtomicU64::new(0),
            writers_running: AtomicU32::new(0),
            latest: Mutex::new([None, None]),
            ack: ack.map(Mutex::new),
        }
    }
    fn latest_of(&self, i: usize) -> Option<big::SharedTree> {
        self.latest.lock().unwrap()[i].clone()
    }

    fn write(&self, root: u32, publications: u64) {
        let i = (root - ROOT_A) as usize;
        let ws = self.db.start_write_session().unwrap();
        let mut k = stored_seq(&ws.get_root(root).unwrap(), SEQ_KEY);
        if k != 0 {
            let shared = ws.share(ws.get_root(root).unwrap());
            self.latest.lock().unwrap()[i] = Some(shared);
        }
        self.published[i].store(k, SeqCst);
        let mut done = 0;
        while done < publications && !self.stop_writers.load(SeqCst) && k < MAX_SEQ {
            // (paced by the collector, so that every life interleaves the two)
            while done > 2 * (self.revisions.load(SeqCst) + 2) && !self.stop_writers.load(SeqCst) {
                std::thread::yield_now();
            }
            k += 1;
            {
                let mut tx = ws.start_transaction(root).unwrap();
                publish(&mut tx, root, k);
                tx.commit().unwrap();
            }
            {
                // committed, so read-only: hand it to whoever wants to hold it
                let shared = ws.share(ws.get_root(root).unwrap());
                // (drops the version shared before)
                self.latest.lock().unwrap()[i] = Some(shared);
            }
            self.published[i].store(k, SeqCst);
            throttle(self.db);
            done += 1;
        }
        self.writers_running.fetch_sub(1, SeqCst);
    } // the writer's session ends here; what it shared and what was stored stay

    fn published_sum(&self) -> u64 {
        self.published[0].load(SeqCst) + self.published[1].load(SeqCst)
    }

    fn collect(&self) {
        let wc = self.db.start_write_session().unwrap();
        let rc = self.db.start_read_session().unwrap();
        while (self.published[0].load(SeqCst) == 0 || self.published[1].load(SeqCst) == 0)
            && !self.stop_collector.load(SeqCst)
        {
            std::thread::yield_now();
        }
        let mut n = stored_seq(&wc.get_root(TOP_ROOT).unwrap(), N_KEY);
        // A committed root of another session, as a tree of this one: three ways.
        let take = |root: u32, how: u64| -> big::Tree {
            if how % 3 == 1 {
                if let Some(shared) = self.latest_of((root - ROOT_A) as usize) {
                    return wc.adopt(&shared);
                }
            }
            if how % 3 == 2 {
                return wc.adopt(&rc.get_root(root).unwrap().share());
            }
            wc.get_root(root).unwrap()
        };
        let mut taken = 0; // what the writers had published at the last revision
        while !self.stop_collector.load(SeqCst) {
            // every revision takes something new for as long as a writer is at work
            while self.published_sum() == taken
                && self.writers_running.load(SeqCst) != 0
                && !self.stop_collector.load(SeqCst)
            {
                std::thread::yield_now();
            }
            taken = self.published_sum();
            for (fork, every) in [(FORK_X, 3u64), (FORK_Y, 4u64)] {
                if n % every == 0 {
                    let mut tx = wc.start_transaction(fork).unwrap();
                    // (the tree taken is a temporary, gone once it is stored)
                    tx.upsert_subtree(b"x", &take(ROOT_A, n / every + fork as u64))
                        .unwrap();
                    tx.upsert(N_KEY, &u64_bytes(n)).unwrap();
                    tx.commit().unwrap();
                }
            }
            {
                let mut tx = wc.start_transaction(TOP_ROOT).unwrap();
                let a = take(ROOT_A, n);
                let b = take(ROOT_B, n / 3 + 1);
                // One is stored as a share of the tree in hand, which is kept
                // until the commit has returned; the other is handed over
                // (C++ `std::move`): given up as soon as it is stored.
                let kept;
                if n % 2 != 0 {
                    tx.upsert_subtree(&rev_key(n, 'a'), &a).unwrap();
                    tx.upsert_subtree(&rev_key(n, 'b'), &b).unwrap();
                    drop(b);
                    kept = a;
                } else {
                    tx.upsert_subtree(&rev_key(n, 'a'), &a).unwrap();
                    drop(a);
                    tx.upsert_subtree(&rev_key(n, 'b'), &b).unwrap();
                    kept = b;
                }
                if n >= WINDOW {
                    assert!(
                        tx.remove(&rev_key(n - WINDOW, 'a')).unwrap() == 0
                            && tx.remove(&rev_key(n - WINDOW, 'b')).unwrap() == 0,
                        "a revision the top root held is not there to remove"
                    );
                }
                tx.upsert(N_KEY, &u64_bytes(n + 1)).unwrap();
                tx.commit().unwrap();
                drop(kept);
            }
            n += 1;
            if let Some(ack) = &self.ack {
                // (unbuffered: in the page cache when `write` returns, which is
                // what survives the kill of a process)
                ack.lock()
                    .unwrap()
                    .write_all(&u64_bytes(n))
                    .expect("cannot report a revision");
            }
            self.revisions.fetch_add(1, SeqCst);
            throttle(self.db);
        }
    }

    fn read(&self) {
        let rs = self.db.start_read_session().unwrap();
        while !self.stop_readers.load(SeqCst) {
            verify(&rs, "a reader beside the writers", WHOLE);
            // and what a writer shared, whether or not its session still exists
            for i in 0..2 {
                let Some(shared) = self.latest_of(i) else {
                    continue;
                };
                let root = ROOT_A + i as u32;
                let mut c = rs.borrow_cursor(&shared).unwrap();
                version_of(&mut c, root, &format!("a shared version of root {root}"));
            }
            self.reads.fetch_add(1, SeqCst);
        }
    }

    /// C++ `start`, then `body` beside the running threads. (A `body` that
    /// returns must have stopped them: [`Workload::finish`].)
    fn run<R>(
        &self,
        publications: u64,
        reader_count: u32,
        body: impl FnOnce(Running<'_, '_, 'a>) -> R,
    ) -> R {
        self.writers_running.store(2, SeqCst);
        std::thread::scope(|scope| {
            let writers: Vec<_> = [ROOT_A, ROOT_B]
                .into_iter()
                .map(|root| scope.spawn(move || self.write(root, publications)))
                .collect();
            let collector = scope.spawn(|| self.collect());
            let readers: Vec<_> = (0..reader_count)
                .map(|_| scope.spawn(|| self.read()))
                .collect();
            body(Running {
                w: self,
                writers,
                collector,
                readers,
            })
        })
    }
}
struct Running<'scope, 'w, 'a> {
    w: &'w Workload<'a>,
    writers: Vec<std::thread::ScopedJoinHandle<'scope, ()>>,
    collector: std::thread::ScopedJoinHandle<'scope, ()>,
    readers: Vec<std::thread::ScopedJoinHandle<'scope, ()>>,
}
impl Running<'_, '_, '_> {
    /// The writers run to their end and their sessions are destroyed; the
    /// collector goes on until it has `least` revisions of this life, the
    /// readers a while longer.
    fn finish(self, least: u64) {
        let w = self.w;
        for writer in self.writers {
            writer.join().unwrap();
        }
        while w.revisions.load(SeqCst) < least {
            std::thread::sleep(Duration::from_millis(1));
        }
        w.stop_collector.store(true, SeqCst);
        self.collector.join().unwrap();
        let reads_then = w.reads.load(SeqCst);
        for _ in 0..30000 {
            if w.reads.load(SeqCst) >= reads_then + 4 {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        w.stop_readers.store(true, SeqCst);
        for reader in self.readers {
            reader.join().unwrap();
        }
        assert!(
            w.reads.load(SeqCst) >= reads_then + 4,
            "the readers made no progress after the writers ended"
        );
        *w.latest.lock().unwrap() = [None, None];
    }
}

/// What stands where the C++ calls `audit_clean` (see the top of the file):
/// every deferred release applied, none of them wrong.
fn settled(db: &big::Database, when: &str) -> u64 {
    assert!(
        db.wait_for_compactor(Duration::from_secs(30)).unwrap(),
        "{when}: deferred releases still pending: {:?}",
        db.release_stats().unwrap()
    );
    let stats = db.release_stats().unwrap();
    assert!(
        stats.release_errors == 0
            && stats.entries_still_shared == 0
            && stats.entries_without_location == 0,
        "{when}: a deferred release went wrong: {stats:?}"
    );
    db.object_count().unwrap()
}
/// C++ `objects`: the count once the release thread has nothing left.
fn objects(db: &big::Database) -> u64 {
    settled(db, "counting objects")
}

/// On a thread and a write session of its own, which end with the call.
fn in_session(db: &big::Database, f: impl FnOnce(&big::WriteSession) + Send) {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let ws = db.start_write_session().unwrap();
                f(&ws);
            })
            .join()
            .unwrap()
    });
}

/// With the store at rest (no session, no thread of the workload): the lineage
/// of root a moves on and is then emptied while the top root and two forks
/// hold versions of it; then the holders go, one at a time, and at the end
/// nothing is allocated.
fn isolate_and_release(db: &big::Database) {
    let start = verify_now(db, "at rest", WHOLE);
    assert!(
        !start.held.is_empty() && start.seq_a > 0 && start.seq_b > 0,
        "the store holds nothing to check"
    );
    settled(db, "with roots held as subtrees");

    // Two forks of one lineage: x takes the version root a is at, y a later one.
    in_session(db, |ws| {
        let mut tx = ws.start_transaction(FORK_X).unwrap();
        tx.upsert_subtree(b"x", &ws.get_root(ROOT_A).unwrap())
            .unwrap();
        tx.upsert(b"own", b"fork x").unwrap();
        tx.commit().unwrap();
    });
    {
        // root a is written on by a new session while a reader checks every holder
        let done = AtomicBool::new(false);
        let reads = AtomicU64::new(0);
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let rs = db.start_read_session().unwrap();
                while !done.load(SeqCst) {
                    let now = verify(&rs, "while root a moves on", WHOLE);
                    assert!(
                        now.held == start.held,
                        "a held subtree changed while its root moved on"
                    );
                    assert!(
                        now.x == Some(start.seq_a),
                        "fork x changed while its root moved on"
                    );
                    reads.fetch_add(1, SeqCst);
                }
            });
            in_session(db, |ws| {
                for k in start.seq_a + 1..=start.seq_a + 30 {
                    let mut tx = ws.start_transaction(ROOT_A).unwrap();
                    publish(&mut tx, ROOT_A, k);
                    tx.commit().unwrap();
                }
                while reads.load(SeqCst) < 3 {
                    std::thread::yield_now();
                }
            });
            done.store(true, SeqCst);
            reader.join().unwrap();
        });
    }
    in_session(db, |ws| {
        let mut tx = ws.start_transaction(FORK_Y).unwrap();
        tx.upsert_subtree(b"x", &ws.get_root(ROOT_A).unwrap())
            .unwrap();
        tx.upsert(b"own", b"fork y").unwrap();
        tx.commit().unwrap();
    });
    // The lineage's own root is emptied key by key, then dropped, by one more session.
    in_session(db, |ws| {
        {
            let mut tx = ws.start_transaction(ROOT_A).unwrap();
            let mut removed = 0;
            loop {
                let mut c = tx.snapshot_cursor().unwrap();
                if !c.seek_begin().unwrap() {
                    break;
                }
                let first = c.key().to_vec();
                drop(c);
                removed += tx.remove_range_counted(&first, ABOVE_EVERY_KEY).unwrap();
            }
            assert!(removed > 0, "root a had no keys to remove");
            tx.commit().unwrap();
        }
        let mut tx = ws.start_transaction(ROOT_A).unwrap();
        tx.primary().set_root(big::Tree::default()).unwrap();
        tx.commit().unwrap();
    });
    let behind = Expect {
        whole_window: true,
        roots_ahead: false,
    };
    let mut now = verify_now(db, "after root a moved on and was emptied", behind);
    assert!(
        now.held == start.held,
        "a held subtree changed after its root was emptied"
    );
    assert!(now.seq_a == 0, "root a is not empty");
    assert!(
        now.x == Some(start.seq_a) && now.y == Some(start.seq_a + 30),
        "the forks do not hold the two versions they took"
    );
    settled(db, "after the lineage's root was emptied");

    // Dropping one fork leaves the other, and everything else, as it was.
    let mut before = objects(db);
    for fork in [FORK_X, FORK_Y] {
        in_session(db, |ws| {
            let mut tx = ws.start_transaction(fork).unwrap();
            if fork == FORK_X {
                tx.primary().set_root(big::Tree::default()).unwrap(); // the whole fork
            } else {
                // only the subtree
                assert!(
                    tx.remove(b"x").unwrap() == 0,
                    "fork y has no subtree to remove"
                );
            }
            tx.commit().unwrap();
        });
        now = verify_now(db, &format!("after fork {fork} was dropped"), behind);
        assert!(
            now.held == start.held,
            "a held subtree changed when a fork was dropped"
        );
        assert!(
            now.x.is_none()
                && if fork == FORK_Y {
                    now.y.is_none()
                } else {
                    now.y == Some(start.seq_a + 30)
                },
            "dropping a fork did not leave the other as it was"
        );
        settled(db, &format!("after fork {fork} was dropped"));
        let after = objects(db);
        assert!(
            after < before,
            "dropping a fork released nothing ({before} then {after})"
        );
        before = after;
    }

    // The top root's holders go one at a time; the rest stay whole.
    let partial = Expect {
        whole_window: false,
        roots_ahead: false,
    };
    let mut left = start.held.clone();
    let mut rng = Rng::new(mix(seed(), 0xD0, left.len() as u64));
    while !left.is_empty() {
        let at = (rng.next() % left.len() as u64) as usize;
        let key = left.remove(at).0;
        in_session(db, |ws| {
            let mut tx = ws.start_transaction(TOP_ROOT).unwrap();
            assert!(
                tx.remove(&key).unwrap() == 0,
                "a held subtree is not there to remove"
            );
            tx.commit().unwrap();
        });
        let when = format!("after {} was removed", text(&key));
        now = verify_now(db, &when, partial);
        assert!(
            now.held == left,
            "removing one subtree changed which others are held"
        );
        if left.len() % 4 == 0 {
            settled(db, &when);
        }
    }
    in_session(db, |ws| {
        for root in [TOP_ROOT, ROOT_B, FORK_Y] {
            let mut tx = ws.start_transaction(root).unwrap();
            tx.primary().set_root(big::Tree::default()).unwrap();
            tx.commit().unwrap();
        }
    });
    settled(db, "after the last holder was removed");
    let at_end = objects(db);
    assert!(
        at_end == 0,
        "{at_end} objects are allocated after every root was dropped"
    );
}

/// What the parent compares across a close: a hash of the summary (C++
/// `report`) and, in addition, the store's object count.
fn report(scratch: &Path, s: &Summary, objects: u64) {
    let mut hash = mix(s.n, s.seq_a, s.seq_b);
    for (key, seq) in &s.held {
        hash = mix(hash, hash_bytes(key), *seq);
    }
    hash = mix(hash, s.x.unwrap_or(u64::MAX), s.y.unwrap_or(u64::MAX));
    std::fs::write(scratch.join("report"), format!("{hash} {objects}")).expect("cannot report");
}
fn read_report(scratch: &Path) -> (u64, u64) {
    let text = std::fs::read_to_string(scratch.join("report")).expect("the child reported nothing");
    let mut numbers = text.split(' ').map(|n| n.parse::<u64>().unwrap());
    (numbers.next().unwrap(), numbers.next().unwrap())
}
fn note(what: &str) {
    println!("subtree sessions: {what}");
}

// ── the audit that can be made: allocated against reachable ────────────────────

/// On a COPY of a store that was closed: one tree is made that holds every
/// root of the pattern as a subtree, the store is closed, and `sal_art_ref`'s
/// walk of that tree (every object it reaches, subtrees included, each once)
/// is compared with the number of objects allocated. Equal: nothing is
/// allocated that no root reaches (a leak), and every reachable object is
/// there.
fn audit_copy(dir: &Path) {
    let db = big::Database::open(dir, OpenMode::OpenExisting, &store_config()).unwrap();
    assert_eq!(db.recovery_performed(), big::RecoveryMode::None);
    let before = settled(&db, "the audit, at the open");
    {
        let ws = db.start_write_session().unwrap();
        let mut tx = ws.start_transaction(AUDIT_ROOT).unwrap();
        for root in [TOP_ROOT, ROOT_A, ROOT_B, FORK_X, FORK_Y] {
            let tree = ws.get_root(root).unwrap();
            assert!(
                tree.snapshot_cursor().unwrap().seek_begin().unwrap(),
                "the audit: root {root} is empty"
            );
            tx.upsert_subtree(format!("root/{root}").as_bytes(), &tree)
                .unwrap();
        }
        tx.commit().unwrap();
    }
    let with_all = settled(&db, "the audit, with every root in one tree");
    assert!(with_all > before, "the audit's tree is made of nothing");
    db.close().unwrap();

    let read = sal_art_ref::Database::open_read_only(dir).unwrap();
    let stats = read.root(AUDIT_ROOT).unwrap().stats().unwrap();
    let reachable: u64 = stats.objects.iter().sum();
    let allocated = read.allocator().control_blocks().total_allocations();
    assert_eq!(
        allocated, with_all,
        "the audit: the object count across the close"
    );
    assert!(
        allocated == reachable,
        "the audit: {allocated} objects are allocated, the roots reach {reachable} ({stats:?})"
    );
    note(&format!(
        "audit: {allocated} objects allocated, {reachable} reachable from the roots \
         ({} subtrees, {} keys)",
        stats.subtrees, stats.keys
    ));
}
fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

// ── the child ──────────────────────────────────────────────────────────────────

#[cfg(unix)]
fn kill_this_process() -> ! {
    extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    const SIGKILL: i32 = 9;
    // SAFETY: `kill(2)` with this process's own id; it takes no pointers.
    unsafe { kill(std::process::id() as i32, SIGKILL) };
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// C++ `small_tree`.
fn small_tree(ws: &big::WriteSession, gen: u64) -> big::Tree {
    let mut wt = ws
        .start_write_transaction(ws.create_temporary_tree().unwrap())
        .unwrap();
    for j in 0..40usize {
        wt.upsert(
            format!("sub/{j}").as_bytes(),
            &vec![b'a' + (gen % 26) as u8; 10 + j * 5],
        )
        .unwrap();
    }
    wt.get_tree().unwrap()
}

/// The reader-handle case, whole (C++: one child).
fn readers_descend(dir: &Path) {
    let db = big::Database::open(dir, OpenMode::CreateOnly, &store_config()).unwrap();
    const SUBTREES: u64 = 64;
    {
        let ws = db.start_write_session().unwrap();
        let mut tx = ws.start_transaction(0).unwrap();
        for j in 0..SUBTREES {
            tx.upsert_subtree(format!("s/{}", 100 + j).as_bytes(), &small_tree(&ws, j))
                .unwrap();
        }
        tx.commit().unwrap();
    }
    let stored = settled(&db, "before the readers");
    let go = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let rs = db.start_read_session().unwrap();
                while !go.load(SeqCst) {
                    std::thread::yield_now();
                }
                for _round in 0..300 {
                    let mut c = rs.create_cursor(0).unwrap();
                    let mut j = 0u64;
                    let mut ok = c.seek_begin().unwrap();
                    while ok {
                        assert!(c.is_subtree().unwrap(), "a subtree reads back as a value");
                        let handle = c.subtree().unwrap().unwrap();
                        let want = vec![b'a' + (j % 26) as u8; 10 + 7 * 5];
                        // (C++ also `handle.count_keys() == 40`: this port has
                        // no `count_keys`; the walk below counts them)
                        assert!(
                            handle.get(b"sub/7").unwrap().as_deref() == Some(&want[..]),
                            "a subtree's key does not hold its value"
                        );
                        let mut sub = handle.snapshot_cursor().unwrap();
                        let mut n = 0;
                        let mut more = sub.seek_begin().unwrap();
                        while more {
                            n += sub.value().unwrap().is_some() as u32;
                            more = sub.next().unwrap();
                        }
                        assert!(n == 40, "a walk of a subtree does not find its 40 values");
                        ok = c.next().unwrap();
                        j += 1;
                    }
                    assert!(j == SUBTREES, "the root does not hold its subtrees");
                }
            });
        }
        go.store(true, SeqCst);
    });
    let after = settled(&db, "after the readers");
    assert_eq!(after, stored, "the readers changed the number of objects");
    db.close().unwrap();
}

/// One part of a case, in a process of its own: this test binary run again by
/// [`run_child`]. `STS_STAGE` says which part; without it this does nothing.
#[test]
#[ignore = "the child process of the subtree-session tests: started by them"]
fn child() {
    let Ok(stage) = std::env::var("STS_STAGE") else {
        return;
    };
    // A failed check on any thread ends the process at once (C++ `child_fail`):
    // the other threads would otherwise wait for the one that failed.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        let _ = std::io::stderr().flush();
        std::process::exit(101);
    }));
    let scratch = PathBuf::from(std::env::var_os("STS_DIR").expect("STS_DIR"));
    let dir = scratch.join("db");
    let cfg = store_config();
    match stage.as_str() {
        // case 1, whole
        "all" => {
            expected();
            let db = big::Database::open(&dir, OpenMode::CreateOnly, &cfg).unwrap();
            {
                let w = Workload::new(&db, None);
                w.run(publications(), 2, |running| {
                    running.finish(publications() / 4)
                });
                assert!(
                    w.published[0].load(SeqCst) == publications()
                        && w.published[1].load(SeqCst) == publications(),
                    "a writer did not publish all its versions"
                );
                note(&format!(
                    "{} revisions stored, {} whole-store reads beside the writers",
                    w.revisions.load(SeqCst),
                    w.reads.load(SeqCst)
                ));
            }
            isolate_and_release(&db);
            db.close().unwrap();
        }
        // case 2: the life that builds and closes
        "build" => {
            expected();
            let db = big::Database::open(&dir, OpenMode::CreateOnly, &cfg).unwrap();
            {
                let w = Workload::new(&db, None);
                w.run(publications(), 2, |running| {
                    running.finish(publications() / 4)
                });
            }
            let summary = verify_now(&db, "before the close", WHOLE);
            report(&scratch, &summary, settled(&db, "before the close"));
            db.close().unwrap();
        }
        // case 2: a reopen that only reads and closes, then one that takes the
        // store apart
        "reopen" => {
            expected();
            let pass = env_u64("STS_PASS", 0);
            let db = big::Database::open(&dir, OpenMode::OpenExisting, &cfg).unwrap();
            assert!(
                db.health().unwrap().prior_shutdown == Some(big::PriorShutdown::Clean)
                    && db.recovery_performed() == big::RecoveryMode::None,
                "the store was not found closed, or was recovered"
            );
            let summary = verify_now(&db, "after the reopen", WHOLE);
            report(&scratch, &summary, settled(&db, "after the reopen"));
            if pass == 1 {
                isolate_and_release(&db);
            }
            db.close().unwrap();
        }
        // case 2, in place of `audit_clean` after the reopen: on a copy
        "audit" => audit_copy(&scratch.join("copy")),
        // case 3: a life that is killed with both writers, the collector and
        // the readers at work
        "death" => {
            expected();
            let life = env_u64("STS_LIFE", 0);
            let acknowledged = env_u64("STS_ACKNOWLEDGED", 0);
            let db = big::Database::open(&dir, OpenMode::CreateOrOpen, &cfg).unwrap();
            if life != 0 {
                assert!(
                    db.recovery_performed() == big::RecoveryMode::AppCrash,
                    "the store of a killed process was not recovered"
                );
                let found = verify_now(&db, &format!("after death {life}"), WHOLE);
                assert!(
                    found.n >= acknowledged,
                    "the top root is at {} revisions, {acknowledged} were acknowledged",
                    found.n
                );
                settled(&db, &format!("after death {life}"));
            }
            let ack = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(scratch.join("acks"))
                .unwrap();
            let w = Workload::new(&db, Some(ack));
            w.run(MAX_SEQ, 2, |_running| {
                let die_at = 60 + mix(seed(), life, 0) % 60;
                while w.revisions.load(SeqCst) < die_at {
                    std::thread::sleep(Duration::from_millis(1));
                }
                assert!(
                    w.writers_running.load(SeqCst) == 2,
                    "a writer ended before the death"
                );
                kill_this_process()
            })
        }
        // case 3, the last life: recovered, checked, and taken apart until
        // nothing is allocated
        "last" => {
            expected();
            let acknowledged = env_u64("STS_ACKNOWLEDGED", 0);
            let db = big::Database::open(&dir, OpenMode::OpenExisting, &cfg).unwrap();
            assert!(
                db.recovery_performed() == big::RecoveryMode::AppCrash,
                "the store of a killed process was not recovered"
            );
            let found = verify_now(&db, "after the last death", WHOLE);
            assert!(
                found.n >= acknowledged,
                "the top root is at {} revisions, {acknowledged} were acknowledged",
                found.n
            );
            settled(&db, "after the last death");
            note(&format!(
                "recovered at {} revisions ({acknowledged} acknowledged), root a at version {}, \
                 root b at {}",
                found.n, found.seq_a, found.seq_b
            ));
            isolate_and_release(&db);
            db.close().unwrap();
        }
        // case 4, whole
        "readers" => readers_descend(&dir),
        other => panic!("STS_STAGE={other}: no such stage"),
    }
}

// ── the parent ─────────────────────────────────────────────────────────────────

/// Kills the child on every way out of a test (a panic included): no process
/// is left behind.
struct Killer(Child);
impl Drop for Killer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// How a child ended (C++ `in_child`'s string): empty for success.
fn failure_of(status: ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("the child died of signal {signal}");
        }
    }
    match status.code() {
        Some(0) => String::new(),
        code => format!("the child exited with code {code:?}"),
    }
}

/// Runs stage `stage` on the store of `scratch` in a child process and waits
/// for it (it is killed when `timeout_s` passes). Returns how it ended and
/// what it wrote; its notes are printed.
fn run_child(scratch: &Path, stage: &str, env: &[(&str, u64)], timeout_s: u64) -> (String, String) {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let log_path = scratch.join(format!("{stage}-{}.log", NEXT.fetch_add(1, SeqCst)));
    let log = std::fs::File::create(&log_path).unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "child",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("STS_STAGE", stage)
        .env("STS_DIR", scratch)
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log);
    for (name, value) in env {
        command.env(name, value.to_string());
    }
    let mut child = Killer(command.spawn().expect("cannot start the child"));
    let deadline = Instant::now() + Duration::from_secs(timeout_s);
    let failure = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break failure_of(status);
        }
        if Instant::now() > deadline {
            let _ = child.0.kill();
            let _ = child.0.wait();
            break format!("the child did not finish in {timeout_s} s");
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    // (a child that died can leave the store locked for an instant after it
    // has been reaped: see `sal::wait_store_unlocked`)
    assert!(
        big::Database::wait_unlocked(&scratch.join("db"), Duration::from_secs(10)),
        "the store of the child of stage {stage} stayed locked"
    );
    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
    // (the harness's "test child ... " may stand before a note)
    for note in log
        .lines()
        .filter_map(|l| l.find("subtree sessions: ").map(|at| &l[at..]))
    {
        eprintln!("{note}");
    }
    (failure, log)
}
/// A child that must end well.
fn require_child(scratch: &Path, stage: &str, env: &[(&str, u64)], timeout_s: u64) {
    let (failure, log) = run_child(scratch, stage, env, timeout_s);
    assert!(failure.is_empty(), "stage {stage}: {failure}\n{log}");
}

/// The revisions whose commit returned, over all lives: the largest number
/// reported whole.
fn acknowledged_in(scratch: &Path) -> u64 {
    let bytes = std::fs::read(scratch.join("acks")).unwrap_or_default();
    bytes
        .chunks_exact(8)
        .map(|n| u64::from_le_bytes(n.try_into().unwrap()))
        .max()
        .unwrap_or(0)
}

#[test]
fn large_engine_roots_two_sessions_write_at_once_are_stored_as_subtrees_by_a_third() {
    let temp = Scratch::new("sts-all");
    require_child(temp.path(), "all", &[], 300);
}

#[test]
fn large_engine_subtrees_taken_from_other_sessions_roots_are_there_after_a_clean_close() {
    let temp = Scratch::new("sts-reopen");
    let scratch = temp.path();
    let dir = scratch.join("db");
    require_child(scratch, "build", &[], 300);
    let before = read_report(scratch);
    assert!(big::Database::closed_cleanly(&dir));

    // (in place of the C++ audit after the reopen: allocated against
    // reachable, on a copy of the store as it was closed)
    copy_dir(&dir, &scratch.join("copy"));
    require_child(scratch, "audit", &[], 300);

    // Twice: a reopen that only reads and closes, then one that takes the store apart.
    for pass in 0..2 {
        std::fs::remove_file(scratch.join("report")).unwrap();
        require_child(scratch, "reopen", &[("STS_PASS", pass)], 300);
        let after = read_report(scratch);
        assert_eq!(
            after.0, before.0,
            "pass {pass}: what the store holds across a clean close"
        );
        assert_eq!(
            after.1, before.1,
            "pass {pass}: the object count across a clean close"
        );
        assert!(big::Database::closed_cleanly(&dir));
    }
}

#[test]
#[cfg(unix)]
fn large_engine_subtrees_taken_from_other_sessions_roots_survive_the_death_of_the_process() {
    let temp = Scratch::new("sts-death");
    let scratch = temp.path();
    let dir = scratch.join("db");
    let deaths = env_u64("STS_DEATHS", 2).min(3); // (MAX_SEQ)
    let mut acknowledged = 0; // revisions whose commit returned, over all lives
    for life in 0..deaths {
        let (failure, log) = run_child(
            scratch,
            "death",
            &[("STS_LIFE", life), ("STS_ACKNOWLEDGED", acknowledged)],
            300,
        );
        assert!(
            failure == "the child died of signal 9",
            "life {life}: {failure:?}\n{log}"
        );
        acknowledged = acknowledged.max(acknowledged_in(scratch));
        assert!(acknowledged > 0);
        assert!(!big::Database::closed_cleanly(&dir));
    }
    require_child(scratch, "last", &[("STS_ACKNOWLEDGED", acknowledged)], 300);
}

#[test]
fn large_engine_reader_threads_descend_into_subtrees_through_their_cursors_handle() {
    let temp = Scratch::new("sts-readers");
    require_child(temp.path(), "readers", &[], 120);
}
