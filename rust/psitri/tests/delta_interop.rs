//! The transaction layer against the C++: the same scripted sequence of
//! operations through `psitri::delta_transaction<big_engine>` (the generator's
//! `--delta-script`, `rust/interop/cpp/delta_script.hpp`) and through
//! `DeltaTransaction<BigEngine>` here, and the same text required of both,
//! line for line: the result of every read and the committed state at the end.
//!
//! What the sequence holds is listed in `delta_script.hpp`; this file is its
//! transliteration and must draw from the generator in the same order.
//!
//! `PSITRI_DELTA_SEEDS` (default `1,2,3,4`) and `PSITRI_DELTA_OPS` (default
//! 30,000 per seed: 120,000 operations) change the size. Without a generator
//! the test prints SKIPPED and passes.
mod common;
use common::*;

use psitri::prelude::*;
use psitri::{big, BigEngine, DeltaTransaction, OpenMode, Savepoint, TxError, ABOVE_EVERY_KEY};
use std::fmt::Write as _;

fn key(r: &mut Rng) -> Vec<u8> {
    const PREFIXES: [&[u8]; 8] = [b"", b"a", b"a/", b"ab", b"b/", b"b/x/", b"zz", b"\xff\xff"];
    let p = r.below(8);
    let mut k = PREFIXES[p as usize].to_vec();
    let n = r.below(400);
    if n < 360 {
        k.extend_from_slice(n.to_string().as_bytes());
    }
    let zero = r.below(9);
    if zero == 0 {
        k.push(0);
    }
    let lengthen = r.below(50);
    if lengthen == 0 {
        let extra = 200 + r.below(800);
        k.extend(std::iter::repeat_n(b'k', extra as usize));
    }
    k
}
fn value(r: &mut Rng) -> Vec<u8> {
    let kind = r.below(5);
    let mut len = if kind == 0 {
        300 + r.below(400)
    } else {
        r.below(12)
    };
    let large = r.below(200);
    if large == 0 {
        len = 70000 + r.below(5000) * 13;
    }
    let fill = b'A' + r.below(26) as u8;
    let mut v = vec![fill; len as usize];
    let mut i = 0;
    while i < v.len() {
        v[i] = b'a' + ((i / 97) % 26) as u8;
        i += 97;
    }
    v
}

const FNV_OFFSET: u64 = 14695981039346656037;
fn mix(h: &mut u64, bytes: &[u8]) {
    let mut byte = |b: u8| {
        *h ^= b as u64;
        *h = h.wrapping_mul(1099511628211);
    };
    for b in (bytes.len() as u32).to_le_bytes() {
        byte(b);
    }
    for &b in bytes {
        byte(b);
    }
}
#[allow(non_snake_case)]
fn K(key: &[u8]) -> String {
    if key.is_empty() {
        return "-".into();
    }
    if key.len() > 40 {
        let mut h = FNV_OFFSET;
        mix(&mut h, key);
        return format!("L{}:{h:016x}", key.len());
    }
    let mut out = String::with_capacity(key.len() * 2);
    for b in key {
        write!(out, "{b:02x}").unwrap();
    }
    out
}
#[allow(non_snake_case)]
fn V(value: &[u8]) -> String {
    let mut h = FNV_OFFSET;
    mix(&mut h, value);
    format!("{}:{h:016x}", value.len())
}

/// Where a cursor is, and what it shows there.
fn at<C: MergeableCursor<Error = psitri::Error>>(c: &mut C) -> String {
    if c.is_end() {
        return "end".into();
    }
    if c.is_rend() {
        return "rend".into();
    }
    let mut out = format!("k={} v=", K(c.key()));
    let mut v = "!".to_string();
    c.get_value(|bytes| v = V(bytes)).unwrap();
    out.push_str(&v);
    out
}
fn scan<C: MergeableCursor<Error = psitri::Error>>(c: &mut C, forward: bool) -> String {
    let mut h = FNV_OFFSET;
    let mut count = 0u64;
    let mut more = if forward {
        c.seek_begin()
    } else {
        c.seek_last()
    }
    .unwrap();
    while more {
        mix(&mut h, c.key());
        c.get_value(|bytes| mix(&mut h, bytes)).unwrap();
        count += 1;
        more = if forward { c.next() } else { c.prev() }.unwrap();
    }
    format!("{count} {h:016x}")
}

