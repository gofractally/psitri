//! The writer against a model: random upserts, removes, range removes, point
//! reads, `lower_bound` / `upper_bound`, short scans, commits, aborts, snapshots
//! held across later writes, and a close and reopen every few thousand
//! operations, checked against a `BTreeMap` at every step that reads and in full
//! at every reopen.
//!
//! The keys are chosen so that the tree takes every form: counters (dense
//! routers of every tier and, as they are removed, the way back down), bytes in
//! windows (the one-cacheline window routers), random bytes of every length up
//! to 1,024 under long shared prefixes (dividers longer than a router's prefix,
//! records with their key outside the page), text over a small alphabet (deep
//! chains). The values are of every storage class: in the page, in a record of
//! their own, megabytes, and a few larger than a segment (chunked).
//!
//! `PSITRI_MODEL_OPS` sets the operations per seed (default 100,000; three
//! seeds), `PSITRI_MODEL_SEEDS` the seeds. When the C++ generator is there, the
//! store each seed leaves is verified by it too.
mod common;
use common::*;
use sal_art_ref::{Database, OpenMode, RadixKind, Snapshot, Transaction, Tree, ABOVE_EVERY_KEY};
use std::collections::BTreeMap;
use std::ops::Bound;
use std::rc::Rc;

type Map = BTreeMap<Vec<u8>, Rc<Vec<u8>>>;
/// What a change replaced, for an abort: the key and the value it had.
type Undo = Vec<(Vec<u8>, Option<Rc<Vec<u8>>>)>;

/// The branch byte of child `i` of window group `group`: adjacent bytes (a window
/// of 32), every second byte (64), every fourth of twenty (128), and scattered.
/// The strides are powers of two so that a divider between two children, which is
/// snapped toward trailing zero bits, is the upper child's own byte: the router
/// then has one branch per child.
fn window_byte(group: u8, i: u8) -> u8 {
    match group {
        0 => 100 + i,
        1 => 20 + 2 * i,
        2 => 16 + 4 * (i % 20),
        _ => i.wrapping_mul(37),
    }
}

/// A key, and whether its value should be of a size that keeps a page to a
/// dozen or two entries (so that a few thousand keys make the hundreds of pages,
/// and so the dividers, that wide routers come from).
fn key_of(r: &mut Rng, prefixes: &[Vec<u8>]) -> (Vec<u8>, bool) {
    let class = r.below(100);
    let key = match class {
        // counters: dense fan-outs
        0..=34 => (r.below(30_000) as u32).to_be_bytes().to_vec(),
        // bytes in a window of 32, 64 or 128, or scattered
        35..=54 => {
            let group = r.below(4) as u8;
            let mut k = vec![b'w', group, window_byte(group, r.below(22) as u8)];
            k.extend_from_slice(&(r.below(150) as u16).to_be_bytes());
            k
        }
        // random bytes of every length, most under a long shared prefix
        55..=74 => {
            let mut k = if r.below(4) != 0 {
                prefixes[r.below(prefixes.len() as u64) as usize].clone()
            } else {
                Vec::new()
            };
            let room = 1024 - k.len();
            let c = r.below(100);
            let n = if c < 60 {
                r.below(12)
            } else if c < 90 {
                r.below(60)
            } else {
                r.below(1025)
            } as usize;
            let tail = r.bytes(n.min(room));
            k.extend_from_slice(&tail);
            k
        }
        // text over a small alphabet: every prefix of a key is likely a key
        75..=91 => {
            let n = r.below(40) as usize;
            r.text(n, 3)
        }
        // sparse 8-byte keys
        _ => r.next().to_be_bytes().to_vec(),
    };
    (key, class < 55)
}

fn value_of(r: &mut Rng, big_left: &mut u32, padded: bool) -> Vec<u8> {
    let c = r.below(10_000);
    let n = if padded && c < 9_700 {
        60 + r.below(50)
    } else if c < 8_500 {
        r.below(90)
    } else if c < 9_800 {
        100 + r.below(3_000)
    } else if c < 9_990 {
        20_000 + r.below(200_000)
    } else if c < 9_998 {
        2_100_000 + r.below(3_000_000)
    } else if *big_left > 0 {
        *big_left -= 1;
        33 * 1024 * 1024 + r.below(1_000_000)
    } else {
        r.below(90)
    } as usize;
    // (cheap to make and to compare: a long value is one repeated word)
    if n > 4096 {
        let word = r.next().to_le_bytes();
        let mut v = Vec::with_capacity(n);
        while v.len() < n {
            v.extend_from_slice(&word[..(n - v.len()).min(8)]);
        }
        v
    } else {
        r.bytes(n)
    }
}

