//! What the writer tests share: the generator's random numbers and "expected"
//! file format, a model of a database, running the C++ generator under a time
//! limit, and checking what the Rust reads against a model.
#![allow(dead_code)]

use sal_art_ref::{Database, Tree, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The generator's `rng` (psitri_interop_gen.cpp): the same numbers for a seed.
pub struct Rng(pub u64);
impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(0x1234567))
    }
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }
    pub fn bytes(&mut self, n: usize) -> Vec<u8> {
        let mut out = vec![0u8; n];
        let mut i = 0;
        while i < n {
            let v = self.next();
            for b in 0..8 {
                if i >= n {
                    break;
                }
                out[i] = (v >> (8 * b)) as u8;
                i += 1;
            }
        }
        out
    }
    /// Bytes from a small alphabet: long runs of equal prefixes between keys.
    pub fn text(&mut self, n: usize, alphabet: u64) -> Vec<u8> {
        (0..n).map(|_| b'a' + self.below(alphabet) as u8).collect()
    }
}

pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// A value as the model knows it.
#[derive(Clone, PartialEq, Debug)]
pub enum Val {
    Bytes(Vec<u8>),
    /// A long value read from an expected file: its length and FNV-1a 64 hash.
    Hash {
        len: usize,
        fnv: u64,
    },
    Typed(u16, Vec<u8>),
    /// A subtree, by its id in [`Expected::trees`].
    Sub(u32),
}
pub type Model = BTreeMap<Vec<u8>, Val>;

#[derive(Default, Clone)]
pub struct Expected {
    pub shape: String,
    pub seed: u64,
    pub roots: BTreeMap<u32, Model>,
    pub trees: BTreeMap<u32, Model>,
    pub absent: BTreeMap<u32, BTreeSet<Vec<u8>>>,
}

pub fn hex(b: &[u8]) -> String {
    if b.is_empty() {
        return "-".into();
    }
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        let _ = write!(s, "{x:02x}");
    }
    s
}
pub fn unhex(s: &str) -> Vec<u8> {
    if s == "-" {
        return Vec::new();
    }
    let nib = |c: u8| match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        _ => panic!("bad hex"),
    };
    s.as_bytes()
        .chunks(2)
        .map(|p| (nib(p[0]) << 4) | nib(p[1]))
        .collect()
}