/// What `delta_script::run` prints, made here; and how many range removes went
/// to the engine's transaction (both bounds given, no savepoint open).
fn replay(dir: &std::path::Path, seed: u64, ops: u64) -> (String, u64) {
    let mut out = String::new();
    let mut through_the_engine = 0u64;
    let mut cfg = big::Config::default();
    cfg.set_sync_mode(psitri::SyncMode::None);
    let db = big::Database::open(&dir.join("db"), OpenMode::CreateOnly, &cfg).unwrap();
    let ws = db.start_write_session().unwrap();
    let root = 2u32;
    let mut r = Rng::new(seed);
    let mut saved: Vec<Savepoint> = Vec::new();
    let mut tx = DeltaTransaction::<BigEngine>::new(&ws, root).unwrap();
    let committed = |out: &mut String| {
        let mut c = ws.get_root(root).unwrap().snapshot_cursor().unwrap();
        writeln!(out, "root {}", scan(&mut c, true)).unwrap();
    };
    writeln!(out, "delta-script seed {seed} ops {ops}").unwrap();
    for _ in 0..ops {
        let op = r.below(100);
        let mut k = key(&mut r);
        if op < 30 {
            let v = value(&mut r);
            let over = r.below(300);
            if over == 0 {
                let extra = r.below(10);
                k = vec![b'K'; 1025 + extra as usize];
            }
            match tx.upsert(&k, &v) {
                Ok(()) => writeln!(out, "up {} {}", K(&k), V(&v)).unwrap(),
                Err(TxError::KeyTooLong { .. }) => writeln!(out, "up E {}", k.len()).unwrap(),
                Err(e) => panic!("upsert: {e}"),
            }
        } else if op < 42 {
            let rc = tx.remove(&k).unwrap();
            writeln!(out, "rm {} {rc}", K(&k)).unwrap();
        } else if op < 52 {
            let mut got = "-".to_string();
            let found = tx.get_with(&k, |v| got = V(v)).unwrap();
            writeln!(out, "get {} {} {got}", K(&k), found as i32).unwrap();
        } else if op < 62 {
            let mut c = tx.snapshot_cursor().unwrap();
            let lower = op < 58;
            let mut ok = if lower {
                c.lower_bound(&k)
            } else {
                c.upper_bound(&k)
            }
            .unwrap();
            write!(
                out,
                "{} {} {} {}",
                if lower { "lb" } else { "ub" },
                K(&k),
                ok as i32,
                at(&mut c)
            )
            .unwrap();
            let steps = r.below(5);
            for _ in 0..steps {
                let forward = r.below(2) != 0;
                ok = if forward { c.next() } else { c.prev() }.unwrap();
                write!(
                    out,
                    " | {} {} {}",
                    if forward { "n" } else { "p" },
                    ok as i32,
                    at(&mut c)
                )
                .unwrap();
            }
            out.push('\n');
        } else if op < 70 {
            let variant = r.below(64);
            let mut lo = k;
            let mut hi = key(&mut r);
            let mut to_end = false;
            if variant < 52 {
                let narrow = r.below(16);
                if narrow != 0 {
                    let digit = r.below(10);
                    hi = lo.clone();
                    hi.push(b'0' + digit as u8);
                }
                if hi < lo {
                    std::mem::swap(&mut lo, &mut hi);
                }
            } else if variant == 52 {
                lo.clear();
            } else if variant == 53 {
                to_end = true;
            } else if variant < 59 {
                hi.clear();
            } else if lo < hi {
                std::mem::swap(&mut lo, &mut hi);
            }
            if !lo.is_empty() && !hi.is_empty() && saved.is_empty() {
                through_the_engine += 1;
            }
            let count = tx
                .remove_range(&lo, if to_end { ABOVE_EVERY_KEY } else { &hi })
                .unwrap();
            let shown = if to_end { "MAX".to_string() } else { K(&hi) };
            writeln!(out, "rr {variant} {} {shown} {count}", K(&lo)).unwrap();
        } else if op < 76 {
            if saved.len() < 4 {
                saved.push(tx.save());
                writeln!(out, "save {}", saved.len()).unwrap();
            } else {
                out.push_str("save -\n");
            }
        } else if op < 80 {
            match saved.pop() {
                Some(point) => {
                    tx.rollback(&point).unwrap();
                    writeln!(out, "rollback {}", saved.len()).unwrap();
                }
                None => out.push_str("rollback -\n"),
            }
        } else if op < 83 {
            match saved.pop() {
                Some(point) => {
                    tx.release(&point).unwrap();
                    writeln!(out, "release {}", saved.len()).unwrap();
                }
                None => out.push_str("release -\n"),
            }
        } else if op < 84 {
            if saved.len() >= 2 {
                match tx.rollback(&saved[saved.len() - 2]) {
                    Ok(()) => out.push_str("order accepted\n"),
                    Err(TxError::SavepointOrder) => out.push_str("order E\n"),
                    Err(e) => panic!("rollback: {e}"),
                }
            } else {
                out.push_str("order -\n");
            }
        } else if op < 87 {
            let mut c = tx.snapshot_cursor().unwrap();
            let forward = scan(&mut c, true);
            let reverse = scan(&mut c, false);
            writeln!(out, "scan {forward} | {reverse}").unwrap();
        } else if op < 90 {
            writeln!(out, "ck {}", tx.changed_keys()).unwrap();
        } else if op < 95 {
            // one in five of these ends the transaction, so that trees grow between commits
            let really = r.below(5);
            if really != 0 {
                let mut got = "-".to_string();
                let found = tx.get_with(&k, |v| got = V(v)).unwrap();
                writeln!(out, "get {} {} {got}", K(&k), found as i32).unwrap();
                continue;
            }
            let keep = op < 93;
            if keep {
                tx.commit().unwrap();
            } else {
                tx.abort().unwrap();
            }
            saved.clear();
            out.push_str(if keep { "commit\n" } else { "abort\n" });
            committed(&mut out);
            tx = DeltaTransaction::<BigEngine>::new(&ws, root).unwrap();
        } else if op < 97 {
            // a cursor keeps showing the state it was created on
            let mut c = tx.snapshot_cursor().unwrap();
            for _ in 0..2 {
                let other = key(&mut r);
                let write = r.below(2);
                if write != 0 {
                    let v = value(&mut r);
                    tx.upsert(&other, &v).unwrap();
                } else {
                    tx.remove(&other).unwrap();
                }
            }
            writeln!(out, "held {}", scan(&mut c, true)).unwrap();
        } else {
            // a point read through a positioned cursor, then a step
            let mut c = tx.snapshot_cursor().unwrap();
            c.lower_bound(&k).unwrap();
            let first = at(&mut c);
            let other = key(&mut r);
            let mut got = "-".to_string();
            let found = c.get_with(&other, |v| got = V(v)).unwrap();
            let still = at(&mut c);
            let forward = r.below(2) != 0;
            let ok = if forward { c.next() } else { c.prev() }.unwrap();
            writeln!(
                out,
                "cget {} {first} | {} {} {got} | {still} | {} {} {}",
                K(&k),
                K(&other),
                found as i32,
                if forward { "n" } else { "p" },
                ok as i32,
                at(&mut c)
            )
            .unwrap();
        }
    }
    tx.commit().unwrap();
    out.push_str("final\n");
    committed(&mut out);
    {
        let mut c = ws.get_root(root).unwrap().snapshot_cursor().unwrap();
        let mut more = c.seek_begin().unwrap();
        while more {
            let mut v = "!".to_string();
            c.get_value(|bytes| {
                v = if bytes.len() <= 32 {
                    format!("={}", K(bytes))
                } else {
                    V(bytes)
                }
            })
            .unwrap();
            writeln!(out, "kv {} {v}", K(c.key())).unwrap();
            more = c.next().unwrap();
        }
    }
    out.push_str("end\n");
    drop(ws);
    db.close().unwrap();
    (out, through_the_engine)
}

