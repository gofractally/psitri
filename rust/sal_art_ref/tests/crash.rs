//! Crash recovery: a writer process is killed at a random moment and the store
//! it leaves is opened again.
//!
//! The writer is a child process (this test binary run again as
//! `child_writer`, or the C++ generator's `--crash-writer`) that applies one
//! deterministic stream of transactions to root 0, a function of the seed alone
//! ([`CrashWorkload`], the same in `psitri_interop_gen.cpp`). After each commit
//! returns it appends the commit's number to `acked.log` and fsyncs the log: a
//! number in the log is a commit the writer was told is done. The parent kills
//! it (`SIGKILL`) after a random delay.
//!
//! What must hold afterwards, whoever recovers:
//!
//! * the store opens, and the recovery that ran is the one the shutdown record
//!   calls for (`app_crash`: the process stopped, the system did not);
//! * root 0 is the tree of commit `R`, where `R` is the last acknowledged commit
//!   or the one after it (a commit that was published and not yet acknowledged
//!   when the process died), in full: every key and value of the workload's
//!   model after `R` commits, and nothing else;
//! * no object is left that the root does not reach (objects allocated =
//!   objects reachable);
//! * the C++ `--verify` accepts the store after a Rust recovery.
//!
//! Directions: Rust writer, Rust recovery (then the C++ verifies); Rust writer,
//! C++ recovery; C++ writer, Rust recovery. And a simulated power loss on a
//! store that syncs its commits (`sync_mode` fsync): the control blocks are
//! overwritten with garbage, the root record is put back to "never committed",
//! and everything behind each segment's last sync header is overwritten with
//! garbage; both the Rust and the C++ must rebuild the same tree from what the
//! commits flushed.
//!
//! `PSITRI_CRASH_ITERATIONS` scales the number of kills (default 1: 39 kills
//! over 3 seeds: 15 Rust to Rust, 9 Rust to C++, 9 C++ to Rust, 6 power losses);
//! `PSITRI_CRASH_SEEDS` sets the seeds.
mod common;
use common::*;
use sal_art_ref::{
    default_config, Database, OpenMode, OpenOptions, RecoveryMode, RuntimeConfig, SyncType,
};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

/// The crash workload (`crash_workload` in psitri_interop_gen.cpp).
struct CrashWorkload {
    r: Rng,
    /// One value in `big` is of 2,000 to 6,000 bytes: 4 for an even seed
    /// (megabytes a second: segments fill and the compactor works), else 50.
    big: u64,
}
enum Op {
    Put(Vec<u8>, Vec<u8>),
    Del(Vec<u8>),
}
impl CrashWorkload {
    fn new(seed: u64) -> Self {
        CrashWorkload {
            r: Rng::new(seed),
            big: if seed % 2 == 0 { 4 } else { 50 },
        }
    }
    fn key(&mut self) -> Vec<u8> {
        if self.r.below(8) < 7 {
            return (self.r.below(20_000) as u32).to_be_bytes().to_vec();
        }
        let mut k = vec![b'L'; 150 + self.r.below(200) as usize];
        k.extend_from_slice(&(self.r.below(300) as u32).to_be_bytes());
        k
    }
    /// One transaction: its operations, and whether it commits.
    fn transaction(&mut self) -> (Vec<Op>, bool) {
        let n = 1 + self.r.below(30);
        let mut ops = Vec::with_capacity(n as usize);
        for _ in 0..n {
            if self.r.below(100) < 72 {
                let k = self.key();
                let vlen = if self.r.below(self.big) == 0 {
                    2000 + self.r.below(4000)
                } else {
                    self.r.below(100)
                };
                let v = self.r.bytes(vlen as usize);
                ops.push(Op::Put(k, v));
            } else {
                ops.push(Op::Del(self.key()));
            }
        }
        (ops, self.r.below(10) != 0)
    }
    /// What root 0 holds after `commits` commits.
    fn model_after(seed: u64, commits: u64) -> BTreeMap<Vec<u8>, Vec<u8>> {
        let mut w = CrashWorkload::new(seed);
        let mut m = BTreeMap::new();
        let mut done = 0;
        while done < commits {
            let (ops, commit) = w.transaction();
            if !commit {
                continue;
            }
            for op in ops {
                match op {
                    Op::Put(k, v) => {
                        m.insert(k, v);
                    }
                    Op::Del(k) => {
                        m.remove(&k);
                    }
                }
            }
            done += 1;
        }
        m
    }
}

fn config(sync: &str) -> RuntimeConfig {
    let mut cfg = default_config();
    cfg.sync_mode = match sync {
        "fsync" => SyncType::Fsync,
        "msync" => SyncType::MsyncSync,
        _ => SyncType::None,
    } as i32;
    cfg
}

