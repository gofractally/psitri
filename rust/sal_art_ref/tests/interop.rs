//! Differential test against the C++: databases written by
//! `rust/interop/cpp/psitri_interop_gen` through the public C++ API are read with
//! this crate and compared with the generator's "expected" file (which the
//! generator itself checked against the C++ reader).
//!
//! For each shape and seed:
//!  * every expected key reads its value by `get`; absent keys read as absent;
//!  * a full forward scan and a full reverse scan give exactly the expected
//!    sequence;
//!  * `lower_bound` / `upper_bound` at 1,000 probes (present keys, absent keys,
//!    prefixes, extensions, keys past the end) agree with a `BTreeMap` built from
//!    the expected file, and so do the `next` and `prev` that follow each;
//!  * roots the expected file does not list are empty;
//!  * every file of the database directory is byte-identical (and has the same
//!    size and modification time) before and after the reader ran.
//!
//! Where the databases come from:
//!  * `PSITRI_INTEROP_DIR=<dir>`: pre-generated, `<dir>/<shape>-<seed>/{db,expected.txt}`;
//!  * else `PSITRI_INTEROP_GEN=<path to psitri_interop_gen>`, or that binary at
//!    `build/interop/psitri_interop_gen` of the repository (where
//!    `rust/interop/cpp/build.sh` puts it): each database is generated into a
//!    temporary directory, checked and removed;
//!  * else the tests print that they were skipped and pass.
//!
//! `PSITRI_INTEROP_SEEDS=1,2,3` chooses the seeds; `PSITRI_INTEROP_KEEP=1` keeps
//! the generated directories.

use sal_art_ref::{Cursor, Database, RadixKind, Tree, TreeStats, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

// ── the expected file ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum Exp {
    Bytes(Vec<u8>),
    /// A long value: its length and FNV-1a 64 hash.
    Hash {
        len: usize,
        fnv: u64,
    },
    Typed {
        typenum: u16,
        token: Vec<u8>,
    },
    Sub(u32),
}
type Model = BTreeMap<Vec<u8>, Exp>;

#[derive(Default)]
struct Expected {
    roots: BTreeMap<u32, Model>,
    trees: BTreeMap<u32, Model>,
    absent: BTreeMap<u32, BTreeSet<Vec<u8>>>,
}

fn unhex(s: &str) -> Vec<u8> {
    if s == "-" {
        return Vec::new();
    }
    let b = s.as_bytes();
    assert!(b.len() % 2 == 0, "odd hex");
    let nib = |c: u8| match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        _ => panic!("not hex"),
    };
    b.chunks_exact(2)
        .map(|p| nib(p[0]) << 4 | nib(p[1]))
        .collect()
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn parse_expected(path: &Path) -> Expected {
    let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut e = Expected::default();
    #[derive(Clone, Copy)]
    enum At {
        None,
        Root(u32),
        Tree(u32),
    }
    let mut at = At::None;
    let mut ended = false;
    for line in text.lines() {
        let mut f = line.split(' ');
        let kind = f.next().unwrap();
        let mut arg = || f.next().unwrap_or_else(|| panic!("short line: {line:.60}"));
        match kind {
            "shape" => {}
            "root" => {
                let i: u32 = arg().parse().unwrap();
                e.roots.entry(i).or_default();
                at = At::Root(i);
            }
            "tree" => {
                let i: u32 = arg().parse().unwrap();
                e.trees.entry(i).or_default();
                at = At::Tree(i);
            }
            "end" => ended = true,
            "absent" => {
                let At::Root(i) = at else {
                    panic!("absent outside a root")
                };
                e.absent.entry(i).or_default().insert(unhex(arg()));
            }
            "kv" | "kvh" | "typed" | "sub" => {
                let key = unhex(arg());
                let value = match kind {
                    "kv" => Exp::Bytes(unhex(arg())),
                    "kvh" => Exp::Hash {
                        len: arg().parse().unwrap(),
                        fnv: arg().parse().unwrap(),
                    },
                    "typed" => Exp::Typed {
                        typenum: arg().parse().unwrap(),
                        token: unhex(arg()),
                    },
                    _ => Exp::Sub(arg().parse().unwrap()),
                };
                let model = match at {
                    At::Root(i) => e.roots.get_mut(&i).unwrap(),
                    At::Tree(i) => e.trees.get_mut(&i).unwrap(),
                    At::None => panic!("entry outside a root"),
                };
                let last = model.keys().next_back();
                assert!(
                    last.is_none_or(|l| *l < key),
                    "expected file not in key order"
                );
                model.insert(key, value);
            }
            other => panic!("unknown line kind {other}"),
        }
    }
    assert!(ended, "expected file is not complete (no end line)");
    e
}

// ── where the databases come from ──────────────────────────────────────────────

enum Source {
    Pregenerated(PathBuf),
    Generator(PathBuf),
    Unavailable,
}