fn check_map(what: &str, tree: Tree<'_>, m: &Map) {
    let mut c = tree.cursor();
    let mut it = m.iter();
    let mut more = c.seek_begin().unwrap();
    let mut n = 0usize;
    while more {
        let (k, v) = it
            .next()
            .unwrap_or_else(|| panic!("{what}: the tree has more keys, first {}", hex(c.key())));
        assert!(
            c.key() == k.as_slice(),
            "{what}: entry {n} is {} where the model has {}",
            hex(c.key()),
            hex(k)
        );
        let got = c.value().unwrap().unwrap();
        assert!(got.as_ref() == v.as_slice(), "{what}: value of {}", hex(k));
        more = c.next().unwrap();
        n += 1;
    }
    if let Some((k, _)) = it.next() {
        panic!("{what}: the tree ends before {} (after {n} keys)", hex(k));
    }
}

/// One reading or writing operation on the transaction and the model. An undo
/// record is pushed for every change, for an abort.
#[allow(clippy::too_many_arguments)]
fn one_op(
    tx: &mut Transaction<'_, '_>,
    m: &mut Map,
    undo: &mut Undo,
    r: &mut Rng,
    prefixes: &[Vec<u8>],
    big_left: &mut u32,
    purge: bool,
) {
    // a key the model holds (the first at or after a random one), or a fresh one
    let (fresh, padded) = key_of(r, prefixes);
    let existing = m
        .range::<Vec<u8>, _>((Bound::Included(&fresh), Bound::Unbounded))
        .next()
        .or_else(|| m.iter().next())
        .map(|(k, _)| k.clone());
    let pick = r.below(100);
    let (upserts, removes) = if purge { (5, 70) } else { (50, 17) };
    if pick < upserts {
        let k = if r.below(4) == 0 {
            existing.unwrap_or(fresh)
        } else {
            fresh
        };
        let v = Rc::new(value_of(r, big_left, padded));
        tx.upsert(&k, &v).unwrap();
        undo.push((k.clone(), m.insert(k, v)));
    } else if pick < upserts + removes {
        let k = if r.below(3) != 0 {
            existing.unwrap_or(fresh)
        } else {
            fresh
        };
        let removed = tx.remove(&k).unwrap();
        let old = m.remove(&k);
        assert_eq!(removed, old.is_some(), "remove of {}", hex(&k));
        if old.is_some() {
            undo.push((k, old));
        }
    } else if pick < upserts + removes + 1 {
        // a range: usually a few keys, now and then many, rarely to the end
        let lower = existing.unwrap_or(fresh);
        let wide = r.below(400);
        let upper: Vec<u8> = if wide == 0 && !purge {
            ABOVE_EVERY_KEY.to_vec()
        } else {
            let take = if wide < 4 {
                200
            } else {
                1 + r.below(4) as usize
            };
            m.range::<Vec<u8>, _>((Bound::Included(&lower), Bound::Unbounded))
                .nth(take)
                .map(|(k, _)| k.clone())
                .unwrap_or_else(|| ABOVE_EVERY_KEY.to_vec())
        };
        let gone: Vec<Vec<u8>> = if upper == ABOVE_EVERY_KEY {
            m.range::<Vec<u8>, _>((Bound::Included(&lower), Bound::Unbounded))
                .map(|(k, _)| k.clone())
                .collect()
        } else {
            m.range::<Vec<u8>, _>((Bound::Included(&lower), Bound::Excluded(&upper)))
                .map(|(k, _)| k.clone())
                .collect()
        };
        let n = tx.remove_range_counted(&lower, &upper).unwrap();
        assert_eq!(
            n as usize,
            gone.len(),
            "range [{}, {})",
            hex(&lower),
            hex(&upper)
        );
        for k in gone {
            let old = m.remove(&k);
            undo.push((k, old));
        }
        // an inverted range removes nothing
        assert_eq!(tx.remove_range_counted(&upper, &lower).unwrap(), 0);
    } else if pick < 85 {
        let k = if r.below(2) != 0 {
            existing.unwrap_or(fresh)
        } else {
            fresh
        };
        let got = tx.get(&k).unwrap();
        match m.get(&k) {
            Some(v) => assert!(got.as_deref() == Some(v.as_slice()), "get {}", hex(&k)),
            None => assert!(got.is_none(), "get finds the absent key {}", hex(&k)),
        }
    } else {
        // lower_bound and upper_bound, and a few steps from there
        let mut c = tx.cursor();
        let found = c.lower_bound(&fresh).unwrap();
        let mut it = m.range::<Vec<u8>, _>((Bound::Included(&fresh), Bound::Unbounded));
        let steps = r.below(6);
        let mut more = found;
        for step in 0..=steps {
            match it.next() {
                Some((k, v)) => {
                    assert!(
                        more && c.key() == k.as_slice(),
                        "lower_bound({}) step {step}",
                        hex(&fresh)
                    );
                    assert!(c.value().unwrap().unwrap().as_ref() == v.as_slice());
                }
                None => {
                    assert!(
                        !more,
                        "lower_bound({}) step {step}: past the end",
                        hex(&fresh)
                    );
                    break;
                }
            }
            more = c.next().unwrap();
        }
        let floor = c.upper_bound(&fresh).unwrap();
        let mut back = m
            .range::<Vec<u8>, _>((Bound::Unbounded, Bound::Included(&fresh)))
            .rev();
        let mut more = floor;
        for step in 0..=steps {
            match back.next() {
                Some((k, _)) => assert!(more && c.key() == k.as_slice(), "upper_bound step {step}"),
                None => {
                    assert!(
                        !more,
                        "upper_bound({}) step {step}: before the first",
                        hex(&fresh)
                    );
                    break;
                }
            }
            more = c.prev().unwrap();
        }
    }
}