/// The child: runs the workload until it is killed, or until it has made the
/// commits it was asked for, or for two minutes (it then closes cleanly). Run
/// only by the tests below, through the environment.
#[test]
#[ignore = "the writer process of the crash tests: started by them"]
fn child_writer() {
    let Some(dir) = std::env::var_os("PSITRI_CRASH_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let seed = env_u64("PSITRI_CRASH_SEED", 1);
    let commits = env_u64("PSITRI_CRASH_COMMITS", 1_000_000);
    let sync = std::env::var("PSITRI_CRASH_SYNC").unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("acked.log"))
        .unwrap();
    let db = Database::open_with(dir.join("db"), OpenMode::CreateOrOpen, config(&sync)).unwrap();
    let mut ws = db.start_write_session().unwrap();
    let mut w = CrashWorkload::new(seed);
    let mut done = 0;
    while done < commits && Instant::now() < deadline {
        let (ops, commit) = w.transaction();
        let mut tx = ws.start_transaction(0).unwrap();
        for op in &ops {
            match op {
                Op::Put(k, v) => tx.upsert(k, v).unwrap(),
                Op::Del(k) => {
                    tx.remove(k).unwrap();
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
        // acknowledged: durable in the log before anything else is done
        writeln!(log, "{done}").unwrap();
        // fsync(2), as the C++ writer's log: `File::sync_all` is F_FULLFSYNC on
        // macOS, at a few commits a second
        {
            use std::os::unix::io::AsRawFd;
            // SAFETY: fsync on a descriptor this function owns.
            assert_eq!(
                unsafe { libc::fsync(log.as_raw_fd()) },
                0,
                "fsync of the log"
            );
        }
    }
    ws.finish().unwrap();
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

enum Writer {
    Rust,
    Cpp(PathBuf),
}

/// The last commit acknowledged in the log (0 if none): the last complete line.
fn last_acked(dir: &Path) -> u64 {
    let text = std::fs::read_to_string(dir.join("acked.log")).unwrap_or_default();
    let complete = match text.rfind('\n') {
        Some(end) => &text[..end],
        None => "",
    };
    complete
        .lines()
        .next_back()
        .map_or(0, |l| l.trim().parse().expect("a commit number"))
}

/// Starts a writer on `<dir>/db`, lets it acknowledge at least one commit, kills
/// it after a random further delay, and returns the last commit it acknowledged.
fn run_and_kill(
    dir: &Path,
    writer: &Writer,
    seed: u64,
    sync: &str,
    r: &mut Rng,
    what: &str,
) -> u64 {
    std::fs::create_dir_all(dir).unwrap();
    let out = std::fs::File::create(dir.join("writer.log")).unwrap();
    let child = match writer {
        Writer::Rust => Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child_writer", "--ignored", "--nocapture"])
            .env("PSITRI_CRASH_DIR", dir)
            .env("PSITRI_CRASH_SEED", seed.to_string())
            .env("PSITRI_CRASH_SYNC", sync)
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .spawn(),
        Writer::Cpp(gen) => Command::new(gen)
            .args([
                "--crash-writer",
                dir.to_str().unwrap(),
                &seed.to_string(),
                sync,
                "1000000",
            ])
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .spawn(),
    };
    let mut child =
        Killer(child.unwrap_or_else(|e| panic!("{what}: cannot start the writer: {e}")));
    let started = Instant::now();
    while last_acked(dir) == 0 {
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
    // from "just after the first commit" to a second and a half of commits,
    // compaction and segment turnover
    let delay = match r.below(5) {
        0 => r.below(20),
        1 => r.below(200),
        2 | 3 => r.below(1500),
        _ => 1500 + r.below(2500),
    };
    std::thread::sleep(Duration::from_millis(delay));
    child.kill();
    // (the dead writer's lock can outlive it by an instant)
    assert!(
        sal::wait_store_unlocked(&dir.join("db"), Duration::from_secs(10)),
        "{what}: the store of a killed writer stayed locked"
    );
    assert!(
        sal::shutdown_record::read(&dir.join("db")) != sal::shutdown_record::ShutdownState::Clean,
        "{what}: a killed writer left a store marked clean"
    );
    last_acked(dir)
}

/// The commit root 0's record names, read from the `roots` file without opening
/// the store. A record whose check word does not match is one whose exchange
/// was interrupted (the number and the check word are stored before the tree):
/// the tree is the commit before.
fn root_commit_in_file(db: &Path) -> u64 {
    let bytes = std::fs::read(db.join("roots")).unwrap();
    let word = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
    let (tree, version, check) = (word(0), word(8), word(16));
    if sal::allocator::root_object_check(tree, version) == check {
        version
    } else {
        version - 1
    }
}

fn expected_of(seed: u64, model: &BTreeMap<Vec<u8>, Vec<u8>>) -> Expected {
    let mut e = Expected {
        shape: "crash".into(),
        seed,
        ..Default::default()
    };
    e.roots.insert(
        0,
        model
            .iter()
            .map(|(k, v)| (k.clone(), Val::Bytes(v.clone())))
            .collect(),
    );
    e
}

/// Opens the killed store with the Rust (recovery as `requested`), checks it
/// against the workload's model, and closes it. Returns the commit it holds.
fn rust_recovers(
    dir: &Path,
    seed: u64,
    sync: &str,
    acked: u64,
    requested: RecoveryMode,
    ran: RecoveryMode,
    what: &str,
) -> u64 {
    let db = Database::open_with_options(
        dir.join("db"),
        OpenMode::OpenExisting,
        config(sync),
        OpenOptions {
            recovery: requested,
            ..Default::default()
        },
    )
    .unwrap_or_else(|e| panic!("{what}: recovery failed: {e}"));
    assert_eq!(
        db.recovery_performed(),
        ran,
        "{what}: the recovery that ran"
    );
    let commit;
    {
        let mut rs = db.start_read_session();
        let (snapshot, version) = rs.snapshot_versioned(0).unwrap();
        commit = version;
        assert!(
            version == acked || version == acked + 1,
            "{what}: the store holds commit {version}; {acked} were acknowledged"
        );
        let model = CrashWorkload::model_after(seed, version);
        let reachable;
        {
            let tree = rs.snapshot_tree(&snapshot).unwrap();
            let mut c = tree.cursor();
            let mut more = c.seek_begin().unwrap();
            for (k, v) in &model {
                assert!(
                    more,
                    "{what}: commit {version}: the tree ends before {}",
                    hex(k)
                );
                assert_eq!(hex(c.key()), hex(k), "{what}: commit {version}: key");
                assert_eq!(
                    c.value().unwrap().as_deref(),
                    Some(v.as_slice()),
                    "{what}: commit {version}: value of {}",
                    hex(k)
                );
                more = c.next().unwrap();
            }
            assert!(
                !more,
                "{what}: commit {version}: the tree holds more than was committed"
            );
            reachable = tree.stats().unwrap().objects.iter().sum::<u64>();
        }
        // nothing is left of the transaction that was in flight, of the dead
        // process's snapshots, or of a compaction that was under way
        let allocated = db.allocator().control_blocks().total_allocations();
        assert_eq!(
            allocated, reachable,
            "{what}: objects allocated after recovery against objects the root reaches"
        );
        rs.release_snapshot(snapshot).unwrap();
        rs.finish().unwrap();
    }
    // and it is a store that can be written again
    {
        let mut ws = db.start_write_session().unwrap();
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"after the crash", b"written").unwrap();
        tx.abort().unwrap();
        ws.finish().unwrap();
    }
    db.close().unwrap();
    commit
}

/// How the killed writer left the store: megabytes of segments, and how many
/// segments had been handed out more than once (the compactor had emptied them
/// and they were in use again): the provider's sequence counter against the
/// number of segments in the file.
fn store_at_kill(db: &Path) -> String {
    use std::os::unix::fs::FileExt;
    let segments = std::fs::metadata(db.join("segs")).unwrap().len() >> 25;
    let header = std::fs::File::open(db.join("header")).unwrap();
    let mut word = [0u8; 4];
    header
        .read_exact_at(
            &mut word,
            sal::mapped_memory::allocator_state::provider::NEXT_ALLOC_SEQ as u64,
        )
        .unwrap();
    let handed_out = u32::from_le_bytes(word) as u64;
    RECYCLED.fetch_add(
        handed_out.saturating_sub(segments),
        std::sync::atomic::Ordering::Relaxed,
    );
    format!(
        "{} MiB of segments, {} segment(s) reused",
        segments * 32,
        handed_out.saturating_sub(segments)
    )
}
/// Segments reused before a kill, over all kills of this run of the tests.
static RECYCLED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn seeds_of() -> Vec<u64> {
    match std::env::var("PSITRI_CRASH_SEEDS") {
        Ok(s) => s.split(',').map(|x| x.trim().parse().unwrap()).collect(),
        Err(_) => vec![1, 2, 3],
    }
}
fn iterations(base: u64) -> u64 {
    base * env_u64("PSITRI_CRASH_ITERATIONS", 1)
}

/// Rust writer killed, Rust recovery, then the C++ `--verify`.
#[test]
fn a_killed_rust_writer_is_recovered_by_the_rust() {
    let gen = generator();
    if gen.is_none() {
        skipped("the C++ verification after a Rust recovery");
    }
    let mut kills = 0;
    for seed in seeds_of() {
        let mut r = Rng::new(seed ^ 0xC4A5);
        for i in 0..iterations(5) {
            // most with fsync (what an acknowledged commit means there); some
            // without any sync (more commits, more compaction under the kill)
            let sync = if i % 5 == 4 { "none" } else { "fsync" };
            let what = format!("rust writer, rust recovery: seed {seed} kill {i} ({sync})");
            let scratch = Scratch::new(&format!("crash-rr-{seed}-{i}"));
            let dir = scratch.path();
            let wseed = seed * 1000 + i; // (every other one is the heavy workload)
            let acked = run_and_kill(dir, &Writer::Rust, wseed, sync, &mut r, &what);
            let left = store_at_kill(&dir.join("db"));
            let commit = rust_recovers(
                dir,
                wseed,
                sync,
                acked,
                RecoveryMode::None,
                RecoveryMode::AppCrash,
                &what,
            );
            kills += 1;
            if let Some(gen) = &gen {
                let model = CrashWorkload::model_after(wseed, commit);
                write_expected(&dir.join("expected.txt"), &expected_of(seed, &model));
                cpp_verify(gen, dir, &what);
            }
            eprintln!("{what}: {acked} acknowledged, commit {commit} recovered ({left})");
        }
    }
    eprintln!(
        "rust writer, rust recovery: {kills} kills; segments reused before a kill, in all: {}",
        RECYCLED.load(std::sync::atomic::Ordering::Relaxed)
    );
}

/// Rust writer killed, C++ recovery (`recovery_mode::none`: what the shutdown
/// record says, here `app_crash`), then the C++ `--verify`.
#[test]
fn a_killed_rust_writer_is_recovered_by_the_cpp() {
    let Some(gen) = generator() else {
        skipped("C++ recovery of a killed Rust writer's store");
        return;
    };
    for seed in seeds_of() {
        let mut r = Rng::new(seed ^ 0xC991);
        for i in 0..iterations(3) {
            let sync = if i % 3 == 2 { "none" } else { "fsync" };
            let what = format!("rust writer, C++ recovery: seed {seed} kill {i} ({sync})");
            let scratch = Scratch::new(&format!("crash-rc-{seed}-{i}"));
            let dir = scratch.path();
            let wseed = seed * 1000 + i;
            let acked = run_and_kill(dir, &Writer::Rust, wseed, sync, &mut r, &what);
            let left = store_at_kill(&dir.join("db"));
            let commit = root_commit_in_file(&dir.join("db"));
            assert!(
                commit == acked || commit == acked + 1,
                "{what}: the roots file names commit {commit}; {acked} were acknowledged"
            );
            let model = CrashWorkload::model_after(wseed, commit);
            write_expected(&dir.join("expected.txt"), &expected_of(seed, &model));
            let out = run_generator(
                &gen,
                &[
                    "--recover",
                    dir.join("db").to_str().unwrap(),
                    dir.join("expected.txt").to_str().unwrap(),
                    "auto",
                    sync,
                ],
                dir,
                &what,
            );
            assert!(
                out.starts_with("recovered app_crash ") && out.trim().ends_with("was_clean 0"),
                "{what}: {out}"
            );
            // what the C++ recovery left is clean: allocated = reachable
            cpp_verify(&gen, dir, &what);
            // and the Rust reads it
            let db = Database::open_read_only(dir.join("db")).unwrap();
            check_database(&what, &db, &expected_of(seed, &model));
            eprintln!(
                "{what}: {acked} acknowledged, commit {commit} recovered ({left}): {}",
                out.trim()
            );
        }
    }
}

/// C++ writer killed, Rust recovery, then the C++ `--verify`.
#[test]
fn a_killed_cpp_writer_is_recovered_by_the_rust() {
    let Some(gen) = generator() else {
        skipped("Rust recovery of a killed C++ writer's store");
        return;
    };
    for seed in seeds_of() {
        let mut r = Rng::new(seed ^ 0x0CC7);
        for i in 0..iterations(3) {
            let sync = if i % 3 == 2 { "none" } else { "fsync" };
            let what = format!("C++ writer, rust recovery: seed {seed} kill {i} ({sync})");
            let scratch = Scratch::new(&format!("crash-cr-{seed}-{i}"));
            let dir = scratch.path();
            let wseed = seed * 1000 + i;
            let acked = run_and_kill(dir, &Writer::Cpp(gen.clone()), wseed, sync, &mut r, &what);
            let left = store_at_kill(&dir.join("db"));
            let commit = rust_recovers(
                dir,
                wseed,
                sync,
                acked,
                RecoveryMode::None,
                RecoveryMode::AppCrash,
                &what,
            );
            let model = CrashWorkload::model_after(wseed, commit);
            write_expected(&dir.join("expected.txt"), &expected_of(seed, &model));
            cpp_verify(&gen, dir, &what);
            eprintln!("{what}: {acked} acknowledged, commit {commit} recovered ({left})");
        }
    }
}

/// What a power cut leaves of a store whose commits are flushed, as far as it
/// can be made up after the fact: the control blocks, which no commit flushes,
/// are garbage; the root record is as if it had never been written; and in every
/// segment everything behind the last sync header (written and not flushed) is
/// garbage. Returns how many bytes of segments were overwritten.
fn simulate_power_loss(db: &Path, r: &mut Rng) -> u64 {
    use std::os::unix::fs::FileExt;
    const SEG: u64 = 32 << 20;
    // control blocks and their free map: garbage
    for (name, chunk) in [("ptrs/zone.bin", 1 << 20), ("ptrs/free_list.bin", 1 << 16)] {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(db.join(name))
            .unwrap();
        let len = f.metadata().unwrap().len();
        let garbage = r.bytes(chunk);
        let mut at = 0;
        while at < len {
            let n = (len - at).min(chunk as u64) as usize;
            f.write_all_at(&garbage[..n], at).unwrap();
            at += n as u64;
        }
    }
    // root 0: never committed
    {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(db.join("roots"))
            .unwrap();
        let null = 0xFFFF_FFFFu64;
        let mut rec = Vec::new();
        rec.extend_from_slice(&null.to_le_bytes());
        rec.extend_from_slice(&0u64.to_le_bytes());
        rec.extend_from_slice(&sal::allocator::root_object_check(null, 0).to_le_bytes());
        f.write_all_at(&rec, 0).unwrap();
    }
    // every segment: garbage behind its last sync header
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(db.join("segs"))
        .unwrap();
    let segments = f.metadata().unwrap().len() / SEG;
    let mut scribbled = 0;
    for seg in 0..segments {
        let base = seg * SEG;
        let mut footer = [0u8; 64];
        f.read_exact_at(&mut footer, base + SEG - 64).unwrap();
        let alloc_pos = u32::from_le_bytes(footer[0..4].try_into().unwrap()) as u64;
        let last = u32::from_le_bytes(footer[36..40].try_into().unwrap()) as u64;
        let mut head = [0u8; 16];
        f.read_exact_at(&mut head, base + last).unwrap();
        let size_type = u32::from_le_bytes(head[12..16].try_into().unwrap());
        let durable_end = if size_type >> 25 == 2 {
            last + (size_type & ((1 << 25) - 1)) as u64
        } else {
            0 // no sync header: nothing of this segment was flushed by a commit
        };
        if alloc_pos > durable_end && alloc_pos <= SEG - 64 {
            let n = (alloc_pos - durable_end) as usize;
            f.write_all_at(&r.bytes(n), base + durable_end).unwrap();
            scribbled += n as u64;
        } else if durable_end != 0 && alloc_pos == durable_end {
            // Nothing was written behind the last sync header when the writer
            // died. Make up what a power cut can leave there: an object that was
            // written and not flushed whole. It is a copy of the segment's first
            // object under the same address with a newer sequence number and
            // other bytes: were it taken for the object's newest copy, the tree
            // would read differently. The footer says it was allocated (the
            // footer's page may have been flushed, or not).
            f.read_exact_at(&mut head, base).unwrap();
            let first = u32::from_le_bytes(head[12..16].try_into().unwrap());
            let size = (first & ((1 << 25) - 1)) as u64;
            if first >> 25 > 2
                && size >= 128
                && size % 128 == 0
                && durable_end + size <= SEG - 64 - 128
            {
                let mut object = vec![0u8; size as usize];
                f.read_exact_at(&mut object, base).unwrap();
                let sequence = u32::from_le_bytes(object[6..10].try_into().unwrap());
                object[6..10].copy_from_slice(&sequence.wrapping_add(1_000_000).to_le_bytes());
                object[0] = 0;
                object[1] = 0;
                for b in &mut object[16..] {
                    *b ^= 0x5A;
                }
                f.write_all_at(&object, base + durable_end).unwrap();
                f.write_all_at(
                    &((durable_end + size) as u32).to_le_bytes(),
                    base + SEG - 64,
                )
                .unwrap();
                scribbled += size;
            }
        }
    }
    scribbled
}

/// A simulated power loss on a killed Rust writer's store: the Rust
/// (`RecoveryMode::PowerLoss`) and the C++ (`recovery_mode::power_loss`), each
/// on its own copy, rebuild the same tree from what the commits flushed.
#[test]
fn a_power_loss_is_recovered_from_what_the_commits_flushed() {
    let gen = generator();
    if gen.is_none() {
        skipped("the C++ power-loss recovery of a Rust writer's store");
    }
    for seed in seeds_of() {
        let mut r = Rng::new(seed ^ 0x9033);
        for i in 0..iterations(2) {
            let what = format!("power loss: seed {seed} kill {i}");
            let scratch = Scratch::new(&format!("crash-pl-{seed}-{i}"));
            let dir = scratch.path().join("rust");
            let wseed = seed * 1000 + i;
            let acked = run_and_kill(&dir, &Writer::Rust, wseed, "fsync", &mut r, &what);
            let left = store_at_kill(&dir.join("db"));
            let scribbled = simulate_power_loss(&dir.join("db"), &mut r);
            // a copy for the C++, of the store as the power cut left it
            let cpp_dir = scratch.path().join("cpp");
            if gen.is_some() {
                let status = Command::new("cp")
                    .args(["-R", dir.to_str().unwrap(), cpp_dir.to_str().unwrap()])
                    .status()
                    .unwrap();
                assert!(status.success(), "{what}: cp");
            }
            let commit = rust_recovers(
                &dir,
                wseed,
                "fsync",
                acked,
                RecoveryMode::PowerLoss,
                RecoveryMode::PowerLoss,
                &what,
            );
            let model = CrashWorkload::model_after(wseed, commit);
            let e = expected_of(seed, &model);
            if let Some(gen) = &gen {
                write_expected(&dir.join("expected.txt"), &e);
                cpp_verify(gen, &dir, &what);
                write_expected(&cpp_dir.join("expected.txt"), &e);
                let out = run_generator(
                    gen,
                    &[
                        "--recover",
                        cpp_dir.join("db").to_str().unwrap(),
                        cpp_dir.join("expected.txt").to_str().unwrap(),
                        "power_loss",
                        "fsync",
                    ],
                    &cpp_dir,
                    &what,
                );
                assert!(out.starts_with("recovered power_loss "), "{what}: {out}");
                cpp_verify(gen, &cpp_dir, &format!("{what} (C++ recovery)"));
            }
            eprintln!(
                "{what}: {acked} acknowledged, commit {commit} recovered ({left}); {} KiB of \
                 unflushed segment tails overwritten",
                scribbled >> 10
            );
        }
    }
}

/// `full_verify`: every reachable object that carries a checksum is checked, and
/// one flipped bit under a valid checksum fails the open before anything is
/// freed. The checksums are the ones this port writes (the compactor's, and the
/// sync headers' with `checksum_on_commit`), and the C++ checks them too.
#[test]
fn full_verify_refuses_a_flipped_bit() {
    use std::os::unix::fs::FileExt;
    let scratch = Scratch::new("crash-full-verify");
    let dir = scratch.path();
    let mut cfg = default_config();
    cfg.checksum_on_commit = 1;
    cfg.sync_mode = SyncType::MsyncSync as i32;
    let options = OpenOptions {
        compactor: false,
        ..Default::default()
    };
    let mut model = BTreeMap::new();
    {
        let db =
            Database::open_with_options(dir.join("db"), OpenMode::CreateNew, cfg, options).unwrap();
        let mut ws = db.start_write_session().unwrap();
        let mut r = Rng::new(5);
        for _ in 0..20 {
            let mut tx = ws.start_transaction(0).unwrap();
            for _ in 0..300 {
                let k = (r.below(5_000) as u32).to_be_bytes().to_vec();
                let n = if r.below(40) == 0 { 3000 } else { r.below(80) };
                let v = r.bytes(n as usize);
                tx.upsert(&k, &v).unwrap();
                model.insert(k, v);
            }
            tx.commit().unwrap();
        }
        ws.finish().unwrap();
        // the compactor gives every object it moves a checksum
        let stats = db.compact_now(0).unwrap();
        assert!(stats.objects_moved > 100, "{stats:?}");
        db.close().unwrap();
    }
    let e = expected_of(5, &model);
    write_expected(&dir.join("expected.txt"), &e);
    let open = |mode| {
        Database::open_with_options(
            dir.join("db"),
            OpenMode::OpenExisting,
            cfg,
            OpenOptions {
                recovery: mode,
                compactor: false,
            },
        )
    };
    // intact: full_verify passes and checks what carries a checksum
    {
        let db = open(RecoveryMode::FullVerify).unwrap();
        assert_eq!(db.recovery_performed(), RecoveryMode::FullVerify);
        check_database("full_verify, intact", &db, &e);
        db.close().unwrap();
    }
    // the C++ accepts the store, the checksums of its objects (its `--verify`
    // runs full_verify) and those of its sync headers (its power-loss recovery
    // checks each against the bytes it closes)
    let gen = generator();
    match &gen {
        Some(gen) => {
            cpp_verify(gen, dir, "checksummed store");
            cpp_verify_power_loss(gen, dir, "checksummed store, sync checksums");
        }
        None => skipped("the C++ full_verify of checksums the Rust wrote"),
    }
    // where the live objects are now
    let (objects, with_checksum): (Vec<(u64, u64)>, usize) = {
        let db = Database::open_read_only(dir.join("db")).unwrap();
        let alloc = db.allocator();
        let reader = alloc.read_only_reader().unwrap();
        let mut with = 0;
        let objects = (0..alloc.control_blocks().capacity())
            .filter_map(|i| {
                let addr = sal_art_ref::PtrAddress(i);
                let cb = alloc.control_block(addr)?;
                if cb.ref_count() == 0 || alloc.control_blocks().is_free(addr) {
                    return None;
                }
                let obj = reader.resolve(addr).ok()?;
                assert!(
                    sal::alloc_header::verify_checksum(obj.bytes()),
                    "an object does not match its checksum"
                );
                with += obj.header().has_checksum() as usize;
                obj.header()
                    .has_checksum()
                    .then_some((cb.loc().absolute_address(), obj.size() as u64))
            })
            .collect();
        (objects, with)
    };
    assert!(
        with_checksum > 100,
        "objects with a checksum: {with_checksum}"
    );
    // one bit, in the payload of a live object that carries a checksum
    let segs = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join("db").join("segs"))
        .unwrap();
    let mut r = Rng::new(77);
    for round in 0..6 {
        let (at, size) = objects[r.below(objects.len() as u64) as usize];
        let offset = at + 16 + r.below(size - 16);
        let mut byte = [0u8; 1];
        segs.read_exact_at(&mut byte, offset).unwrap();
        let flipped = [byte[0] ^ (1 << r.below(8))];
        segs.write_all_at(&flipped, offset).unwrap();
        match open(RecoveryMode::FullVerify) {
            Err(sal_art_ref::Error::Recovery(why)) => {
                assert!(why.contains("checksum"), "round {round}: {why}")
            }
            Err(e) => panic!("round {round}: full_verify failed otherwise: {e}"),
            Ok(_) => panic!("round {round}: full_verify accepted a flipped bit at {offset}"),
        }
        if let (Some(gen), 0) = (&gen, round) {
            // the C++ refuses the same store
            let out = Command::new(gen)
                .args([
                    "--recover",
                    dir.join("db").to_str().unwrap(),
                    dir.join("expected.txt").to_str().unwrap(),
                    "full_verify",
                    "none",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(!out.success(), "the C++ full_verify accepted a flipped bit");
        }
        // put the bit back: the store verifies again (nothing was freed by the
        // refused recoveries: every object is still there)
        segs.write_all_at(&byte, offset).unwrap();
        let db = open(RecoveryMode::FullVerify).unwrap();
        check_database(
            &format!("full_verify, bit restored (round {round})"),
            &db,
            &e,
        );
        db.close().unwrap();
    }
}

// ── a copy that is not whole ───────────────────────────────────────────────────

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

/// Plants, in a closed store, what a compactor leaves that writes the header of
/// its copy and advances the allocation position before it writes the content
/// (the C++ before its fix; this port before its own), and dies in between: in
/// the newest segment that has room, a header with a live object's address and
/// sequence, no checksum, and zeros behind it, inside the allocated range. The
/// control blocks are left as they are (they point at the object). `nth`
/// chooses the object among the live ones. Returns what was done, in words.
fn plant_torn_copy(db: &Path, nth: u64) -> String {
    use std::os::unix::fs::FileExt;
    const SEG: u64 = 32 << 20;
    const FOOTER: u64 = 64;
    // where the live objects are: (address, offset, size)
    let live: Vec<(u32, u64, u64)> = {
        let store = Database::open_read_only(db).unwrap();
        let alloc = store.allocator();
        let reader = alloc.read_only_reader().unwrap();
        (0..alloc.control_blocks().capacity())
            .filter_map(|i| {
                let addr = sal_art_ref::PtrAddress(i);
                let cb = alloc.control_block(addr)?;
                if cb.ref_count() == 0 || alloc.control_blocks().is_free(addr) {
                    return None;
                }
                let obj = reader.resolve(addr).ok()?;
                Some((i, cb.loc().absolute_address(), obj.size() as u64))
            })
            .collect()
    };
    assert!(live.len() > 10, "live objects: {}", live.len());
    let segs = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(db.join("segs"))
        .unwrap();
    let u32_at = |at: u64| {
        let mut b = [0u8; 4];
        segs.read_exact_at(&mut b, at).unwrap();
        u32::from_le_bytes(b) as u64
    };
    // segment footer: the allocation position, and the provider's sequence
    let count = segs.metadata().unwrap().len() / SEG;
    let alloc_pos = |s: u64| u32_at(s * SEG + SEG - FOOTER);
    let sequence = |s: u64| u32_at(s * SEG + SEG - 32);
    let (addr, src, size) = live[(nth % live.len() as u64) as usize];
    // the newest segment that holds data and has room for the copy behind it
    let dst_seg = (0..count)
        .filter(|&s| alloc_pos(s) > 0 && alloc_pos(s) + size + 256 <= SEG - FOOTER)
        .max_by_key(|&s| sequence(s))
        .expect("a segment with room for the copy");
    let src_seg = src / SEG;
    assert!(
        sequence(dst_seg) > sequence(src_seg) || (dst_seg == src_seg),
        "no segment newer than the object's has room"
    );
    let at = alloc_pos(dst_seg);
    assert!(dst_seg != src_seg || at > src % SEG);
    let mut torn = vec![0u8; size as usize];
    segs.read_exact_at(&mut torn[..16], src).unwrap();
    torn[0] = 0;
    torn[1] = 0;
    segs.write_all_at(&torn, dst_seg * SEG + at).unwrap();
    segs.write_all_at(
        &((at + size) as u32).to_le_bytes(),
        dst_seg * SEG + SEG - FOOTER,
    )
    .unwrap();
    segs.sync_all().unwrap();
    format!(
        "address {addr} lives in segment {src_seg} (sequence {}) at {}; its header and {} zero \
         bytes planted in segment {dst_seg} (sequence {}) at {at}",
        sequence(src_seg),
        src % SEG,
        size - 16,
        sequence(dst_seg)
    )
}

/// A store in which a compactor died between the header of a copy and its
/// content, when the position was advanced first, reads correctly until the
/// control blocks are rebuilt from the segments, and then held the header's
/// zeros in the object's place. The compactors of both implementations no
/// longer leave such a copy; stores that hold one exist, and `full_verify` of
/// either implementation passes it over for the object.
///
/// * a store the C++ wrote, with a copy planted as the C++ before its fix left
///   it: the Rust `full_verify` reads what was written (and so does the C++);
/// * a store the Rust wrote, with a copy the Rust planted: the C++ `--verify`
///   (its `full_verify`) reads what was written (and so does the Rust).
#[test]
fn full_verify_passes_over_a_copy_that_was_never_written() {
    let gen = generator();
    let mut stores: Vec<(&str, Scratch)> = Vec::new();
    // the store the Rust writes
    {
        let scratch = Scratch::new("crash-torn-rust");
        let dir = scratch.path();
        let mut model = BTreeMap::new();
        let db = Database::open_with_options(
            dir.join("db"),
            OpenMode::CreateNew,
            default_config(),
            OpenOptions {
                compactor: false,
                ..Default::default()
            },
        )
        .unwrap();
        let mut ws = db.start_write_session().unwrap();
        let mut r = Rng::new(9);
        for _ in 0..20 {
            let mut tx = ws.start_transaction(0).unwrap();
            for _ in 0..300 {
                let k = (r.below(5_000) as u32).to_be_bytes().to_vec();
                let n = if r.below(40) == 0 { 3000 } else { r.below(80) };
                let v = r.bytes(n as usize);
                tx.upsert(&k, &v).unwrap();
                model.insert(k, v);
            }
            tx.commit().unwrap();
        }
        ws.finish().unwrap();
        db.close().unwrap();
        write_expected(&dir.join("expected.txt"), &expected_of(9, &model));
        stores.push(("a store the Rust wrote", scratch));
    }
    // the store the C++ writes
    match &gen {
        Some(gen) => {
            let scratch = Scratch::new("crash-torn-cpp");
            run_generator(
                gen,
                &[scratch.path().to_str().unwrap(), "1", "churn"],
                scratch.path(),
                "a store for the torn copy",
            );
            stores.push(("a store the C++ wrote", scratch));
        }
        None => skipped("the torn copy in a store the C++ wrote, and the C++ full_verify of one"),
    }
    for (whose, scratch) in &stores {
        let e = parse_expected(&scratch.path().join("expected.txt"));
        for nth in [3u64, 1_000_003, 77_777_777] {
            let what = format!("{whose}, object {nth}");
            // two copies of the store with the same planted copy: one for each
            // implementation's recovery
            let work = Scratch::new(&format!("crash-torn-work-{}-{nth}", whose.len()));
            let (for_rust, for_cpp) = (work.path().join("rust"), work.path().join("cpp"));
            copy_dir(scratch.path(), &for_rust);
            let planted = plant_torn_copy(&for_rust.join("db"), nth);
            copy_dir(&for_rust, &for_cpp);
            // the store reads correctly as it is (the control blocks point at
            // the object) ...
            {
                let db = Database::open_read_only(for_rust.join("db")).unwrap();
                check_database(&format!("{what}: as it is"), &db, &e);
            }
            // ... and after the control blocks were rebuilt from the segments
            let db = Database::open_with_options(
                for_rust.join("db"),
                OpenMode::OpenExisting,
                default_config(),
                OpenOptions {
                    recovery: RecoveryMode::FullVerify,
                    compactor: false,
                },
            )
            .unwrap_or_else(|err| panic!("{what}: full_verify failed: {err} ({planted})"));
            assert_eq!(db.recovery_performed(), RecoveryMode::FullVerify);
            check_database(&format!("{what}: after full_verify ({planted})"), &db, &e);
            db.close().unwrap();
            if let Some(gen) = &gen {
                cpp_check(gen, &for_cpp, &format!("{what}: C++, as it is"));
                cpp_verify(
                    gen,
                    &for_cpp,
                    &format!("{what}: C++ full_verify ({planted})"),
                );
            }
            eprintln!("{what}: {planted}");
        }
    }
}