fn source() -> Source {
    if let Some(dir) = std::env::var_os("PSITRI_INTEROP_DIR") {
        return Source::Pregenerated(PathBuf::from(dir));
    }
    if let Some(gen) = std::env::var_os("PSITRI_INTEROP_GEN") {
        return Source::Generator(PathBuf::from(gen));
    }
    let default =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../build/interop/psitri_interop_gen");
    if default.is_file() {
        return Source::Generator(default);
    }
    Source::Unavailable
}

fn seeds() -> Vec<u64> {
    match std::env::var("PSITRI_INTEROP_SEEDS") {
        Ok(s) => s
            .split(',')
            .map(|x| x.trim().parse().expect("PSITRI_INTEROP_SEEDS"))
            .collect(),
        Err(_) => vec![1, 2, 3],
    }
}

/// Runs the generator with a time limit; kills it when the limit passes.
fn generate(gen: &Path, dir: &Path, seed: u64, shape: &str) {
    fs::create_dir_all(dir).unwrap();
    let log = fs::File::create(dir.join("generator.log")).unwrap();
    let mut child = Command::new(gen)
        .arg(dir)
        .arg(seed.to_string())
        .arg(shape)
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap_or_else(|e| panic!("cannot run {}: {e}", gen.display()));
    let limit = Duration::from_secs(600);
    let start = Instant::now();
    loop {
        match child.try_wait().unwrap() {
            Some(status) => {
                if !status.success() {
                    let log = fs::read_to_string(dir.join("generator.log")).unwrap_or_default();
                    let tail: String = log.lines().rev().take(5).collect::<Vec<_>>().join("\n");
                    panic!("generator failed for {shape} seed {seed}: {status}\n{tail}");
                }
                return;
            }
            None if start.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("generator timed out for {shape} seed {seed}");
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

// ── the files must not change ──────────────────────────────────────────────────

#[derive(PartialEq, Eq, Debug)]
struct FileState {
    len: u64,
    modified: SystemTime,
    hash: u64,
}

fn hash_file(path: &Path) -> u64 {
    let mut f = fs::File::open(path).unwrap();
    let mut buf = vec![0u8; 1 << 20];
    let mut h = 0x9E37_79B9_7F4A_7C15u64;
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            return h;
        }
        let mut chunks = buf[..n].chunks_exact(8);
        for c in &mut chunks {
            let w = u64::from_le_bytes(c.try_into().unwrap());
            h = (h ^ w).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29);
        }
        for &b in chunks.remainder() {
            h = (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
        }
        h ^= n as u64;
    }
}

fn snapshot(dir: &Path, out: &mut BTreeMap<PathBuf, FileState>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let meta = entry.metadata().unwrap();
        if meta.is_dir() {
            snapshot(&path, out);
        } else {
            let state = FileState {
                len: meta.len(),
                modified: meta.modified().unwrap(),
                hash: hash_file(&path),
            };
            out.insert(path, state);
        }
    }
}

// ── the checks ─────────────────────────────────────────────────────────────────

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
}

fn hexs(b: &[u8]) -> String {
    let shown: String = b.iter().take(40).map(|x| format!("{x:02x}")).collect();
    if b.len() > 40 {
        format!("{shown}..({} bytes)", b.len())
    } else {
        shown
    }
}

/// Checks the value the cursor is on (or `get` returned) against the model's.
fn check_value(
    what: &str,
    key: &[u8],
    exp: &Exp,
    got: Option<Value<'_>>,
    e: &Expected,
    counts: &mut Counts,
) {
    let ctx = || format!("{what}: value of {}", hexs(key));
    match (exp, got) {
        (Exp::Bytes(want), Some(Value::Bytes(got))) => {
            assert!(got.as_ref() == want.as_slice(), "{}", ctx())
        }
        (Exp::Hash { len, fnv }, Some(Value::Bytes(got))) => {
            assert_eq!(got.len(), *len, "{} (length)", ctx());
            assert_eq!(fnv1a(&got), *fnv, "{} (hash of {} bytes)", ctx(), len);
        }
        (
            Exp::Typed { typenum, token },
            Some(Value::Typed {
                typenum: t,
                token: tok,
            }),
        ) => {
            assert_eq!((t, tok), (*typenum, token.as_slice()), "{}", ctx());
        }
        (Exp::Sub(id), Some(Value::Subtree(tree))) => {
            check_tree(
                &format!("{what} subtree {id}"),
                tree,
                &e.trees[id],
                e,
                None,
                counts,
            );
        }
        (exp, got) => panic!("{}: expected {exp:?}, the reader has {got:?}", ctx()),
    }
}

#[derive(Default)]
struct Counts {
    keys: u64,
    gets: u64,
    absent: u64,
    probes: u64,
}