fn write_model(out: &mut String, m: &Model) {
    for (k, v) in m {
        match v {
            Val::Bytes(b) if b.len() > 4096 => {
                let _ = writeln!(out, "kvh {} {} {}", hex(k), b.len(), fnv1a(b));
            }
            Val::Bytes(b) => {
                let _ = writeln!(out, "kv {} {}", hex(k), hex(b));
            }
            Val::Hash { len, fnv } => {
                let _ = writeln!(out, "kvh {} {len} {fnv}", hex(k));
            }
            Val::Typed(t, tok) => {
                let _ = writeln!(out, "typed {} {t} {}", hex(k), hex(tok));
            }
            Val::Sub(id) => {
                let _ = writeln!(out, "sub {} {id}", hex(k));
            }
        }
    }
}
/// Writes an expected file in the generator's format.
pub fn write_expected(file: &Path, e: &Expected) {
    let mut out = String::new();
    let _ = writeln!(out, "shape {} seed {}", e.shape, e.seed);
    for (idx, m) in &e.roots {
        let _ = writeln!(out, "root {idx}");
        write_model(&mut out, m);
        if let Some(a) = e.absent.get(idx) {
            for k in a {
                let _ = writeln!(out, "absent {}", hex(k));
            }
        }
    }
    for (id, m) in &e.trees {
        let _ = writeln!(out, "tree {id}");
        write_model(&mut out, m);
    }
    out.push_str("end\n");
    let _ = fs::remove_file(file);
    fs::write(file, out).unwrap();
}
pub fn parse_expected(file: &Path) -> Expected {
    let text = fs::read_to_string(file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    let mut e = Expected::default();
    let mut cur: Option<(bool, u32)> = None;
    let mut ended = false;
    for line in text.lines() {
        let mut w = line.split(' ');
        let tag = w.next().unwrap();
        let mut arg = || w.next().unwrap_or_else(|| panic!("short line: {line}"));
        match tag {
            "shape" => {
                e.shape = arg().to_string();
                arg();
                e.seed = arg().parse().unwrap();
            }
            "root" | "tree" => {
                let id: u32 = arg().parse().unwrap();
                cur = Some((tag == "tree", id));
                if tag == "tree" {
                    e.trees.entry(id).or_default();
                } else {
                    e.roots.entry(id).or_default();
                }
            }
            "end" => ended = true,
            "absent" => {
                let k = unhex(arg());
                e.absent.entry(cur.unwrap().1).or_default().insert(k);
            }
            _ => {
                let k = unhex(arg());
                let v = match tag {
                    "kv" => Val::Bytes(unhex(arg())),
                    "kvh" => Val::Hash {
                        len: arg().parse().unwrap(),
                        fnv: arg().parse().unwrap(),
                    },
                    "typed" => {
                        let t: u16 = arg().parse().unwrap();
                        Val::Typed(t, unhex(arg()))
                    }
                    "sub" => Val::Sub(arg().parse().unwrap()),
                    _ => panic!("unknown line: {line}"),
                };
                let (tree, id) = cur.expect("an entry before any root");
                if tree {
                    e.trees.entry(id).or_default().insert(k, v);
                } else {
                    e.roots.entry(id).or_default().insert(k, v);
                }
            }
        }
    }
    assert!(ended, "{} is incomplete", file.display());
    e
}

/// Keys the model does not hold: random ones and near misses (the generator's
/// `add_absent`).
pub fn add_absent(e: &mut Expected, r: &mut Rng) {
    e.absent.clear();
    let roots: Vec<u32> = e.roots.keys().copied().collect();
    for root in roots {
        let m = &e.roots[&root];
        let mut out = BTreeSet::new();
        let mut add = |k: Vec<u8>| {
            if k.len() <= 1024 && !m.contains_key(&k) {
                out.insert(k);
            }
        };
        add(vec![]);
        add(vec![0]);
        add(vec![0xff]);
        add(vec![0xff; 1024]);
        add(vec![0; 1024]);
        for _ in 0..100 {
            let n = r.below(40) as usize;
            add(r.bytes(n));
        }
        if !m.is_empty() {
            let keys: Vec<&Vec<u8>> = m.keys().collect();
            for _ in 0..400 {
                let mut k = keys[r.below(keys.len() as u64) as usize].clone();
                match r.below(5) {
                    0 => k.push(0),
                    1 => {
                        k.pop();
                    }
                    2 => {
                        if let Some(l) = k.last_mut() {
                            *l = l.wrapping_add(1);
                        }
                    }
                    3 => {
                        if !k.is_empty() {
                            let i = r.below(k.len() as u64) as usize;
                            k[i] ^= 1 + r.below(255) as u8;
                        }
                    }
                    _ => k.push(r.below(256) as u8),
                }
                add(k);
            }
        }
        e.absent.insert(root, out);
    }
}

// ── the generator ──────────────────────────────────────────────────────────────

/// The C++ generator (`rust/interop/cpp/build.sh`), or `None`: the differential
/// tests then say that they were skipped.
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
pub fn seeds() -> Vec<u64> {
    match std::env::var("PSITRI_INTEROP_SEEDS") {
        Ok(s) => s
            .split(',')
            .map(|x| x.trim().parse().expect("PSITRI_INTEROP_SEEDS"))
            .collect(),
        Err(_) => vec![1, 2, 3],
    }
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
    let limit = Duration::from_secs(900);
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
                        "generator {args:?} failed ({what}): {status}\n{}\n{out}",
                        tail.join("\n")
                    ));
                }
                return Ok(out);
            }
            None if start.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("generator {args:?} timed out ({what})");
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}
/// `--verify`: the C++ reads the store as it is and after `full_verify`, and the
/// number of objects allocated is the number reachable. Returns that number.
pub fn cpp_verify(gen: &Path, dir: &Path, what: &str) -> u64 {
    cpp_verify_mode(gen, dir, what, "--verify")
}
/// `--check`: the C++ reads the store as it was written, through a read-only open
/// that changes nothing: the next owner finds the control blocks, the free maps
/// and the segment metadata as the Rust left them. Returns the objects allocated.
pub fn cpp_check(gen: &Path, dir: &Path, what: &str) -> u64 {
    cpp_verify_mode(gen, dir, what, "--check")
}
/// `--verify-power-loss`: as [`cpp_verify`], with `recovery_mode::power_loss`:
/// every segment is cut back to its last sync header and the roots are rebuilt
/// from the root information the commits left in the sync headers.
pub fn cpp_verify_power_loss(gen: &Path, dir: &Path, what: &str) -> u64 {
    cpp_verify_mode(gen, dir, what, "--verify-power-loss")
}
fn cpp_verify_mode(gen: &Path, dir: &Path, what: &str, mode: &str) -> u64 {
    let out = run_generator(
        gen,
        &[
            mode,
            dir.join("db").to_str().unwrap(),
            dir.join("expected.txt").to_str().unwrap(),
        ],
        dir,
        what,
    );
    let line = out
        .lines()
        .find(|l| l.starts_with("objects "))
        .unwrap_or_else(|| panic!("--verify printed no object count ({what}): {out}"));
    let mut w = line.split(' ').skip(1);
    let before: u64 = w.next().unwrap().parse().unwrap();
    let after: u64 = w.next().unwrap().parse().unwrap();
    assert_eq!(before, after, "{what}");
    after
}
/// `--continue`: the C++ writes more and rewrites the expected file.
pub fn cpp_continue(gen: &Path, dir: &Path, seed: u64, what: &str) {
    run_generator(
        gen,
        &["--continue", dir.to_str().unwrap(), &seed.to_string()],
        dir,
        what,
    );
}

