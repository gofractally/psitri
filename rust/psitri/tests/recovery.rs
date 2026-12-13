//! Recovery through the public interface: a process that writes through
//! `psitri::engines::big` is killed at a random moment, and the store it
//! leaves is opened again with `big::Database::open`.
//!
//! The writer is a child process (this test binary run again as
//! `child_writer`): two threads, each with its own write session, each
//! applying a deterministic stream of transactions to its own root, a
//! function of the seed and the root alone ([`Workload`]). After a commit
//! returns, its number is appended to that root's log: a number in the log is
//! a commit the writer was told is done. The store is opened with
//! `checksum_on_commit` on, as the node opens it whenever it syncs. The parent
//! kills the child (`SIGKILL`) after a random delay.
//!
//! What must hold afterwards:
//!
//! * `Database::open` succeeds, and the recovery it ran is the one the C++
//!   open runs by default for a process that died while the system went on:
//!   `app_crash`;
//! * each root is the tree of commit `R`, where `R` is the last commit
//!   acknowledged for it or the one after (published, not yet acknowledged
//!   when the process died), in full: every key and value of the workload's
//!   model after `R` commits and nothing else;
//! * a write session works on the recovered store, and it closes cleanly;
//! * the C++ `--verify` accepts the result: read as expected, read again
//!   after its `full_verify`, and as many objects allocated as reachable.
//!
//! Then the choices of `recovery_mode` on a store that was closed: none runs
//! none; `app_crash`, `power_loss` and `full_verify` run when asked for;
//! a read-only open of a store that was not closed is refused.
//!
//! `PSITRI_CRASH_ITERATIONS` scales the number of kills (default 1: 12 kills
//! over 3 seeds, 9 with `sync_mode` fsync and 3 with none);
//! `PSITRI_CRASH_SEEDS` sets the seeds.
mod common;

use common::*;
use psitri::prelude::*;
use psitri::{big, Error, OpenMode, SyncMode};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const ROOTS: [u32; 2] = [0, 3];

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

/// One root's stream of transactions.
struct Workload(Rng);
enum Op {
    Put(Vec<u8>, Vec<u8>),
    Del(Vec<u8>),
    DelRange(Vec<u8>, Vec<u8>),
}
impl Workload {
    fn new(seed: u64, root: u32) -> Workload {
        Workload(Rng::new(seed * 7919 + root as u64))
    }
    fn key(&mut self) -> Vec<u8> {
        if self.0.below(8) < 7 {
            return (self.0.below(8_000) as u32).to_be_bytes().to_vec();
        }
        let mut k = vec![b'L'; 150 + self.0.below(200) as usize];
        k.extend_from_slice(&(self.0.below(200) as u32).to_be_bytes());
        k
    }
    /// One transaction: its operations, and whether it commits.
    fn transaction(&mut self) -> (Vec<Op>, bool) {
        let n = 1 + self.0.below(24);
        let mut ops = Vec::new();
        for _ in 0..n {
            let key = self.key();
            match self.0.below(20) {
                0..=13 => {
                    let len = if self.0.below(12) == 0 {
                        2_000 + self.0.below(4_000)
                    } else {
                        self.0.below(120)
                    };
                    let fill = self.0.next() as u8;
                    ops.push(Op::Put(key, vec![fill; len as usize]));
                }
                14..=18 => ops.push(Op::Del(key)),
                _ => {
                    let mut upper = key.clone();
                    *upper.last_mut().unwrap() = upper.last().unwrap().saturating_add(3);
                    ops.push(Op::DelRange(key, upper));
                }
            }
        }
        (ops, self.0.below(8) != 0)
    }
    fn model_after(seed: u64, root: u32, commits: u64) -> Model {
        let mut w = Workload::new(seed, root);
        let mut model = Model::new();
        let mut done = 0;
        while done < commits {
            let (ops, commit) = w.transaction();
            if !commit {
                continue;
            }
            for op in ops {
                match op {
                    Op::Put(k, v) => {
                        model.insert(k, v);
                    }
                    Op::Del(k) => {
                        model.remove(&k);
                    }
                    Op::DelRange(low, high) => {
                        let doomed: Vec<Vec<u8>> =
                            model.range(low..high).map(|(k, _)| k.clone()).collect();
                        for k in doomed {
                            model.remove(&k);
                        }
                    }
                }
            }
            done += 1;
        }
        model
    }
}