/// `get` must agree with the model: bytes for a bytes value, `None` for a subtree
/// (C++: a subtree is not a value), an error naming the type for a typed value.
fn check_get(what: &str, tree: Tree<'_>, key: &[u8], exp: &Exp) {
    let got = tree.get(key);
    match exp {
        Exp::Bytes(want) => {
            let got = got.unwrap_or_else(|e| panic!("{what}: get {}: {e}", hexs(key)));
            assert!(
                got.as_deref() == Some(want.as_slice()),
                "{what}: get {}",
                hexs(key)
            );
        }
        Exp::Hash { len, fnv } => {
            let got = got
                .unwrap()
                .unwrap_or_else(|| panic!("{what}: get {} is absent", hexs(key)));
            assert_eq!(
                (got.len(), fnv1a(&got)),
                (*len, *fnv),
                "{what}: get {}",
                hexs(key)
            );
        }
        Exp::Typed { typenum, token } => {
            match got {
                Err(sal_art_ref::Error::InvalidType { stored }) => assert_eq!(stored, *typenum),
                other => panic!("{what}: get of a typed value gave {other:?}"),
            }
            match tree.get_any(key).unwrap() {
                Some(Value::Typed {
                    typenum: t,
                    token: tok,
                }) => {
                    assert_eq!((t, tok), (*typenum, token.as_slice()))
                }
                other => panic!("{what}: get_any of a typed value gave {other:?}"),
            }
        }
        Exp::Sub(_) => {
            assert!(
                got.unwrap().is_none(),
                "{what}: get of a subtree is not absent"
            );
            assert!(tree.is_subtree(key).unwrap());
            assert!(tree.get_subtree(key).unwrap().is_some());
        }
    }
}

fn check_tree(
    what: &str,
    tree: Tree<'_>,
    model: &Model,
    e: &Expected,
    absent: Option<&BTreeSet<Vec<u8>>>,
    counts: &mut Counts,
) {
    // forward scan
    let mut c = tree.cursor();
    let mut it = model.iter();
    let mut more = c
        .seek_begin()
        .unwrap_or_else(|err| panic!("{what}: seek_begin: {err}"));
    let mut n = 0u64;
    while more {
        let (k, v) = it.next().unwrap_or_else(|| {
            panic!(
                "{what}: the scan has more keys than expected, at {}",
                hexs(c.key())
            )
        });
        assert!(
            c.key() == k.as_slice(),
            "{what}: forward scan at entry {n}: expected {}, got {}",
            hexs(k),
            hexs(c.key())
        );
        assert!(c.is_valid() && !c.is_end() && !c.is_rend());
        check_value(what, k, v, c.value_any().unwrap(), e, counts);
        match v {
            Exp::Sub(_) => {
                assert!(c.is_subtree().unwrap() && c.value().unwrap().is_none());
            }
            Exp::Typed { .. } => assert!(c.value().is_err()),
            _ => assert!(c.value().unwrap().is_some()),
        }
        n += 1;
        more = c.next().unwrap_or_else(|err| panic!("{what}: next: {err}"));
    }
    if let Some((k, _)) = it.next() {
        panic!(
            "{what}: the forward scan ends after {n} keys, before {}",
            hexs(k)
        );
    }
    assert!(c.is_end() && !c.is_valid());
    assert!(!c.next().unwrap(), "{what}: next at end must stay at end");
    counts.keys += n;

    // reverse scan (keys; values were compared going forward)
    let mut it = model.keys().rev();
    let mut more = c.seek_last().unwrap();
    let mut n = 0u64;
    while more {
        let k = it
            .next()
            .unwrap_or_else(|| panic!("{what}: the reverse scan has more keys than expected"));
        assert!(
            c.key() == k.as_slice(),
            "{what}: reverse scan at entry {n}: expected {}, got {}",
            hexs(k),
            hexs(c.key())
        );
        n += 1;
        more = c.prev().unwrap();
    }
    assert!(
        it.next().is_none(),
        "{what}: the reverse scan ends after {n} keys"
    );
    assert!(c.is_rend());
    assert!(
        !c.prev().unwrap(),
        "{what}: prev before the first key must stay there"
    );
    // from before the first key, next is the first key; from the end, prev is the last
    assert_eq!(c.next().unwrap(), !model.is_empty());
    assert!(c.key() == model.keys().next().map_or(&[][..], |k| k.as_slice()));
    c.seek_end();
    assert_eq!(c.prev().unwrap(), !model.is_empty());
    assert!(c.key() == model.keys().next_back().map_or(&[][..], |k| k.as_slice()));

    // point reads
    for (k, v) in model {
        check_get(what, tree, k, v);
        counts.gets += 1;
    }
    if let Some(absent) = absent {
        for k in absent {
            assert!(!model.contains_key(k));
            assert!(
                tree.get_any(k).unwrap().is_none(),
                "{what}: absent key {} is found",
                hexs(k)
            );
            assert!(!c.find(k).unwrap());
            counts.absent += 1;
        }
    }

    check_bounds(what, &mut c, model, absent, counts);
}