/// A scratch directory under the system's temporary directory, removed when
/// dropped (unless `PSITRI_INTEROP_KEEP` is set or the test is failing).
pub struct Scratch(pub PathBuf);
impl Scratch {
    pub fn new(name: &str) -> Scratch {
        let dir =
            std::env::temp_dir().join(format!("psitri-rust-writer-{}-{name}", std::process::id()));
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

// ── what the Rust reads, against a model ───────────────────────────────────────

pub fn check_value(what: &str, key: &[u8], got: Option<Value<'_>>, want: &Val, e: &Expected) {
    let at = || format!("{what}, key {}", hex(key));
    match (got, want) {
        (Some(Value::Bytes(b)), Val::Bytes(w)) => {
            assert!(b.as_ref() == w.as_slice(), "value differs: {}", at())
        }
        (Some(Value::Bytes(b)), Val::Hash { len, fnv }) => {
            assert!(
                b.len() == *len && fnv1a(&b) == *fnv,
                "long value differs: {}",
                at()
            )
        }
        (Some(Value::Typed { typenum, token }), Val::Typed(t, tok)) => {
            assert!(
                typenum == *t && token == tok.as_slice(),
                "typed value differs: {}",
                at()
            )
        }
        (Some(Value::Subtree(sub)), Val::Sub(id)) => {
            check_tree(&format!("{what} subtree {id}"), sub, &e.trees[id], e)
        }
        (got, want) => panic!("{}: found {:?}, expected {:?}", at(), got.is_some(), want),
    }
}

/// A full scan, a reverse scan and a `get` of every key of `tree` against `m`.
pub fn check_tree(what: &str, tree: Tree<'_>, m: &Model, e: &Expected) {
    let mut c = tree.cursor();
    let mut it = m.iter();
    let mut more = c.seek_begin().unwrap();
    let mut n = 0usize;
    while more {
        let (k, v) = it
            .next()
            .unwrap_or_else(|| panic!("{what}: the scan has more keys, first {}", hex(c.key())));
        assert!(
            c.key() == k.as_slice(),
            "{what}: scan finds {} where {} is expected (entry {n})",
            hex(c.key()),
            hex(k)
        );
        check_value(what, k, c.value_any().unwrap(), v, e);
        more = c.next().unwrap();
        n += 1;
    }
    if let Some((k, _)) = it.next() {
        panic!("{what}: the scan ends before {} (after {n} keys)", hex(k));
    }
    let mut it = m.keys().rev();
    let mut more = c.seek_last().unwrap();
    while more {
        let k = it
            .next()
            .unwrap_or_else(|| panic!("{what}: reverse scan has more keys"));
        assert!(
            c.key() == k.as_slice(),
            "{what}: reverse scan at {}",
            hex(k)
        );
        more = c.prev().unwrap();
    }
    assert!(it.next().is_none(), "{what}: the reverse scan ends early");
    for (k, v) in m {
        let got = tree
            .get_any(k)
            .unwrap_or_else(|err| panic!("{what}: get {}: {err}", hex(k)));
        assert!(got.is_some(), "{what}: get misses {}", hex(k));
        if !matches!(v, Val::Sub(_)) {
            check_value(what, k, got, v, e);
        }
    }
}

/// Every root of the database against the expected content; roots the model does
/// not list must be empty.
pub fn check_database(what: &str, db: &Database, e: &Expected) {
    // A database opened for writing is read through a session's snapshots (the
    // compactor runs beside this); one opened read-only directly.
    let mut session = db.start_read_session();
    for idx in 0..1024u32 {
        let snapshot = if db.allocator().read_only() {
            None
        } else {
            Some(session.snapshot(idx).unwrap())
        };
        {
            let tree = match &snapshot {
                Some(s) => session.snapshot_tree(s).unwrap(),
                None => db.root(idx).unwrap(),
            };
            match e.roots.get(&idx) {
                Some(m) => {
                    check_tree(&format!("{what}, root {idx}"), tree, m, e);
                    if let Some(absent) = e.absent.get(&idx) {
                        for k in absent {
                            assert!(
                                tree.get_any(k).unwrap().is_none(),
                                "{what}, root {idx}: finds the absent key {}",
                                hex(k)
                            );
                        }
                    }
                }
                None => assert!(
                    !tree.cursor().seek_begin().unwrap(),
                    "{what}: root {idx} holds keys and the model does not list it"
                ),
            }
        }
        if let Some(s) = snapshot {
            session.release_snapshot(s).unwrap();
        }
    }
}

pub mod shapes;
