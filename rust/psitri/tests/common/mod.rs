//! What the tests of the public interface share: a scratch directory, random
//! numbers, the model (a `BTreeMap`) and the comparison of a cursor with it,
//! and running the C++ generator under a time limit.
#![allow(dead_code)]

use psitri::adb::{KvCursor, MergeableCursor, OpenableDatabase};
use psitri::{big, BigEngine, ConfigFor, DatabaseFor, Engine, EngineConfig, OpenMode, SyncMode};
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// A directory of its own for one test, removed when the test ends (unless
/// `PSITRI_INTEROP_KEEP` is set or the test is failing).
pub struct Scratch(pub PathBuf);
impl Scratch {
    pub fn new(name: &str) -> Scratch {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "psitri-rust-api-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
    pub fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        if std::env::var_os("PSITRI_INTEROP_KEEP").is_none() && !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.0);
        } else {
            eprintln!("kept {}", self.0.display());
        }
    }
}

/// splitmix64, the generator `delta_script.hpp` draws from: the same numbers
/// for a seed.
pub struct Rng(pub u64);
impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed)
    }
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

pub type Model = BTreeMap<Vec<u8>, Vec<u8>>;

/// Keys cluster under a few prefixes so that ranges and neighbours matter
/// (`tests/api/transactions.cpp`, `random_key`).
pub fn random_key(rng: &mut Rng) -> Vec<u8> {
    const PREFIXES: [&str; 7] = ["", "a", "a/", "ab", "b/", "b/x/", "zz"];
    let mut key = PREFIXES[rng.below(7) as usize].as_bytes().to_vec();
    let n = rng.below(40);
    if n < 36 {
        key.extend_from_slice(n.to_string().as_bytes());
    }
    if rng.below(9) == 0 {
        key.push(0);
    }
    key
}
pub fn random_value(rng: &mut Rng) -> Vec<u8> {
    let len = if rng.below(5) == 0 {
        300 + rng.below(400)
    } else {
        rng.below(12)
    };
    vec![b'A' + rng.below(26) as u8; len as usize]
}

/// `require_same_scan`: the cursor shows exactly the model, forward (keys and
/// values) and backward (keys), and ends at either end.
pub fn require_same_scan<C>(mut cursor: C, expected: &Model)
where
    C: MergeableCursor,
    C::Error: Debug,
{
    let mut it = expected.iter();
    let mut more = cursor.seek_begin().unwrap();
    while more {
        let (key, value) = it
            .next()
            .expect("the cursor shows more keys than the model");
        assert_eq!(cursor.key(), &key[..]);
        assert_eq!(cursor.value().unwrap().as_deref(), Some(&value[..]));
        more = cursor.next().unwrap();
    }
    assert!(it.next().is_none(), "the cursor ends before the model");
    assert!(cursor.is_end());
    let mut rit = expected.iter().rev();
    let mut more = cursor.seek_last().unwrap();
    while more {
        let (key, _) = rit
            .next()
            .expect("the cursor shows more keys than the model");
        assert_eq!(cursor.key(), &key[..]);
        more = cursor.prev().unwrap();
    }
    assert!(rit.next().is_none(), "the cursor ends before the model");
    assert!(cursor.is_rend());
}

/// Everything a cursor shows, as a model.
pub fn contents<C>(mut cursor: C) -> Model
where
    C: KvCursor,
    C::Error: Debug,
{
    let mut model = Model::new();
    let mut more = cursor.seek_begin().unwrap();
    while more {
        model.insert(cursor.key().to_vec(), cursor.value().unwrap().unwrap());
        more = cursor.next().unwrap();
    }
    model
}

// ── the C++ generator ──────────────────────────────────────────────────────────

pub fn generator() -> Option<PathBuf> {
    if let Some(gen) = std::env::var_os("PSITRI_INTEROP_GEN") {
        return Some(PathBuf::from(gen));
    }
    let default =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../build/interop/psitri_interop_gen");
    default.is_file().then_some(default)
}
pub fn skipped(what: &str) {
    use std::io::Write;
    let _ = writeln!(
        std::io::stderr(),
        "SKIPPED {what}: no generator. Build it with rust/interop/cpp/build.sh, or set \
         PSITRI_INTEROP_GEN to psitri_interop_gen."
    );
}