/// 1,000 probes of lower_bound and upper_bound, and the step that follows each.
fn check_bounds(
    what: &str,
    c: &mut Cursor<'_>,
    model: &Model,
    absent: Option<&BTreeSet<Vec<u8>>>,
    counts: &mut Counts,
) {
    let keys: Vec<&Vec<u8>> = model.keys().collect();
    let absent: Vec<&Vec<u8>> = absent.map(|a| a.iter().collect()).unwrap_or_default();
    let mut rng = Rng(fnv1a(what.as_bytes()) ^ model.len() as u64);
    let mut probes: Vec<Vec<u8>> = vec![
        Vec::new(),
        vec![0],
        vec![0xFF],
        vec![0xFF; 1024],
        vec![0xFF; 1025], // psitri::above_every_key
        vec![0; 1024],
    ];
    if let (Some(first), Some(last)) = (keys.first(), keys.last()) {
        probes.push(first.to_vec());
        probes.push(last.to_vec());
        let mut past = last.to_vec();
        past.push(0);
        probes.push(past);
    }
    while probes.len() < 1000 {
        let mut k = match rng.below(10) {
            0..=2 if !keys.is_empty() => keys[rng.below(keys.len())].clone(),
            3..=4 if !absent.is_empty() => absent[rng.below(absent.len())].clone(),
            5..=7 if !keys.is_empty() => {
                // a prefix, an extension, or a neighbour of a present key
                let mut k = keys[rng.below(keys.len())].clone();
                match rng.below(4) {
                    0 => k.truncate(rng.below(k.len() + 1)),
                    1 => k.push(rng.below(256) as u8),
                    2 => {
                        if let Some(b) = k.last_mut() {
                            *b = b.wrapping_add(1);
                        }
                    }
                    _ => {
                        if let Some(b) = k.last_mut() {
                            *b = b.wrapping_sub(1);
                        }
                    }
                }
                k
            }
            8 => vec![0xFF; 1 + rng.below(8)],
            _ => (0..rng.below(12)).map(|_| rng.below(256) as u8).collect(),
        };
        if k.len() > 1100 {
            k.truncate(1100);
        }
        probes.push(k);
    }

    let key_of = |x: Option<(&Vec<u8>, &Exp)>| x.map(|(k, _)| k.clone());
    for q in &probes {
        let ceil = key_of(
            model
                .range::<[u8], _>((Bound::Included(q.as_slice()), Bound::Unbounded))
                .next(),
        );
        let floor = key_of(
            model
                .range::<[u8], _>((Bound::Unbounded, Bound::Included(q.as_slice())))
                .next_back(),
        );
        let after = |k: &Option<Vec<u8>>| {
            k.as_ref().and_then(|k| {
                key_of(
                    model
                        .range::<[u8], _>((Bound::Excluded(k.as_slice()), Bound::Unbounded))
                        .next(),
                )
            })
        };
        let before = |k: &Option<Vec<u8>>| {
            k.as_ref().and_then(|k| {
                key_of(
                    model
                        .range::<[u8], _>((Bound::Unbounded, Bound::Excluded(k.as_slice())))
                        .next_back(),
                )
            })
        };
        let at = |c: &Cursor<'_>, ok: bool| ok.then(|| c.key().to_vec());
        let show = |k: &Option<Vec<u8>>| k.as_ref().map_or("none".to_string(), |k| hexs(k));
        let check = |name: &str, got: Option<Vec<u8>>, want: &Option<Vec<u8>>| {
            assert!(
                got == *want,
                "{what}: {name}({}) expected {}, got {}",
                hexs(q),
                show(want),
                show(&got)
            );
        };

        let ok = c
            .lower_bound(q)
            .unwrap_or_else(|e| panic!("{what}: lower_bound({}): {e}", hexs(q)));
        check("lower_bound", at(c, ok), &ceil);
        assert_eq!(c.is_end(), ceil.is_none());
        if ok {
            let ok = c.next().unwrap();
            check("lower_bound+next", at(c, ok), &after(&ceil));
            let ok = c.lower_bound(q).unwrap() && c.prev().unwrap();
            check("lower_bound+prev", at(c, ok), &before(&ceil));
            if !ok {
                assert!(c.is_rend());
            }
        } else {
            // from the end, prev is the last key
            let ok = c.prev().unwrap();
            check(
                "lower_bound(end)+prev",
                at(c, ok),
                &key_of(model.iter().next_back()),
            );
        }

        let ok = c
            .upper_bound(q)
            .unwrap_or_else(|e| panic!("{what}: upper_bound({}): {e}", hexs(q)));
        check("upper_bound", at(c, ok), &floor);
        if ok {
            let ok = c.prev().unwrap();
            check("upper_bound+prev", at(c, ok), &before(&floor));
            let ok = c.upper_bound(q).unwrap() && c.next().unwrap();
            check("upper_bound+next", at(c, ok), &after(&floor));
        }
        // find agrees with membership
        assert_eq!(
            c.find(q).unwrap(),
            model.contains_key(q),
            "{what}: find({})",
            hexs(q)
        );
        counts.probes += 1;
    }
}