/// The node's configuration (`psitriStorage.cpp`): no read cache, nothing
/// pinned, and commit checksums whenever commits are synced. (Here they are
/// on also without a sync, to have them written in both.)
fn config(sync: &str) -> big::Config {
    let mut cfg = big::Config::default();
    cfg.set_sync_mode(if sync == "fsync" {
        SyncMode::Fsync
    } else {
        SyncMode::None
    });
    cfg.checksum_on_commit = 1;
    cfg.enable_read_cache = 0;
    cfg.max_pinned_cache_size_mb = 0;
    cfg
}

/// The child: runs the workload until it is killed, or for two minutes (it
/// then closes cleanly). Run only by the tests below, through the environment.
#[test]
#[ignore = "the writer process of the recovery tests: started by them"]
fn child_writer() {
    let Some(dir) = std::env::var_os("PSITRI_CRASH_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let seed = env_u64("PSITRI_CRASH_SEED", 1);
    let sync = std::env::var("PSITRI_CRASH_SYNC").unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(120);
    let db = big::Database::open(&dir.join("db"), OpenMode::CreateOrOpen, &config(&sync)).unwrap();
    std::thread::scope(|scope| {
        for root in ROOTS {
            let (db, dir) = (&db, &dir);
            scope.spawn(move || {
                // (unbuffered: a line is in the page cache when `write` returns,
                // which is what survives the kill of a process)
                let mut log = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join(format!("acked-{root}.log")))
                    .unwrap();
                let ws = db.start_write_session().unwrap();
                let mut w = Workload::new(seed, root);
                let mut done = 0;
                while Instant::now() < deadline {
                    let (ops, commit) = w.transaction();
                    let mut tx = ws.start_transaction(root).unwrap();
                    for op in &ops {
                        match op {
                            Op::Put(k, v) => tx.upsert(k, v).unwrap(),
                            Op::Del(k) => {
                                tx.remove(k).unwrap();
                            }
                            Op::DelRange(low, high) => {
                                tx.remove_range_counted(low, high).unwrap();
                            }
                        }
                    }
                    if !commit {
                        tx.abort().unwrap();
                        continue;
                    }
                    let version = tx.commit_versioned().unwrap();
                    done += 1;
                    assert_eq!(version, done, "the commit's number");
                    log.write_all(format!("{done}\n").as_bytes()).unwrap();
                }
            });
        }
    });
    db.close().unwrap();
}