/// Runs the generator with `args` under a time limit (it is killed when the
/// limit passes) and returns its standard output. Panics, with the end of what
/// it wrote, when it fails.
///
/// One failure is tried again, for up to three seconds: "Failed to lock file".
/// The generator takes `flock`s without waiting, as every opener of a store
/// does, and a store that this process has just closed can still be locked for
/// an instant: a child process that another thread of this process is starting
/// at that moment (another test's generator) holds a copy of every descriptor
/// this process had open, close-on-exec ones included, until its `exec` has
/// closed them, and a `flock` lives as long as any copy of its descriptor.
/// (Measured in isolation: of 580,000 open, lock, close cycles beside a thread
/// spawning `/usr/bin/true`, 2,700 found the file locked.) A lock that is
/// really held stays held, and fails as before.
///
/// Both engines have since been made to give their locks up themselves when
/// they give a file up (`sal::mapping::unlock`, with `LOCK_UN`, which a copy
/// of the descriptor does not outlast), so a store that either engine has
/// closed is not held in this way any more; `rust/psitri/tests/unlock_at_close.rs`
/// tests that without trying twice. The second try is left here for a lock
/// the engine did not give up: a generator that was killed with the store
/// open, or a descriptor of a test's own.
pub fn run_generator(gen: &Path, args: &[&str], log_dir: &Path, what: &str) -> String {
    let mut tries = 0;
    loop {
        match run_generator_once(gen, args, log_dir, what) {
            Ok(out) => return out,
            Err(report) if report.contains("Failed to lock file") && tries < 30 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(report) => panic!("{report}"),
        }
    }
}
fn run_generator_once(
    gen: &Path,
    args: &[&str],
    log_dir: &Path,
    what: &str,
) -> Result<String, String> {
    fs::create_dir_all(log_dir).unwrap();
    let out_path = log_dir.join("generator.out");
    let err_path = log_dir.join("generator.log");
    let mut child = Command::new(gen)
        .args(args)
        .stdin(Stdio::null())
        .stdout(fs::File::create(&out_path).unwrap())
        .stderr(fs::File::create(&err_path).unwrap())
        .spawn()
        .unwrap_or_else(|e| panic!("cannot run {}: {e}", gen.display()));
    let limit = Duration::from_secs(600);
    let start = Instant::now();
    loop {
        match child.try_wait().unwrap() {
            Some(status) => {
                let out = fs::read_to_string(&out_path).unwrap_or_default();
                if !status.success() {
                    let log = fs::read_to_string(&err_path).unwrap_or_default();
                    let tail: Vec<&str> = log.lines().rev().take(8).collect();
                    let tail: Vec<&str> = tail.into_iter().rev().collect();
                    return Err(format!(
                        "generator {args:?} failed ({what}): {status}\n{}",
                        tail.join("\n")
                    ));
                }
                return Ok(out);
            }
            None if start.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("generator {args:?} did not finish in {limit:?} ({what}); killed");
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

// ── engines under test ─────────────────────────────────────────────────────────

/// What a test needs to know about an engine beyond the contract.
pub trait TestEngine: Engine {
    const NAME: &'static str;
    /// C++ `config<E>()` of the test files.
    fn config(sync: SyncMode) -> ConfigFor<Self>;
    /// An error of the engine's, for a wrapper that refuses on request.
    fn refusal() -> Self::Error;
}
impl TestEngine for BigEngine {
    const NAME: &'static str = "big";
    fn config(sync: SyncMode) -> big::Config {
        let mut cfg = big::Config::default();
        cfg.set_sync_mode(sync);
        cfg.max_pinned_cache_size_mb = 128;
        cfg
    }
    fn refusal() -> psitri::Error {
        psitri::Error::StorageFull(Box::new(big::StorageFull {
            what: "the range remove was refused".into(),
            ..Default::default()
        }))
    }
}

pub fn open<E: TestEngine>(
    path: &Path,
    mode: OpenMode,
    sync: SyncMode,
) -> Result<DatabaseFor<E>, E::Error> {
    <DatabaseFor<E> as OpenableDatabase<OpenMode>>::open(path, mode, &E::config(sync))
}

/// The store's object count once every deferred release has been applied
/// (the C++ tests' `wait_for_compactor` before an exact count): the release
/// thread destroys what a releaser left it, so a count taken at once can be
/// high.
#[allow(dead_code)]
pub fn settled_objects(db: &psitri::big::Database) -> u64 {
    assert!(
        db.wait_for_compactor(std::time::Duration::from_secs(60))
            .unwrap(),
        "deferred releases still pending: {:?}",
        db.release_stats().unwrap()
    );
    let stats = db.release_stats().unwrap();
    assert_eq!(
        (
            stats.release_errors,
            stats.entries_still_shared,
            stats.entries_without_location
        ),
        (0, 0, 0),
        "a deferred release went wrong (a reference released twice shows as an error): {stats:?}"
    );
    db.object_count().unwrap()
}