/// Reads one database with the Rust reader and compares it with its expected file.
fn check_database(dir: &Path, shape: &str, seed: u64) -> (TreeStats, Counts) {
    let what = format!("{shape} seed {seed}");
    let e = parse_expected(&dir.join("expected.txt"));
    let db_dir = dir.join("db");
    let mut before = BTreeMap::new();
    snapshot(&db_dir, &mut before);
    assert!(
        before.len() >= 8,
        "{what}: the database directory looks incomplete"
    );

    let mut total = TreeStats::default();
    let mut counts = Counts::default();
    {
        let db =
            Database::open_read_only(&db_dir).unwrap_or_else(|err| panic!("{what}: open: {err}"));
        let session = db.start_read_session();
        for (&index, model) in &e.roots {
            let name = format!("{what} root {index}");
            let tree = session.get_root(index).unwrap();
            check_tree(&name, tree, model, &e, e.absent.get(&index), &mut counts);
            let st = tree
                .stats()
                .unwrap_or_else(|err| panic!("{name}: stats: {err}"));
            for (a, b) in total.objects.iter_mut().zip(st.objects) {
                *a += b;
            }
            for (a, b) in total.records.iter_mut().zip(st.records) {
                *a += b;
            }
            total.keys += st.keys;
            total.empty_pages += st.empty_pages;
            total.chunked_values += st.chunked_values;
            total.subtrees += st.subtrees;
            total.max_depth = total.max_depth.max(st.max_depth);
            // a cursor made by the session reads the same root
            let mut c = session.create_cursor(index).unwrap();
            assert_eq!(c.seek_begin().unwrap(), !model.is_empty());
        }
        // every key of every root and subtree was seen exactly once by the walk
        let expected_keys: usize = e.roots.values().map(|m| m.len()).sum::<usize>()
            + e.trees.values().map(|m| m.len()).sum::<usize>();
        assert_eq!(
            total.keys as usize, expected_keys,
            "{what}: keys counted by the tree walk"
        );
        // roots the expected file does not list were never written
        for index in 0..1024 {
            if !e.roots.contains_key(&index) {
                assert!(
                    db.root(index).unwrap().is_null(),
                    "{what}: root {index} is not empty"
                );
            }
        }
        assert!(db.root(1024).is_err());
    }

    let mut after = BTreeMap::new();
    snapshot(&db_dir, &mut after);
    assert!(
        before == after,
        "{what}: the reader changed the database files"
    );
    (total, counts)
}

static SERIAL: Mutex<()> = Mutex::new(());

/// Says that a test did not run. Written to the process's stderr directly, which
/// the test harness does not capture: a skipped test must not look like a passed one.
fn skipped(what: &str) {
    use std::io::Write;
    let _ = writeln!(
        std::io::stderr(),
        "SKIPPED {what}: no generator. Build it with rust/interop/cpp/build.sh, or set \
         PSITRI_INTEROP_GEN to psitri_interop_gen, or PSITRI_INTEROP_DIR to pre-generated directories."
    );
}

/// Runs one shape over the seeds; returns the totals, or `None` when skipped.
fn run_shape(shape: &str) -> Option<TreeStats> {
    let source = source();
    if matches!(source, Source::Unavailable) {
        skipped(&format!("interop[{shape}]"));
        return None;
    }
    // one database at a time: each is a few hundred megabytes of files
    let _guard = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let keep = std::env::var_os("PSITRI_INTEROP_KEEP").is_some();
    let mut total = TreeStats::default();
    for seed in seeds() {
        let started = Instant::now();
        let (dir, temporary) = match &source {
            Source::Pregenerated(base) => (base.join(format!("{shape}-{seed}")), false),
            Source::Generator(gen) => {
                let dir = std::env::temp_dir()
                    .join(format!("psitri_interop_{}", std::process::id()))
                    .join(format!("{shape}-{seed}"));
                let _ = fs::remove_dir_all(&dir);
                generate(gen, &dir, seed, shape);
                (dir, true)
            }
            Source::Unavailable => unreachable!(),
        };
        let generated = started.elapsed();
        let result = std::panic::catch_unwind(|| check_database(&dir, shape, seed));
        if temporary && !keep && result.is_ok() {
            let _ = fs::remove_dir_all(&dir);
            if let Some(parent) = dir.parent() {
                let _ = fs::remove_dir(parent); // when it is empty
            }
        }
        let (st, counts) = match result {
            Ok(r) => r,
            Err(p) => {
                eprintln!(
                    "interop[{shape} seed {seed}] failed; the database is kept at {}",
                    dir.display()
                );
                std::panic::resume_unwind(p)
            }
        };
        eprintln!(
            "interop[{shape} seed {seed}]: {} keys scanned both ways, {} gets, {} absent, {} bound probes; \
             objects {:?}; records {:?}; chunked {}; subtrees {}; empty pages {}; depth {}; \
             generate {:.1}s, check {:.1}s",
            counts.keys,
            counts.gets,
            counts.absent,
            counts.probes,
            st.objects,
            st.records,
            st.chunked_values,
            st.subtrees,
            st.empty_pages,
            st.max_depth,
            generated.as_secs_f64(),
            (started.elapsed() - generated).as_secs_f64()
        );
        for (a, b) in total.objects.iter_mut().zip(st.objects) {
            *a += b;
        }
        for (a, b) in total.records.iter_mut().zip(st.records) {
            *a += b;
        }
        total.keys += st.keys;
        total.empty_pages += st.empty_pages;
        total.chunked_values += st.chunked_values;
        total.subtrees += st.subtrees;
        total.max_depth = total.max_depth.max(st.max_depth);
    }
    Some(total)
}