fn run_seed(seed: u64, total_ops: u64) -> std::collections::BTreeSet<u8> {
    let scratch = Scratch::new(&format!("model-{seed}"));
    let dir = scratch.path().join("db");
    let root = (seed * 131 % 1024) as u32;
    let mut r = Rng::new(seed);
    let prefixes: Vec<Vec<u8>> = (0..6)
        .map(|i| {
            let n = [30usize, 90, 200, 400, 700, 1000][i];
            if i % 2 == 0 {
                r.bytes(n)
            } else {
                r.text(n, 2)
            }
        })
        .collect();
    let mut m = Map::new();
    let mut big_left = 2u32;
    let mut ops = 0u64;
    let mut kinds = std::collections::BTreeSet::new();
    let mut sessions = 0;
    let mut stats = (0u64, 0u64, 0u64, 0u64); // commits, aborts, snapshots, reopens
    while ops < total_ops {
        let db = Database::open(&dir, OpenMode::CreateOrOpen).unwrap();
        {
            // at every reopen: the whole tree, and what it is made of
            let mut rs = db.start_read_session();
            let snap = rs.snapshot(root).unwrap();
            let tree = rs.snapshot_tree(&snap).unwrap();
            check_map(&format!("seed {seed}, reopen at {ops} ops"), tree, &m);
            let st = tree.stats().unwrap();
            if std::env::var_os("PSITRI_MODEL_TRACE").is_some() {
                eprintln!(
                    "  seed {seed} at {ops}: {} keys, objects by kind {:?}",
                    m.len(),
                    st.objects
                );
            }
            for kind in [
                RadixKind::SetlistU8,
                RadixKind::C1_32,
                RadixKind::C1_64,
                RadixKind::C1_128,
                RadixKind::BitsetR2,
                RadixKind::BitsetR4,
                RadixKind::Full,
                RadixKind::Page,
                RadixKind::KeyVal,
                RadixKind::ValueChunk,
            ] {
                if st.count(kind) != 0 {
                    kinds.insert(kind as u8);
                }
            }
        }
        let mut ws = db.start_write_session().unwrap();
        let mut snaps: Vec<(Snapshot, Map, u64)> = Vec::new();
        let mut session_end = ops + 3000 + r.below(4000);
        sessions += 1;
        if sessions <= 2 {
            // The first two sessions fill the tree with what makes wide routers.
            // First every child of each window group, lowest byte first (a window
            // router's first byte is the lowest branch it had when it was made);
            // then a fifth of the counters in a random order. A few hundred keys to
            // a commit. The random operations that follow shrink and regrow it.
            let mut keys: Vec<Vec<u8>> = Vec::new();
            if sessions == 1 {
                // child by child across the groups: the router of each group is
                // then under a router that tells the groups apart from the start,
                // and has no prefix of its own (a window router cannot have one)
                for i in 0..22u8 {
                    for group in 0..4u8 {
                        if group == 2 && i >= 20 {
                            continue;
                        }
                        for c in 0..60u16 {
                            let mut k = vec![b'w', group, window_byte(group, i)];
                            k.extend_from_slice(&c.to_be_bytes());
                            keys.push(k);
                        }
                    }
                }
            } else {
                keys.extend((0..30_000u32).step_by(5).map(|c| c.to_be_bytes().to_vec()));
                for i in (1..keys.len()).rev() {
                    keys.swap(i, r.below(i as u64 + 1) as usize);
                }
            }
            for chunk in keys.chunks(400) {
                let mut tx = ws.start_transaction(root).unwrap();
                for k in chunk {
                    let v = Rc::new(value_of(&mut r, &mut big_left, true));
                    tx.upsert(k, &v).unwrap();
                    m.insert(k.clone(), v);
                    ops += 1;
                }
                tx.commit().unwrap();
                stats.0 += 1;
            }
            session_end = ops;
        }
        // every fourth session starts by removing most of what is there
        let mut purge_left = if sessions % 4 == 0 { m.len() as u64 } else { 0 };
        while ops < session_end && ops < total_ops {
            if r.below(5) == 0 && snaps.len() < 4 {
                snaps.push((ws.get_root(root).unwrap(), m.clone(), ops));
                stats.2 += 1;
            }
            let mut undo = Undo::new();
            let mut tx = ws.start_transaction(root).unwrap();
            let tx_ops = 1 + r.below(150);
            let mut mid: Option<(Snapshot, Map, u64)> = None;
            for i in 0..tx_ops {
                one_op(
                    &mut tx,
                    &mut m,
                    &mut undo,
                    &mut r,
                    &prefixes,
                    &mut big_left,
                    purge_left > 0,
                );
                purge_left = purge_left.saturating_sub(1);
                ops += 1;
                if i == tx_ops / 2 && r.below(6) == 0 && mid.is_none() {
                    // the working tree, held in the middle of the transaction
                    mid = Some((tx.snapshot().unwrap(), m.clone(), ops));
                    stats.2 += 1;
                }
            }
            if r.below(8) == 0 {
                tx.abort().unwrap();
                for (k, old) in undo.into_iter().rev() {
                    match old {
                        Some(v) => m.insert(k, v),
                        None => m.remove(&k),
                    };
                }
                stats.1 += 1;
            } else {
                tx.commit().unwrap();
                stats.0 += 1;
            }
            snaps.extend(mid);
            // snapshots taken earlier read as they did then, whatever was written since
            while snaps.len() > 3 || (!snaps.is_empty() && r.below(6) == 0) {
                let (snap, then, at) = snaps.swap_remove(r.below(snaps.len() as u64) as usize);
                check_map(
                    &format!("seed {seed}: snapshot of {at} ops, read at {ops}"),
                    ws.snapshot_tree(&snap).unwrap(),
                    &then,
                );
                ws.release_snapshot(snap).unwrap();
            }
        }
        for (snap, then, at) in snaps {
            check_map(
                &format!("seed {seed}: snapshot of {at} ops, read at session end"),
                ws.snapshot_tree(&snap).unwrap(),
                &then,
            );
            ws.release_snapshot(snap).unwrap();
        }
        ws.finish().unwrap();
        db.close().unwrap();
        stats.3 += 1;
    }
    eprintln!(
        "model seed {seed}: {ops} operations, {} keys at the end, {} commits, {} aborts, \
         {} snapshots, {} reopens, object kinds seen {kinds:?}",
        m.len(),
        stats.0,
        stats.1,
        stats.2,
        stats.3
    );
    // the store as it was left: read once more, and by the C++ if it is there
    {
        let db = Database::open_read_only(&dir).unwrap();
        check_map(&format!("seed {seed}: final"), db.root(root).unwrap(), &m);
    }
    if let Some(gen) = generator() {
        let mut e = Expected {
            shape: "model".into(),
            seed,
            ..Default::default()
        };
        e.roots.insert(
            root,
            m.iter()
                .map(|(k, v)| (k.clone(), Val::Bytes(v.as_ref().clone())))
                .collect(),
        );
        add_absent(&mut e, &mut r);
        write_expected(&scratch.path().join("expected.txt"), &e);
        cpp_verify(&gen, scratch.path(), &format!("model seed {seed}"));
    } else {
        skipped("the C++ verification of the model test's stores");
    }
    kinds
}

#[test]
fn random_operations_against_a_btreemap() {
    let total: u64 = std::env::var("PSITRI_MODEL_OPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(100_000);
    let seeds: Vec<u64> = match std::env::var("PSITRI_MODEL_SEEDS") {
        Ok(s) => s.split(',').map(|x| x.trim().parse().unwrap()).collect(),
        Err(_) => vec![11, 12, 13],
    };
    let mut kinds = std::collections::BTreeSet::new();
    for seed in seeds {
        kinds.extend(run_seed(seed, total));
    }
    // every router tier, pages, records of their own and chunks were in the trees
    for kind in [
        RadixKind::SetlistU8,
        RadixKind::C1_32,
        RadixKind::C1_64,
        RadixKind::C1_128,
        RadixKind::BitsetR2,
        RadixKind::BitsetR4,
        RadixKind::Full,
        RadixKind::Page,
        RadixKind::KeyVal,
        RadixKind::ValueChunk,
    ] {
        assert!(
            kinds.contains(&(kind as u8)),
            "no {kind:?} was ever in a tree"
        );
    }
}