fn numbers(var: &str, default: &str) -> Vec<u64> {
    std::env::var(var)
        .unwrap_or_else(|_| default.into())
        .split(',')
        .map(|x| x.trim().parse().unwrap_or_else(|_| panic!("{var}")))
        .collect()
}

#[test]
fn a_delta_transaction_reads_and_commits_what_the_cpp_one_does() {
    let Some(gen) = generator() else {
        skipped("delta_interop");
        return;
    };
    let seeds = numbers("PSITRI_DELTA_SEEDS", "1,2,3,4");
    let ops = numbers("PSITRI_DELTA_OPS", "30000")[0];
    let mut total_lines = 0usize;
    let mut through_the_engine = 0u64;
    let mut kinds = std::collections::BTreeMap::<String, u64>::new();
    for &seed in &seeds {
        let cpp_dir = Scratch::new(&format!("delta-cpp-{seed}"));
        let rust_dir = Scratch::new(&format!("delta-rust-{seed}"));
        let cpp = run_generator(
            &gen,
            &[
                "--delta-script",
                cpp_dir.path().to_str().unwrap(),
                &seed.to_string(),
                &ops.to_string(),
            ],
            &cpp_dir.path().join("log"),
            "delta-script",
        );
        let (rust, engine_removes) = replay(rust_dir.path(), seed, ops);
        through_the_engine += engine_removes;
        let (mut a, mut b) = (cpp.lines(), rust.lines());
        let mut line = 0usize;
        loop {
            line += 1;
            match (a.next(), b.next()) {
                (None, None) => break,
                (x, y) if x == y => {
                    let text = x.unwrap();
                    let mut words = text.split(' ');
                    let mut kind = words.next().unwrap().to_string();
                    // the refusals and "to the end" are counted on their own
                    match (kind.as_str(), words.next()) {
                        ("up" | "order", Some("E")) => kind.push_str(" E"),
                        ("rr", Some("53")) => kind.push_str(" to the end"),
                        ("rr", Some("52")) => kind.push_str(" from the beginning"),
                        _ => {}
                    }
                    *kinds.entry(kind).or_default() += 1;
                }
                (x, y) => panic!(
                    "seed {seed}: the outputs differ at line {line}\n  C++:  {}\n  Rust: {}",
                    x.unwrap_or("<the output ends>"),
                    y.unwrap_or("<the output ends>")
                ),
            }
        }
        assert!(
            cpp.ends_with("end\n"),
            "seed {seed}: the C++ output is not complete"
        );
        total_lines += line - 1;
    }
    // The run did what it is for: every kind of line occurred.
    for kind in [
        "up",
        "rm",
        "get",
        "lb",
        "ub",
        "rr",
        "save",
        "rollback",
        "release",
        "order",
        "scan",
        "ck",
        "commit",
        "abort",
        "root",
        "held",
        "cget",
        "kv",
        "up E",
        "order E",
        "rr to the end",
        "rr from the beginning",
    ] {
        assert!(
            kinds.get(kind).copied().unwrap_or(0) > 0,
            "no `{kind}` line in the run"
        );
    }
    assert!(
        through_the_engine > 0,
        "no range remove went to the engine's transaction"
    );
    eprintln!(
        "delta_interop: {} seeds x {ops} operations, {total_lines} identical lines, {through_the_engine} \
         range removes through the engine's transaction; by kind: {kinds:?}",
        seeds.len()
    );
}