#[test]
fn interop_empty() {
    if let Some(st) = run_shape("empty") {
        assert_eq!(st.keys, 0);
    }
}
#[test]
fn interop_one() {
    if let Some(st) = run_shape("one") {
        assert!(st.count(RadixKind::Page) > 0);
    }
}
#[test]
fn interop_prefix() {
    if let Some(st) = run_shape("prefix") {
        // long keys: stored with their value outside the page
        assert!(
            st.records[2] > 0,
            "the prefix shape must hold full-key external records"
        );
    }
}
#[test]
fn interop_random100k() {
    if let Some(st) = run_shape("random100k") {
        assert!(st.keys >= 90_000);
        assert!(
            st.records[2] > 0 && st.records[3] > 0,
            "both kinds of external record"
        );
    }
}
#[test]
fn interop_dense() {
    if let Some(st) = run_shape("dense") {
        // every router encoding of the page model
        for kind in [
            RadixKind::SetlistU8,
            RadixKind::C1_32,
            RadixKind::C1_64,
            RadixKind::C1_128,
            RadixKind::BitsetR2,
            RadixKind::BitsetR4,
            RadixKind::Full,
        ] {
            assert!(
                st.count(kind) > 0,
                "the dense shape produced no {kind:?} router: {:?}",
                st.objects
            );
        }
    }
}
#[test]
fn interop_large() {
    if let Some(st) = run_shape("large") {
        assert!(
            st.chunked_values > 0,
            "the large shape must hold chunked values"
        );
        assert!(st.count(RadixKind::ValueChunk) > 0);
    }
}
#[test]
fn interop_multiroot() {
    run_shape("multiroot");
}
#[test]
fn interop_churn() {
    if let Some(st) = run_shape("churn") {
        // root 2 lost its smallest keys: its leftmost page stays, empty
        assert!(
            st.empty_pages > 0,
            "the churn shape must leave an empty leftmost page"
        );
    }
}
#[test]
fn interop_commits() {
    run_shape("commits");
}
#[test]
fn interop_subtree_typed() {
    if let Some(st) = run_shape("subtree_typed") {
        assert!(st.subtrees > 0);
        assert!(st.records[1] > 0, "subtree records in a page");
        assert!(st.records[4] > 0, "typed records in a page");
    }
}

// ── stores the reader must refuse, and damaged stores ──────────────────────────

/// A private copy of one small generated database, for tests that change files.
/// `None` when no generator is available.
fn scratch_database(name: &str) -> Option<(PathBuf, Expected)> {
    let source = source();
    if matches!(source, Source::Unavailable) {
        skipped(name);
        return None;
    }
    let base = std::env::temp_dir()
        .join(format!("psitri_interop_{}", std::process::id()))
        .join(name);
    let _ = fs::remove_dir_all(&base);
    match &source {
        Source::Generator(gen) => generate(gen, &base, 11, "prefix"),
        Source::Pregenerated(dir) => {
            let from = dir.join(format!("prefix-{}", seeds()[0]));
            copy_dir(&from.join("db"), &base.join("db"));
            fs::copy(from.join("expected.txt"), base.join("expected.txt")).unwrap();
        }
        Source::Unavailable => unreachable!(),
    }
    let e = parse_expected(&base.join("expected.txt"));
    Some((base, e))
}
fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.metadata().unwrap().is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            fs::copy(entry.path(), dest).unwrap();
        }
    }
}
fn drop_scratch(base: &Path) {
    let _ = fs::remove_dir_all(base);
    if let Some(parent) = base.parent() {
        let _ = fs::remove_dir(parent);
    }
}
fn write_at(path: &Path, offset: u64, bytes: &[u8]) {
    use std::io::{Seek, SeekFrom, Write};
    let mut f = fs::OpenOptions::new().write(true).open(path).unwrap();
    f.seek(SeekFrom::Start(offset)).unwrap();
    f.write_all(bytes).unwrap();
}
fn read_at(path: &Path, offset: u64, len: usize) -> Vec<u8> {
    use std::io::{Seek, SeekFrom};
    let mut f = fs::File::open(path).unwrap();
    f.seek(SeekFrom::Start(offset)).unwrap();
    let mut buf = vec![0u8; len];
    f.read_exact(&mut buf).unwrap();
    buf
}