/// Kills the child on every way out of a test (a panic included): no process
/// is left behind.
struct Killer(Child);
impl Killer {
    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
impl Drop for Killer {
    fn drop(&mut self) {
        self.kill();
    }
}

/// The last commit acknowledged in a root's log (0 if none): the last
/// complete line.
fn last_acked(dir: &Path, root: u32) -> u64 {
    let text = std::fs::read_to_string(dir.join(format!("acked-{root}.log"))).unwrap_or_default();
    let complete = match text.rfind('\n') {
        Some(end) => &text[..end],
        None => "",
    };
    complete
        .lines()
        .next_back()
        .map_or(0, |l| l.trim().parse().expect("a commit number"))
}

/// Starts the writer on `<dir>/db`, lets each root acknowledge a commit, kills
/// it after a random further delay, and returns the last commit acknowledged
/// for each root.
fn run_and_kill(dir: &Path, seed: u64, sync: &str, r: &mut Rng, what: &str) -> Vec<u64> {
    std::fs::create_dir_all(dir).unwrap();
    let out = std::fs::File::create(dir.join("writer.log")).unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_writer", "--ignored", "--nocapture"])
        .env("PSITRI_CRASH_DIR", dir)
        .env("PSITRI_CRASH_SEED", seed.to_string())
        .env("PSITRI_CRASH_SYNC", sync)
        .stdin(Stdio::null())
        .stdout(out.try_clone().unwrap())
        .stderr(out)
        .spawn();
    let mut child =
        Killer(child.unwrap_or_else(|e| panic!("{what}: cannot start the writer: {e}")));
    let started = Instant::now();
    while ROOTS.iter().any(|&root| last_acked(dir, root) == 0) {
        if let Some(status) = child.0.try_wait().unwrap() {
            let log = std::fs::read_to_string(dir.join("writer.log")).unwrap_or_default();
            panic!("{what}: the writer ended by itself ({status}):\n{log}");
        }
        assert!(
            started.elapsed() < Duration::from_secs(90),
            "{what}: the writer acknowledged nothing in 90 s"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let delay = match r.below(5) {
        0 => r.below(20),
        1 => r.below(200),
        2 | 3 => r.below(1500),
        _ => 1500 + r.below(2500),
    };
    std::thread::sleep(Duration::from_millis(delay));
    child.kill();
    // (the dead writer's lock can outlive it by an instant: see
    // `sal::wait_store_unlocked`. Found on Linux, where the read-only open
    // below was refused as locked in most runs.)
    assert!(
        big::Database::wait_unlocked(&dir.join("db"), Duration::from_secs(10)),
        "{what}: the store of a killed writer stayed locked"
    );
    assert!(
        !big::Database::closed_cleanly(&dir.join("db")),
        "{what}: a killed writer left a store marked clean"
    );
    ROOTS.iter().map(|&root| last_acked(dir, root)).collect()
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
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ *b as u64).wrapping_mul(0x100_0000_01b3)
    })
}
fn write_expected(file: &Path, roots: &BTreeMap<u32, Model>) {
    let mut out = String::from("shape rust-recovery seed 0\n");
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

fn seeds_of() -> Vec<u64> {
    match std::env::var("PSITRI_CRASH_SEEDS") {
        Ok(s) => s.split(',').map(|n| n.trim().parse().unwrap()).collect(),
        Err(_) => vec![1, 2, 3],
    }
}

#[test]
fn a_killed_writer_is_recovered_by_open() {
    let gen = generator();
    if gen.is_none() {
        skipped("recovery: the C++ verification of the recovered stores");
    }
    let kills_per_seed = 4 * env_u64("PSITRI_CRASH_ITERATIONS", 1);
    let (mut kills, mut ahead, mut commits_seen, mut grown) = (0, 0, 0u64, 0);
    for seed in seeds_of() {
        let mut r = Rng::new(seed * 31 + 5);
        for kill in 0..kills_per_seed {
            // one kill in four leaves a store that does not sync its commits
            let sync = if kill % 4 == 3 { "none" } else { "fsync" };
            let what = format!("seed {seed} kill {kill} ({sync})");
            let temp = Scratch::new(&format!("recovery-{seed}-{kill}"));
            let dir = temp.path();
            let acked = run_and_kill(dir, seed, sync, &mut r, &what);
            kills += 1;

            // a read-only open does not recover, and says so
            match big::Database::open(&dir.join("db"), OpenMode::ReadOnly, &config(sync)) {
                Err(Error::NotCleanlyClosed { .. }) => {}
                other => panic!(
                    "{what}: a read-only open of a killed store: {:?}",
                    other.err()
                ),
            }

            let db = big::Database::open(&dir.join("db"), OpenMode::OpenExisting, &config(sync))
                .unwrap_or_else(|e| panic!("{what}: open after the kill: {e}"));
            assert_eq!(
                db.recovery_performed(),
                big::RecoveryMode::AppCrash,
                "{what}"
            );
            assert_eq!(db.runtime_config().unwrap().checksum_on_commit, 1);
            let mut roots = BTreeMap::new();
            {
                let rs = db.start_read_session().unwrap();
                for (&root, &acked) in ROOTS.iter().zip(&acked) {
                    let (tree, version) = rs.get_root_versioned(root).unwrap();
                    assert!(
                        version == acked || version == acked + 1,
                        "{what}: root {root} is at commit {version}, {acked} were acknowledged"
                    );
                    ahead += (version == acked + 1) as u64;
                    commits_seen += version;
                    let model = Workload::model_after(seed, root, version);
                    require_same_scan(tree.snapshot_cursor().unwrap(), &model);
                    roots.insert(root, model);
                }
            }
            grown += (db.usage().unwrap().size_bytes > 2 * 32 * 1024 * 1024) as u64;
            // the recovered store is written to again, by both roots' writers
            {
                let ws = db.start_write_session().unwrap();
                for (root, model) in roots.iter_mut() {
                    let mut tx = ws.start_transaction(*root).unwrap();
                    tx.upsert(b"after the recovery", b"written").unwrap();
                    tx.commit().unwrap();
                    model.insert(b"after the recovery".to_vec(), b"written".to_vec());
                }
            }
            db.close()
                .unwrap_or_else(|e| panic!("{what}: close after the recovery: {e}"));
            assert!(big::Database::closed_cleanly(&dir.join("db")));

            if let Some(gen) = &gen {
                let expected = dir.join("expected.txt");
                write_expected(&expected, &roots);
                if std::env::var_os("PSITRI_CRASH_COPY").is_some() {
                    // for looking into a failure: the store as the C++ is given
                    // it (its `--verify` rewrites the control blocks)
                    let status = Command::new("cp")
                        .arg("-R")
                        .arg(dir.join("db"))
                        .arg(dir.join("db.before-verify"))
                        .status()
                        .unwrap();
                    assert!(status.success());
                }
                let out = run_generator(
                    gen,
                    &[
                        "--verify",
                        dir.join("db").to_str().unwrap(),
                        expected.to_str().unwrap(),
                    ],
                    &dir.join("log"),
                    &what,
                );
                let line = out
                    .lines()
                    .find(|l| l.starts_with("objects "))
                    .expect("an object count");
                let counts: Vec<u64> = line
                    .split(' ')
                    .skip(1)
                    .map(|n| n.parse().unwrap())
                    .collect();
                assert_eq!(
                    counts[0], counts[1],
                    "{what}: objects allocated and objects reachable"
                );
            }
        }
    }
    eprintln!(
        "{kills} kills: every root at its last acknowledged commit or the one after ({ahead} of \
         {} roots were one ahead); {commits_seen} commits recovered in all; {grown} stores had \
         grown beyond two segments",
        kills * ROOTS.len() as u64
    );
}

#[test]
fn the_recovery_modes_of_open() {
    let temp = Scratch::new("recovery-modes");
    let dir = temp.path().join("db");
    let cfg = config("fsync");
    let mut model = Model::new();
    {
        let db = big::Database::open(&dir, OpenMode::CreateOnly, &cfg).unwrap();
        assert_eq!(db.recovery_performed(), big::RecoveryMode::None);
        let ws = db.start_write_session().unwrap();
        let mut rng = Rng::new(9);
        for _ in 0..20 {
            let mut tx = ws.start_transaction(0).unwrap();
            for _ in 0..200 {
                let (key, value) = (random_key(&mut rng), random_value(&mut rng));
                tx.upsert(&key, &value).unwrap();
                model.insert(key, value);
            }
            tx.commit().unwrap();
        }
        drop(ws);
        // every object gets a checksum: what `full_verify` verifies
        db.compact_now(0).unwrap();
        db.close().unwrap();
    }
    let options = |recovery| big::OpenOptions {
        recovery,
        compactor: true,
    };
    // closed cleanly: the default runs nothing, and each recovery runs when
    // it is asked for (C++ `open(dir, mode, cfg, recovery)`)
    for mode in [
        big::RecoveryMode::None,
        big::RecoveryMode::DeferredCleanup,
        big::RecoveryMode::AppCrash,
        big::RecoveryMode::PowerLoss,
        big::RecoveryMode::FullVerify,
        big::RecoveryMode::None,
    ] {
        let db = big::Database::open_with(&dir, OpenMode::OpenExisting, &cfg, options(mode))
            .unwrap_or_else(|e| panic!("{mode:?}: {e}"));
        assert_eq!(db.recovery_performed(), mode);
        let rs = db.start_read_session().unwrap();
        require_same_scan(rs.create_cursor(0).unwrap(), &model);
        drop(rs);
        db.close().unwrap();
        assert!(big::Database::closed_cleanly(&dir));
    }
    // a read-only open takes no recovery and changes nothing
    {
        let db = big::Database::open_with(
            &dir,
            OpenMode::ReadOnly,
            &cfg,
            options(big::RecoveryMode::FullVerify),
        )
        .unwrap();
        assert_eq!(db.recovery_performed(), big::RecoveryMode::None);
        require_same_scan(
            db.start_read_session().unwrap().create_cursor(0).unwrap(),
            &model,
        );
    }
}