#[test]
fn refuses_stores_it_must_not_read() {
    use sal_art_ref::Error;
    let Some((base, _)) = scratch_database("refusals") else {
        return;
    };
    let _guard = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let db = base.join("db");
    let open = || Database::open_read_only(&db).map(|_| ());
    open().expect("the untouched copy opens");

    // not closed cleanly: the shutdown record says a writer still owns the store
    let record = fs::read(db.join("shutdown")).unwrap();
    assert_eq!(record.len(), 128);
    let mut owned = b"sal-shutdown-record-v1\nstate=open\nboot=none\n".to_vec();
    owned.resize(128, b'\n');
    fs::write(db.join("shutdown"), &owned).unwrap();
    assert!(
        matches!(open(), Err(Error::NotCleanlyClosed { .. })),
        "state=open must be refused"
    );
    fs::remove_file(db.join("shutdown")).unwrap();
    assert!(
        matches!(open(), Err(Error::NotCleanlyClosed { .. })),
        "no record must be refused"
    );
    fs::write(db.join("shutdown"), b"garbage").unwrap();
    assert!(matches!(open(), Err(Error::NotCleanlyClosed { .. })));
    fs::write(db.join("shutdown"), &record).unwrap();
    open().expect("restored");

    // another layout version, another struct size, another magic
    let header = db.join("header");
    let stamp = read_at(&header, 0, 16);
    let layout = u64::from_le_bytes(stamp[8..16].try_into().unwrap());
    assert_eq!(layout >> 48, 1, "layout_version");
    for bad in [
        (2u64 << 48) | (layout & 0xFFFF_FFFF_FFFF),
        layout + 64,
        0x1234,
    ] {
        write_at(&header, 8, &bad.to_le_bytes());
        match open() {
            Err(Error::IncompatibleStore { found_layout, .. }) => assert_eq!(found_layout, bad),
            other => panic!("layout stamp {bad:#x} must be refused, got {other:?}"),
        }
    }
    write_at(&header, 8, &stamp[8..16]);
    write_at(&header, 0, b"sal-rdh2");
    assert!(
        matches!(open(), Err(Error::IncompatibleStore { .. })),
        "another magic must be refused"
    );
    write_at(&header, 0, &stamp[..8]);
    open().expect("restored");
    // a header cut short of the struct its stamp names
    let whole = fs::metadata(&header).unwrap().len();
    fs::OpenOptions::new()
        .write(true)
        .open(&header)
        .unwrap()
        .set_len(4096)
        .unwrap();
    assert!(matches!(open(), Err(Error::IncompatibleStore { .. })));
    fs::OpenOptions::new()
        .write(true)
        .open(&header)
        .unwrap()
        .set_len(whole)
        .unwrap();
    open().expect("restored (the header's tail is not read)");

    // object types that are not the Large Engine's
    let types = fs::read(db.join("types.bin")).unwrap();
    let mut other = types.clone();
    other[8 + 5] |= 1; // type 40
    fs::write(db.join("types.bin"), &other).unwrap();
    assert!(matches!(open(), Err(Error::Unsupported(_))));
    fs::write(db.join("types.bin"), &types).unwrap();

    // a roots file shorter than the root table
    let roots = fs::read(db.join("roots")).unwrap();
    fs::write(db.join("roots"), &roots[..1000]).unwrap();
    assert!(matches!(open(), Err(Error::Corrupt(_))));
    fs::write(db.join("roots"), &roots).unwrap();
    open().expect("restored");

    // a writer holds the store: the C++ writer's exclusive flock on the segment file
    {
        use std::os::unix::io::AsRawFd;
        let segs = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(db.join("segs"))
            .unwrap();
        // SAFETY: flock on a descriptor this test owns.
        assert_eq!(
            unsafe { libc::flock(segs.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        assert!(
            matches!(open(), Err(Error::Locked { .. })),
            "a writer's lock must refuse the reader"
        );
        // Given up here and not left to the close: a child process that another
        // test of this binary is starting has a copy of the descriptor until
        // its exec, and the lock would last as long.
        // SAFETY: flock on a descriptor this test owns.
        unsafe { libc::flock(segs.as_raw_fd(), libc::LOCK_UN) };
    }
    // two readers at once
    let first = Database::open_read_only(&db).unwrap();
    let second = Database::open_read_only(&db).unwrap();
    assert!(first.root(0).unwrap().root_address() == second.root(0).unwrap().root_address());
    drop((first, second));

    // no database at all
    assert!(matches!(
        Database::open_read_only(base.join("nothing")),
        Err(Error::Io { .. })
    ));
    drop_scratch(&base);
}

/// Reads everything a store holds, ignoring errors: what a caller does that must
/// never panic or run away, whatever the bytes are. Returns whether any step
/// reported an error.
fn exercise(db_dir: &Path, e: &Expected) -> bool {
    let db = match Database::open_read_only(db_dir) {
        Ok(db) => db,
        Err(_) => return true,
    };
    let mut failed = false;
    for (&index, model) in &e.roots {
        let Ok(tree) = db.root(index) else {
            failed = true;
            continue;
        };
        let limit = model.len() * 10 + 1000;
        let mut c = tree.cursor();
        let mut steps = 0;
        let mut more = c.seek_begin();
        while let Ok(true) = more {
            failed |= c.value_any().is_err();
            steps += 1;
            if steps > limit {
                break;
            }
            more = c.next();
        }
        failed |= more.is_err();
        let mut steps = 0;
        let mut more = c.seek_last();
        while let Ok(true) = more {
            steps += 1;
            if steps > limit {
                break;
            }
            more = c.prev();
        }
        failed |= more.is_err();
        for k in model.keys().step_by(7) {
            failed |= !matches!(tree.get_any(k), Ok(Some(_)));
            failed |= c.lower_bound(k).is_err();
            failed |= c.upper_bound(k).is_err();
        }
        failed |= tree.stats().is_err();
    }
    failed
}

#[test]
fn a_damaged_store_gives_errors_not_panics() {
    let Some((base, e)) = scratch_database("damage") else {
        return;
    };
    let _guard = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let db = base.join("db");
    assert!(!exercise(&db, &e), "the undamaged copy reads without error");

    // the parts of the files that hold something
    let used = |path: &Path| -> u64 {
        let bytes = fs::read(path).unwrap();
        bytes
            .iter()
            .rposition(|&b| b != 0)
            .map_or(0, |p| p as u64 + 1)
    };
    let targets = [
        (db.join("segs"), used(&db.join("segs"))),
        (
            db.join("ptrs").join("zone.bin"),
            used(&db.join("ptrs").join("zone.bin")),
        ),
        (db.join("roots"), 24 * 4),
    ];
    for (path, len) in &targets {
        assert!(*len > 0, "{} holds nothing", path.display());
    }
    // where the live objects are: damage aimed at them is damage the reader meets
    let live: Vec<(u64, u64)> = {
        let d = Database::open_read_only(&db).unwrap();
        let alloc = d.allocator();
        (0..alloc.control_blocks().capacity())
            .filter_map(|i| {
                let addr = sal_art_ref::PtrAddress(i);
                let cb = alloc.control_block(addr)?;
                if cb.ref_count() == 0 || alloc.control_blocks().is_free(addr) {
                    return None;
                }
                let obj = alloc.read_only_reader()?.resolve(addr).ok()?;
                Some((cb.loc().absolute_address(), obj.size() as u64))
            })
            .collect()
    };
    assert!(live.len() > 100, "live objects found: {}", live.len());
    let mut rng = Rng(0xDA4A6E);
    let started = Instant::now();
    let (mut rounds, mut noticed) = (0, 0);
    for round in 0..400 {
        if started.elapsed() > Duration::from_secs(240) {
            break;
        }
        let (path, len) = &targets[if round % 4 == 3 {
            1
        } else if round % 16 == 14 {
            2
        } else {
            0
        }];
        // a few scattered bytes, or one run of them, replaced by random or extreme values
        let mut saved: Vec<(u64, Vec<u8>)> = Vec::new();
        let spots = 1 + rng.below(if round % 2 == 0 { 3 } else { 200 });
        for _ in 0..spots {
            let n = 1 + rng.below(if round % 5 == 0 { 64 } else { 4 });
            let at = if path.ends_with("segs") && round % 3 != 0 {
                // inside a live object; half of the time in its first cacheline
                let (offset, size) = live[rng.below(live.len())];
                let within = if rng.below(2) == 0 {
                    size.min(128)
                } else {
                    size
                };
                offset + rng.below((within as usize).saturating_sub(n).max(1)) as u64
            } else {
                rng.below((*len as usize).saturating_sub(n).max(1)) as u64
            };
            saved.push((at, read_at(path, at, n)));
            let fill: Vec<u8> = match rng.below(4) {
                0 => vec![0xFF; n],
                1 => vec![0; n],
                _ => (0..n).map(|_| rng.below(256) as u8).collect(),
            };
            write_at(path, at, &fill);
        }
        noticed += exercise(&db, &e) as u32;
        rounds += 1;
        for (at, bytes) in saved.iter().rev() {
            write_at(path, *at, bytes);
        }
    }
    assert!(!exercise(&db, &e), "the restored copy reads without error");
    eprintln!(
        "damage: {rounds} damaged stores ({} live objects) read without a panic; {noticed} reported an error",
        live.len()
    );
    assert!(rounds >= 20 && noticed > 0);
    drop_scratch(&base);
}
