//! The Large Engine behind the public interface, beyond the portable
//! contract: what the psibase node calls (`psitriStorage.cpp`) and what the
//! handles promise.
//!
//! * byte-range reads of values in a page, in one external allocation and in
//!   several (chunked), through a transaction, a snapshot and a cursor, at
//!   every boundary between allocations;
//! * trees that are in no root, trees stored under keys, a root replaced by a
//!   tree, the node's "root list"; the store these leave is given to the C++
//!   (`--verify`: read as written, read after `full_verify`, and as many
//!   objects allocated as reachable);
//! * the node's reads through changes kept aside (`PooledDeltaStore`, marks,
//!   `MergedCursor` over a tree and over nothing);
//! * the rules of the handles: a second writer on a root, a write from inside
//!   a read's callback, closing, a full store.
mod common;
use common::*;

use psitri::adb::MergeableCursor;
use psitri::{
    big, is_storage_full, BigEngine, DeltaTransaction, EmptyCursor, Error, MergedCursor, OpenMode,
    PooledDeltaStore, SyncMode, TxError, READ_ALL,
};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

fn config(sync: SyncMode) -> big::Config {
    <BigEngine as TestEngine>::config(sync)
}
fn pattern(len: usize, salt: u64) -> Vec<u8> {
    (0..len as u64)
        .map(|i| {
            ((i ^ (i >> 13))
                .wrapping_mul(31)
                .wrapping_add(i >> 20)
                .wrapping_add(salt)) as u8
        })
        .collect()
}
fn slice(value: &[u8], offset: u64, length: u64) -> &[u8] {
    let start = offset.min(value.len() as u64) as usize;
    let count = length.min((value.len() - start) as u64) as usize;
    &value[start..start + count]
}

// ── range reads ────────────────────────────────────────────────────────────────

/// One way of reading a range of a key's value: the bytes, and where they are.
type RangeRead<'a> = &'a mut dyn FnMut(&[u8], u64, u64) -> Option<(Vec<u8>, usize)>;

/// The places where the value of `key` goes from one allocation to the next:
/// within an allocation a one-byte read at `offset` is lent from an address
/// that advances with the offset.
fn boundaries(read: RangeRead<'_>, key: &[u8], len: u64) -> Vec<u64> {
    let mut at = |offset: u64| read(key, offset, 1).unwrap().1 as u64;
    let mut found = Vec::new();
    let mut start = 0u64;
    while start < len {
        let base = at(start);
        let same = |offset: u64, here: u64| here.wrapping_sub(base) == offset - start;
        let last = at(len - 1);
        if same(len - 1, last) {
            break;
        }
        // the first offset that is not in the allocation `start` is in
        let (mut lo, mut hi) = (start, len - 1);
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            let here = at(mid);
            if same(mid, here) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        found.push(hi);
        start = hi;
    }
    found
}

fn check_ranges(
    what: &str,
    read: RangeRead<'_>,
    key: &[u8],
    value: &[u8],
    cuts: &[u64],
    rng: &mut Rng,
) {
    let len = value.len() as u64;
    let mut cases: Vec<(u64, u64)> = vec![
        (0, READ_ALL),
        (0, 0),
        (0, 1),
        (len, 0),
        (len, 1),
        (len + 1, 1),
        (len.saturating_sub(1), 9),
        (READ_ALL, READ_ALL),
        (READ_ALL, 0),
        (7, READ_ALL),
        (len / 2, READ_ALL),
    ];
    for &cut in cuts {
        // around a boundary: ending at it, starting at it, crossing it
        for (before, after) in [(1, 1), (5, 7), (0, 3), (3, 0), (4096, 4096), (1, 0), (0, 1)] {
            cases.push((cut.saturating_sub(before), before.min(cut) + after));
        }
    }
    if cuts.len() >= 2 {
        // across two boundaries: three allocations in one range
        cases.push((cuts[0] - 10, cuts[1] - cuts[0] + 20));
    }
    for _ in 0..60 {
        let offset = rng.below(len + 2);
        let length = match rng.below(4) {
            0 => rng.below(64),
            1 => rng.below(70_000),
            2 => READ_ALL,
            _ => rng.below(len + 2),
        };
        cases.push((offset, length));
    }
    for (offset, length) in cases {
        let expected = slice(value, offset, length);
        let (got, _) = read(key, offset, length)
            .unwrap_or_else(|| panic!("{what}: [{offset}, +{length}) of a present key is found"));
        assert!(
            got == expected,
            "{what}: range [{offset}, +{length}) of {} bytes",
            value.len()
        );
    }
    assert!(read(b"missing", 0, 0).is_none(), "{what}: a missing key");
}

#[test]
fn ranges_of_values_in_a_page_in_one_allocation_and_in_several() {
    let temp = Scratch::new("big-ranges");
    let values: Vec<(&[u8], Vec<u8>)> = vec![
        (b"empty", Vec::new()),
        (b"tiny", pattern(5, 1)),
        (b"page", pattern(200, 2)),
        (b"external", pattern(64 * 1024, 3)),
        (b"three-megabytes", pattern(3 * 1024 * 1024, 4)),
        (b"chunked", pattern(70 * 1024 * 1024, 5)),
    ];
    let mut rng = Rng::new(31);
    let mut cuts_by_key: BTreeMap<&[u8], Vec<u64>> = BTreeMap::new();
    {
        let db = big::Database::open(temp.path(), OpenMode::CreateOnly, &config(SyncMode::None))
            .unwrap();
        let ws = db.start_write_session().unwrap();
        let mut tx = ws.start_transaction(0).unwrap();
        for (key, value) in &values {
            tx.upsert(key, value).unwrap();
        }
        // through the transaction, before commit
        for (key, value) in &values {
            let mut read = |k: &[u8], offset: u64, length: u64| {
                let mut out = None;
                tx.get_range_with(
                    k,
                    |v| out = Some((v.to_vec(), v.as_ptr() as usize)),
                    offset,
                    length,
                )
                .unwrap();
                out
            };
            let cuts = boundaries(&mut read, key, value.len() as u64);
            check_ranges("transaction", &mut read, key, value, &cuts, &mut rng);
            cuts_by_key.insert(key, cuts);
        }
        // a value in one allocation has no boundary; 70 MiB is a head and at
        // least two chunks (a chunk holds just under 32 MiB)
        for (key, _) in &values[..5] {
            assert!(
                cuts_by_key[key].is_empty(),
                "{:?}",
                String::from_utf8_lossy(key)
            );
        }
        assert!(
            cuts_by_key[&b"chunked"[..]].len() >= 2,
            "{:?}",
            cuts_by_key[&b"chunked"[..]]
        );
        tx.commit().unwrap();

        let snapshot = ws.get_root(0).unwrap();
        let mut cursor = snapshot.snapshot_cursor().unwrap();
        for (key, value) in &values {
            let cuts = &cuts_by_key[key];
            // an owned snapshot
            let mut read = |k: &[u8], offset: u64, length: u64| {
                let mut out = None;
                snapshot
                    .get_range_with(
                        k,
                        |v| out = Some((v.to_vec(), v.as_ptr() as usize)),
                        offset,
                        length,
                    )
                    .unwrap();
                out
            };
            assert_eq!(&boundaries(&mut read, key, value.len() as u64), cuts);
            check_ranges("snapshot", &mut read, key, value, cuts, &mut rng);
            // a cursor's point reads
            let mut read = |k: &[u8], offset: u64, length: u64| {
                let mut out = None;
                cursor
                    .get_range_with(
                        k,
                        |v| out = Some((v.to_vec(), v.as_ptr() as usize)),
                        offset,
                        length,
                    )
                    .unwrap();
                out
            };
            check_ranges("cursor point read", &mut read, key, value, cuts, &mut rng);
            // the value at a cursor's position
            assert!(cursor.lower_bound(key).unwrap());
            assert_eq!(cursor.key(), *key);
            assert_eq!(cursor.value_size().unwrap(), Some(value.len() as u64));
            let mut read = |k: &[u8], offset: u64, length: u64| {
                if k != *key {
                    return None; // (the missing key of check_ranges)
                }
                let mut out = None;
                cursor
                    .get_value_range(
                        |v| out = Some((v.to_vec(), v.as_ptr() as usize)),
                        offset,
                        length,
                    )
                    .unwrap();
                out
            };
            check_ranges("cursor position", &mut read, key, value, cuts, &mut rng);
            assert_eq!(cursor.key(), *key, "reading does not move the cursor");
        }
        // a range inside one allocation is lent from the allocation: the same
        // address as the whole value's bytes at that offset
        let mut whole = 0usize;
        assert!(snapshot
            .get_with(b"three-megabytes", |v| whole = v.as_ptr() as usize)
            .unwrap());
        let mut part = 0usize;
        assert!(snapshot
            .get_range_with(
                b"three-megabytes",
                |v| part = v.as_ptr() as usize,
                1_000_000,
                4096
            )
            .unwrap());
        assert_eq!(part, whole + 1_000_000);
        drop(cursor);
        drop(snapshot);
        drop(ws);
        db.close().unwrap();
    }
    // the same from a store opened read-only
    let db = big::Database::open(temp.path(), OpenMode::ReadOnly, &config(SyncMode::None)).unwrap();
    let snapshot = db.start_read_session().unwrap().get_root(0).unwrap();
    for (key, value) in &values {
        let mut read = |k: &[u8], offset: u64, length: u64| {
            let mut out = None;
            snapshot
                .get_range_with(
                    k,
                    |v| out = Some((v.to_vec(), v.as_ptr() as usize)),
                    offset,
                    length,
                )
                .unwrap();
            out
        };
        check_ranges(
            "read-only",
            &mut read,
            key,
            value,
            &cuts_by_key[key],
            &mut rng,
        );
    }
}

/// Ranges of the values of a store the C++ wrote (the generator's `large`
/// shape: 64 KiB to 5 MiB in one allocation, 33, 40 and 70 MiB chunked, with
/// the head and chunk sizes the C++ chose). The whole values are what
/// `sal_art_ref`'s interop tests hold against the C++ reader; here every range
/// must be the slice of the whole.
#[test]
fn ranges_of_values_the_cpp_wrote() {
    let Some(gen) = generator() else {
        skipped("big_engine: ranges of C++-written values");
        return;
    };
    let temp = Scratch::new("big-ranges-cpp");
    let dir = temp.path();
    run_generator(
        &gen,
        &[dir.to_str().unwrap(), "1", "large"],
        &dir.join("log"),
        "large",
    );
    let db =
        big::Database::open(&dir.join("db"), OpenMode::ReadOnly, &config(SyncMode::None)).unwrap();
    let rs = db.start_read_session().unwrap();
    let mut rng = Rng::new(8);
    let (mut values, mut chunked, mut most_cuts) = (0, 0, 0);
    for root in 0..8 {
        let tree = rs.get_root(root).unwrap();
        let mut cursor = tree.snapshot_cursor().unwrap();
        let mut more = cursor.seek_begin().unwrap();
        while more {
            let key = cursor.key().to_vec();
            let whole = cursor
                .value()
                .unwrap()
                .expect("the large shape holds byte values");
            assert_eq!(cursor.value_size().unwrap(), Some(whole.len() as u64));
            let mut read = |k: &[u8], offset: u64, length: u64| {
                let mut out = None;
                tree.get_range_with(
                    k,
                    |v| out = Some((v.to_vec(), v.as_ptr() as usize)),
                    offset,
                    length,
                )
                .unwrap();
                out
            };
            let cuts = boundaries(&mut read, &key, whole.len() as u64);
            check_ranges("C++-written", &mut read, &key, &whole, &cuts, &mut rng);
            let mut read = |k: &[u8], offset: u64, length: u64| {
                if k != key {
                    return None;
                }
                let mut out = None;
                cursor
                    .get_value_range(
                        |v| out = Some((v.to_vec(), v.as_ptr() as usize)),
                        offset,
                        length,
                    )
                    .unwrap();
                out
            };
            check_ranges(
                "C++-written, at a cursor",
                &mut read,
                &key,
                &whole,
                &cuts,
                &mut rng,
            );
            values += 1;
            chunked += !cuts.is_empty() as usize;
            most_cuts = most_cuts.max(cuts.len());
            more = cursor.next().unwrap();
        }
    }
    assert!(
        values >= 8 && chunked >= 3 && most_cuts >= 2,
        "{values} values, {chunked} chunked, {most_cuts} cuts"
    );
}

// ── trees in no root, subtrees, root exchange; judged by the C++ ───────────────

/// A model of a tree whose values are bytes or nested trees, and the
/// generator's "expected" file made from it.
#[derive(Clone, Debug, PartialEq)]
enum Val {
    Bytes(Vec<u8>),
    Sub(Nested),
}
type Nested = BTreeMap<Vec<u8>, Val>;

fn hex(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "-".into();
    }
    bytes.iter().fold(String::new(), |mut s, b| {
        write!(s, "{b:02x}").unwrap();
        s
    })
}
fn write_expected(file: &Path, roots: &BTreeMap<u32, Nested>) {
    fn model(out: &mut String, m: &Nested, trees: &mut Vec<Nested>) {
        for (k, v) in m {
            match v {
                Val::Bytes(b) => writeln!(out, "kv {} {}", hex(k), hex(b)).unwrap(),
                Val::Sub(sub) => {
                    trees.push(sub.clone());
                    writeln!(out, "sub {} {}", hex(k), trees.len()).unwrap();
                }
            }
        }
    }
    let mut out = String::from("shape rust-api seed 0\n");
    let mut trees = Vec::new();
    for (index, m) in roots {
        writeln!(out, "root {index}").unwrap();
        model(&mut out, m, &mut trees);
    }
    let mut next = 0;
    while next < trees.len() {
        let tree = trees[next].clone();
        next += 1;
        writeln!(out, "tree {next}").unwrap();
        model(&mut out, &tree, &mut trees);
    }
    out.push_str("end\n");
    std::fs::write(file, out).unwrap();
}
/// What a tree holds, nested trees included, read through cursors.
fn read_nested(tree: &big::Tree) -> Nested {
    let mut out = Nested::new();
    let mut c = tree.snapshot_cursor().unwrap();
    let mut more = c.seek_begin().unwrap();
    while more {
        let value = if c.is_subtree().unwrap() {
            assert!(
                c.value().unwrap().is_none(),
                "a subtree is not a byte value"
            );
            assert!(!c.get_value(|_| panic!("no callback on a subtree")).unwrap());
            assert_eq!(c.value_size().unwrap(), None);
            let sub = c.subtree().unwrap().expect("is_subtree");
            // the same tree by a point read
            let again = tree.get_subtree(c.key()).unwrap().expect("get_subtree");
            assert_eq!(read_flat(&again), read_flat(&sub));
            Val::Sub(read_nested(&sub))
        } else {
            assert!(c.subtree().unwrap().is_none());
            Val::Bytes(c.value().unwrap().unwrap())
        };
        out.insert(c.key().to_vec(), value);
        more = c.next().unwrap();
    }
    out
}
fn read_flat(tree: &big::Tree) -> Vec<Vec<u8>> {
    let mut keys = Vec::new();
    let mut c = tree.snapshot_cursor().unwrap();
    let mut more = c.seek_begin().unwrap();
    while more {
        keys.push(c.key().to_vec());
        more = c.next().unwrap();
    }
    keys
}
fn index_key(index: u32) -> [u8; 4] {
    index.to_be_bytes()
}

#[test]
fn trees_in_no_root_stored_under_keys_and_exchanged_for_roots() {
    let temp = Scratch::new("big-trees");
    let dir = temp.path();
    let mut rng = Rng::new(99);
    let mut roots: BTreeMap<u32, Nested> = BTreeMap::new();
    {
        let db = big::Database::open(
            &dir.join("db"),
            OpenMode::CreateOnly,
            &config(SyncMode::None),
        )
        .unwrap();
        let ws = db.start_write_session().unwrap();

        // Four trees of their own, as the node's chain databases are.
        let mut trees = Vec::new();
        let mut models = Vec::new();
        for n in 0..4usize {
            let mut edit = ws
                .start_write_transaction(ws.create_temporary_tree().unwrap())
                .unwrap();
            let mut model = Nested::new();
            for _ in 0..[0usize, 1, 300, 5000][n] {
                let (key, value) = (random_key(&mut rng), random_value(&mut rng));
                edit.upsert(&key, &value).unwrap();
                model.insert(key, Val::Bytes(value));
            }
            trees.push(edit.get_tree().unwrap());
            models.push(model);
        }
        // The node's "root list": a tree with a count and one subtree per index
        // (`write_session::upsert(source, key, roots)`), stored under a key of
        // the top tree.
        let mut list = ws
            .start_write_transaction(ws.create_temporary_tree().unwrap())
            .unwrap();
        let mut list_model = Nested::new();
        list.upsert(b"count", &index_key(trees.len() as u32))
            .unwrap();
        list_model.insert(
            b"count".to_vec(),
            Val::Bytes(index_key(trees.len() as u32).to_vec()),
        );
        for (i, tree) in trees.iter().enumerate() {
            list.upsert_subtree(&index_key(i as u32), tree).unwrap();
            list_model.insert(index_key(i as u32).to_vec(), Val::Sub(models[i].clone()));
        }
        let mut top = ws
            .start_write_transaction(ws.create_temporary_tree().unwrap())
            .unwrap();
        let mut top_model = Nested::new();
        top.upsert(b"\xffpsibase-storage-format", b"identity")
            .unwrap();
        top_model.insert(
            b"\xffpsibase-storage-format".to_vec(),
            Val::Bytes(b"identity".to_vec()),
        );
        top.upsert_subtree(b"revision/1", &list.get_tree().unwrap())
            .unwrap();
        top_model.insert(b"revision/1".to_vec(), Val::Sub(list_model.clone()));
        // a subtree under a key too long for the page record, and an empty one
        let long_key = vec![b'r'; 400];
        top.upsert_subtree(&long_key, &trees[2]).unwrap();
        top_model.insert(long_key.clone(), Val::Sub(models[2].clone()));
        top.upsert_subtree(b"empty", &big::Tree::default()).unwrap();
        top_model.insert(b"empty".to_vec(), Val::Sub(Nested::new()));
        assert_eq!(
            read_nested(&{
                // readable while it is being edited
                let c = top.snapshot_cursor().unwrap();
                ws.adopt(&c.share())
            }),
            top_model
        );
        let top = top.get_tree().unwrap();
        assert_eq!(read_nested(&top), top_model);

        // Published as root 0 by exchange (`tx.primary().set_root(tree)`), and
        // as root 1 in one step without a flush (`set_root(index, tree)`).
        let before = ws.get_root(0).unwrap();
        {
            let mut tx = ws.start_transaction(0).unwrap();
            let displaced = tx.primary().set_root(top.clone()).unwrap();
            assert!(read_flat(&displaced).is_empty());
            assert!(
                read_flat(&ws.get_root(0).unwrap()).is_empty(),
                "not published before commit"
            );
            tx.commit().unwrap();
        }
        ws.set_root(1, &trees[3]).unwrap();
        roots.insert(0, top_model.clone());
        roots.insert(1, models[3].clone());
        assert_eq!(read_nested(&ws.get_root(0).unwrap()), top_model);
        assert_eq!(read_nested(&ws.get_root(1).unwrap()), models[3]);
        assert!(read_flat(&before).is_empty(), "a snapshot stays as it was");

        // A change to a tree held in several places changes it for no one else
        // (`start_write_transaction(adopt(shared))`, then `share(get_tree())`).
        let shared = ws.share(trees[2].clone());
        let mut edit = ws.start_write_transaction(ws.adopt(&shared)).unwrap();
        let mut changed_model = models[2].clone();
        edit.upsert(b"new key", b"new value").unwrap();
        changed_model.insert(b"new key".to_vec(), Val::Bytes(b"new value".to_vec()));
        let first = models[2].keys().next().unwrap().clone();
        assert_eq!(edit.remove(&first).unwrap(), 0);
        changed_model.remove(&first);
        let doomed: Vec<Vec<u8>> = changed_model
            .range(b"a".to_vec()..b"b".to_vec())
            .map(|(k, _)| k.clone())
            .collect();
        assert!(!doomed.is_empty());
        assert_eq!(
            edit.remove_range_counted(b"a", b"b").unwrap(),
            doomed.len() as u64
        );
        for key in &doomed {
            changed_model.remove(key);
        }
        let changed = ws.share(edit.get_tree().unwrap());
        assert_eq!(read_nested(&ws.adopt(&changed)), changed_model);
        assert_eq!(read_nested(&ws.adopt(&shared)), models[2]);
        assert_eq!(read_nested(&ws.get_root(0).unwrap()), top_model);
        assert!(ws.adopt(&shared).get(b"new key").unwrap().is_none());

        // Root 2: an editor's tree published, replaced, and what it replaced
        // given up (the node's cache root: `set_root(2, edit.get_tree())`).
        for round in 0..5u32 {
            let mut edit = ws.start_write_transaction(ws.get_root(2).unwrap()).unwrap();
            edit.upsert(
                &round.to_be_bytes(),
                &pattern(100 + round as usize * 300, round as u64),
            )
            .unwrap();
            if round == 3 {
                edit.remove(&1u32.to_be_bytes()).unwrap();
            }
            ws.set_root(2, &edit.get_tree().unwrap()).unwrap();
        }
        let mut cache = Nested::new();
        for round in [0u32, 2, 3, 4] {
            cache.insert(
                round.to_be_bytes().to_vec(),
                Val::Bytes(pattern(100 + round as usize * 300, round as u64)),
            );
        }
        assert_eq!(read_nested(&ws.get_root(2).unwrap()), cache);
        ws.set_root(2, &ws.create_temporary_tree().unwrap())
            .unwrap(); // `clear()`
        assert!(read_flat(&ws.get_root(2).unwrap()).is_empty());
        ws.set_root(2, &ws.adopt(&changed)).unwrap();
        roots.insert(2, read_nested(&ws.adopt(&changed)));

        drop((trees, shared, changed, top, before));
        drop(ws);
        db.close().unwrap();
    }
    // Read-only: the same trees, with no reference taken.
    {
        let db = big::Database::open(&dir.join("db"), OpenMode::ReadOnly, &config(SyncMode::None))
            .unwrap();
        let rs = db.start_read_session().unwrap();
        for (index, model) in &roots {
            assert_eq!(
                &read_nested(&rs.get_root(*index).unwrap()),
                model,
                "root {index}, read-only"
            );
        }
    }
    // The C++: read as written, read after full_verify, and every object that
    // is allocated is reachable (nothing leaked by the exchanges above).
    write_expected(&dir.join("expected.txt"), &roots);
    match generator() {
        Some(gen) => {
            let out = run_generator(
                &gen,
                &[
                    "--verify",
                    dir.join("db").to_str().unwrap(),
                    dir.join("expected.txt").to_str().unwrap(),
                ],
                &dir.join("log"),
                "trees",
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
                "objects allocated and objects reachable"
            );
            assert!(counts[0] > 100);
        }
        None => skipped("big_engine: the C++ verification of the trees"),
    }
    // Everything given up: nothing is left allocated.
    let db = big::Database::open(
        &dir.join("db"),
        OpenMode::OpenExisting,
        &config(SyncMode::None),
    )
    .unwrap();
    let ws = db.start_write_session().unwrap();
    assert!(settled_objects(&db) > 100);
    {
        let mut tx = ws.start_transaction(0).unwrap();
        assert_eq!(
            tx.remove_range_counted(b"", psitri::ABOVE_EVERY_KEY)
                .unwrap(),
            4
        );
        tx.commit().unwrap();
    }
    ws.set_root(1, &big::Tree::default()).unwrap();
    ws.set_root(2, &big::Tree::default()).unwrap();
    assert_eq!(settled_objects(&db), 0);
}

// ── the node's reads through changes kept aside ────────────────────────────────

fn prefix_end(prefix: &[u8]) -> Vec<u8> {
    let mut result = prefix.to_vec();
    while result.last() == Some(&255) {
        result.pop();
    }
    if let Some(last) = result.last_mut() {
        *last += 1;
    }
    result
}
#[derive(Clone, Copy, Debug)]
enum Seek {
    Lower,
    Less,
    Max,
}
/// `seekMerged` / `seek` of `psitriStorage.cpp`.
fn seek<C: MergeableCursor<Error: std::fmt::Debug>>(
    c: &mut C,
    key: &[u8],
    kind: Seek,
) -> Option<(Vec<u8>, Vec<u8>)> {
    let found = match kind {
        Seek::Lower => c.lower_bound(key).unwrap(),
        Seek::Less => {
            if c.lower_bound(key).unwrap() {
                c.prev().unwrap()
            } else {
                c.seek_last().unwrap()
            }
        }
        Seek::Max => {
            let end = prefix_end(key);
            let found = if end.is_empty() {
                c.seek_last().unwrap()
            } else if c.lower_bound(&end).unwrap() {
                c.prev().unwrap()
            } else {
                c.seek_last().unwrap()
            };
            found && c.key().starts_with(key)
        }
    };
    if !found {
        return None;
    }
    let key = c.key().to_vec();
    let mut value = Vec::new();
    assert!(c.get_value(|v| value = v.to_vec()).unwrap());
    Some((key, value))
}
fn seek_model(m: &Model, key: &[u8], kind: Seek) -> Option<(Vec<u8>, Vec<u8>)> {
    let pair = |(k, v): (&Vec<u8>, &Vec<u8>)| (k.clone(), v.clone());
    match kind {
        Seek::Lower => m.range(key.to_vec()..).next().map(pair),
        Seek::Less => m.range(..key.to_vec()).next_back().map(pair),
        Seek::Max => {
            let end = prefix_end(key);
            let last = if end.is_empty() {
                m.iter().next_back()
            } else {
                m.range(..end).next_back()
            };
            last.filter(|(k, _)| k.starts_with(key)).map(pair)
        }
    }
}

#[test]
fn the_nodes_reads_through_changes_kept_aside() {
    let temp = Scratch::new("big-node");
    let db =
        big::Database::open(temp.path(), OpenMode::CreateOnly, &config(SyncMode::None)).unwrap();
    let writer = db.start_write_session().unwrap();
    let reader = db.start_read_session().unwrap();
    let mut rng = Rng::new(4242);
    // `shared_root`: null until something is written (`native(state, r)`).
    let mut root: Option<big::SharedTree> = None;
    let mut committed = Model::new();
    for round in 0..30 {
        // `storage::delta`: changes kept aside, with marks for nested work
        let mut pending = PooledDeltaStore::new();
        let mut model = committed.clone();
        let mut marks = Vec::new();
        for step in 0..120 {
            let key = random_key(&mut rng);
            match rng.below(10) {
                0..=4 => {
                    let value = random_value(&mut rng);
                    pending.put(&key, &value).unwrap();
                    model.insert(key, value);
                }
                5 | 6 => {
                    pending.erase(&key);
                    model.remove(&key);
                }
                7 => {
                    if marks.len() < 3 {
                        marks.push((pending.save(), model.clone()));
                    } else if let Some((mark, saved)) = marks.pop() {
                        pending.restore(&mark);
                        model = saved;
                    }
                }
                _ => {
                    // `read_session::get(source, changes, key)`
                    let got = match pending.find(&key) {
                        Some(entry) => (!entry.removed).then(|| entry.value().to_vec()),
                        None => match &root {
                            Some(tree) => reader.borrow_cursor(tree).unwrap().get(&key).unwrap(),
                            None => None,
                        },
                    };
                    assert_eq!(got, model.get(&key).cloned());
                }
            }
            if step % 7 == 0 {
                // `get_greater_equal` / `get_less_than` / `get_max` through the changes
                let probe = random_key(&mut rng);
                for kind in [Seek::Lower, Seek::Less, Seek::Max] {
                    let got = match &root {
                        _ if pending.empty() && root.is_none() => None,
                        None => seek(
                            &mut MergedCursor::new(pending.freeze(), EmptyCursor),
                            &probe,
                            kind,
                        ),
                        Some(tree) if pending.empty() => {
                            seek(&mut reader.borrow_cursor(tree).unwrap(), &probe, kind)
                        }
                        Some(tree) => seek(
                            &mut MergedCursor::new(
                                pending.freeze(),
                                reader.borrow_cursor(tree).unwrap(),
                            ),
                            &probe,
                            kind,
                        ),
                    };
                    assert_eq!(got, seek_model(&model, &probe, kind), "{kind:?} {probe:?}");
                }
            }
        }
        assert!(pending.bytes() > 0);
        // `write_session::apply(source, changes, at)`: the changes as of a mark
        // (or as they are now) written into a copy of the tree in one pass.
        let (view, applied) = match marks.first() {
            Some((mark, saved)) if round % 3 == 0 => (pending.at(mark), saved.clone()),
            _ => (pending.freeze(), model.clone()),
        };
        if !view.is_empty() {
            let base = match &root {
                Some(tree) => writer.adopt(tree),
                None => writer.create_temporary_tree().unwrap(),
            };
            let mut edit = writer.start_write_transaction(base).unwrap();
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
            let old = root.replace(writer.share(edit.get_tree().unwrap()));
            committed = applied;
            if let Some(old) = old {
                // the old root is as it was for whoever still holds it
                assert!(reader.borrow_cursor(&old).is_ok());
            }
            require_same_scan(
                reader.borrow_cursor(root.as_ref().unwrap()).unwrap(),
                &committed,
            );
        }
        pending.clear();
        assert!(pending.empty());
        // published now and then (`set_top_root`)
        if round % 5 == 4 {
            let mut tx = writer.start_transaction(0).unwrap();
            tx.primary()
                .set_root(writer.adopt(root.as_ref().unwrap()))
                .unwrap();
            tx.commit().unwrap();
            require_same_scan(reader.create_cursor(0).unwrap(), &committed);
        }
    }
    assert!(!committed.is_empty());
}

// ── the cursor's read-ahead ────────────────────────────────────────────────────

/// A `big::Cursor` keeps a key and reads batches of entries ahead; here it is
/// walked in long runs with turns at every distance from where a batch was
/// read, over values short enough to be taken along and too long for it, and
/// every key and value is held to a model.
#[test]
fn a_cursor_walked_in_long_runs_and_turned_equals_the_model() {
    let temp = Scratch::new("big-cursor");
    let db =
        big::Database::open(temp.path(), OpenMode::CreateOnly, &config(SyncMode::None)).unwrap();
    let ws = db.start_write_session().unwrap();
    let mut rng = Rng::new(1234);
    let mut model = Model::new();
    let mut tx = ws.start_transaction(0).unwrap();
    for i in 0..3000u32 {
        let mut key = random_key(&mut rng);
        key.extend_from_slice(&(i % 700).to_be_bytes());
        // lengths on both sides of what a cursor takes along (512 bytes), and
        // a few values in allocations of their own
        let len = match rng.below(10) {
            0 => 500 + rng.below(30) as usize,
            1 => 2000 + rng.below(3000) as usize,
            2 => 0,
            _ => rng.below(40) as usize,
        };
        let value = pattern(len, i as u64);
        tx.upsert(&key, &value).unwrap();
        model.insert(key, value);
    }
    tx.commit().unwrap();
    let keys: Vec<&Vec<u8>> = model.keys().collect();
    let n = keys.len() as i64;
    let tree = ws.get_root(0).unwrap();
    for round in 0..300 {
        let mut c = tree.snapshot_cursor().unwrap();
        // -1: before the first key; n: after the last
        let mut at: i64 = match round % 4 {
            0 => {
                assert!(c.seek_begin().unwrap());
                0
            }
            1 => {
                assert!(c.seek_last().unwrap());
                n - 1
            }
            _ => {
                let probe = keys[rng.below(n as u64) as usize];
                assert!(c.lower_bound(probe).unwrap());
                keys.partition_point(|k| *k < probe) as i64
            }
        };
        for _ in 0..12 {
            let forward = rng.below(2) == 0;
            let run = [1, 2, 3, 5, 9, 33, 70, 150, 400][rng.below(9) as usize];
            for _ in 0..run {
                let moved = if forward {
                    c.next().unwrap()
                } else {
                    c.prev().unwrap()
                };
                at = match (forward, at) {
                    (true, a) if a >= n => n,      // stays after the last key
                    (true, a) => a + 1,            // (from before the first: the first)
                    (false, a) if a < 0 => -1,     // stays before the first key
                    (false, a) if a >= n => n - 1, // from after the last: the last
                    (false, a) => a - 1,
                };
                assert_eq!(moved, (0..n).contains(&at));
                assert_eq!((c.is_rend(), c.is_end()), (at < 0, at >= n));
                if !moved {
                    assert!(c.key().is_empty());
                    assert!(c.value().unwrap().is_none());
                    continue;
                }
                let key = keys[at as usize];
                assert_eq!(c.key(), &key[..]);
                match rng.below(6) {
                    0 => assert_eq!(c.value().unwrap().as_deref(), Some(&model[key][..])),
                    1 => assert_eq!(c.value_size().unwrap(), Some(model[key].len() as u64)),
                    2 => {
                        let (offset, length) = (rng.below(600), rng.below(700));
                        assert_eq!(
                            c.value_range(offset, length).unwrap().as_deref(),
                            Some(slice(&model[key], offset, length))
                        );
                    }
                    3 => assert!(!c.is_subtree().unwrap()),
                    _ => {}
                }
            }
        }
    }
}

// ── the rules of the handles ───────────────────────────────────────────────────

#[test]
fn handles_follow_the_ownership_rules() {
    let temp = Scratch::new("big-handles");
    let other_dir = Scratch::new("big-handles-other");
    let db =
        big::Database::open(temp.path(), OpenMode::CreateOnly, &config(SyncMode::None)).unwrap();
    let ws = db.start_write_session().unwrap();

    // One writer per root; roots are independent.
    let mut a = ws.start_transaction(0).unwrap();
    assert!(matches!(
        ws.start_transaction(0),
        Err(Error::InvalidArgument(_))
    ));
    assert!(matches!(
        ws.set_root(0, &big::Tree::default()),
        Err(Error::InvalidArgument(_))
    ));
    let mut b = ws.start_transaction(7).unwrap();
    assert!(
        matches!(b.open_root(0), Err(Error::InvalidArgument(_))),
        "held by the other transaction"
    );
    a.upsert(b"k", b"root 0").unwrap();
    b.upsert(b"k", b"root 7").unwrap();
    let snapshot_a = a.snapshot_cursor().unwrap();
    b.commit().unwrap();
    a.upsert(b"k2", b"more").unwrap();
    a.commit().unwrap();
    assert_eq!(
        ws.get_root(0).unwrap().get(b"k").unwrap().as_deref(),
        Some(&b"root 0"[..])
    );
    assert_eq!(
        ws.get_root(7).unwrap().get(b"k").unwrap().as_deref(),
        Some(&b"root 7"[..])
    );
    // a transaction's cursor outlives the transaction and shows what it showed
    assert_eq!(contents(snapshot_a).len(), 1);
    // the root is free again
    ws.start_transaction(0).unwrap().abort().unwrap();
    drop(ws.start_transaction(0).unwrap());
    ws.start_transaction(0).unwrap().abort().unwrap();

    // A read's callback must not write to the same database: refused, no panic.
    let tree = ws.get_root(0).unwrap();
    let mut refused = None;
    let mut dropped_inside = Some(ws.get_root(0).unwrap());
    assert!(tree
        .get_with(b"k", |_| {
            refused = Some(ws.start_transaction(3).err());
            // reads are fine, and so is giving a handle up
            assert!(tree.get(b"k2").unwrap().is_some());
            dropped_inside = None;
        })
        .unwrap());
    assert!(matches!(refused, Some(Some(Error::InvalidArgument(_)))));
    ws.start_transaction(3).unwrap().abort().unwrap();

    // The empty tree of `set_root({})` is not attached.
    let unattached = big::Tree::default();
    assert!(!unattached.is_attached());
    assert!(unattached.snapshot_cursor().is_err());
    assert!(unattached.get(b"k").is_err());

    // A tree of another database is refused.
    let other = big::Database::open(
        other_dir.path(),
        OpenMode::CreateOnly,
        &config(SyncMode::None),
    )
    .unwrap();
    let foreign = other.start_write_session().unwrap().get_root(0).unwrap();
    let mut tx = ws.start_transaction(0).unwrap();
    assert!(matches!(
        tx.primary().set_root(foreign.clone()),
        Err(Error::InvalidArgument(_))
    ));
    assert!(matches!(
        tx.upsert_subtree(b"s", &foreign),
        Err(Error::InvalidArgument(_))
    ));
    assert!(matches!(
        ws.set_root(5, &foreign),
        Err(Error::InvalidArgument(_))
    ));
    assert!(!tx.must_abort());

    // Removing a key over the limit is an ordinary miss (the engine's own
    // answer now, in a transaction and in an editor), as reading one is.
    let over = vec![b'k'; 1025];
    assert_eq!(tx.remove(&over).unwrap(), -1);
    assert!(tx.get(&over).unwrap().is_none());
    assert!(tx.upsert(&over, b"v").is_err());
    assert!(!tx.must_abort());
    let mut edit = ws
        .start_write_transaction(ws.create_temporary_tree().unwrap())
        .unwrap();
    assert_eq!(edit.remove(&over).unwrap(), -1);
    drop(edit);

    // Typed values: the kind is the engine's record, and a byte read of one is
    // an error, not an absence.
    tx.upsert_typed(b"typed", 77, b"token").unwrap();
    assert!(matches!(
        tx.get(b"typed"),
        Err(Error::InvalidType { stored: 77 })
    ));
    match tx.get_any(b"typed").unwrap() {
        Some(big::AnyValue::Typed { typenum: 77, token }) => assert_eq!(token, b"token"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        tx.get_any(b"k").unwrap(),
        Some(big::AnyValue::Bytes(_))
    ));
    assert!(tx.get_any(b"absent").unwrap().is_none());
    tx.abort().unwrap();

    // Closing: refused while a transaction is open; afterwards every handle
    // answers with an error.
    let open = ws.start_transaction(9).unwrap();
    assert!(matches!(db.clone().close(), Err(Error::InvalidArgument(_))));
    open.abort().unwrap();
    let editor = ws.start_write_transaction(tree.clone()).unwrap();
    assert!(matches!(db.clone().close(), Err(Error::InvalidArgument(_))));
    drop(editor);
    let mut cursor = tree.snapshot_cursor().unwrap();
    assert!(cursor.seek_begin().unwrap());
    db.clone().close().unwrap();
    assert!(big::Database::closed_cleanly(temp.path()));
    assert!(tree.get(b"k").is_err());
    assert!(cursor.next().is_err());
    assert!(ws.start_transaction(0).is_err());
    assert!(db.start_read_session().is_err());
    drop((tree, cursor, ws, db));
    // (A store this process has just closed can still be locked for an
    // instant: another test of this binary that is starting a child process
    // at that moment has forked, and the child holds a copy of every
    // descriptor, the store's included, until its exec closes them. Seen as
    // `Locked` on the open below, about once in ten runs of this file.)
    assert!(big::Database::wait_unlocked(
        temp.path(),
        std::time::Duration::from_secs(10)
    ));
    // and the store is whole: everything committed is there, nothing else
    let db =
        big::Database::open(temp.path(), OpenMode::OpenExisting, &config(SyncMode::None)).unwrap();
    let ws = db.start_write_session().unwrap();
    assert_eq!(
        contents(ws.get_root(0).unwrap().snapshot_cursor().unwrap()).len(),
        2
    );
    let before = settled_objects(&db);
    // handles dropped in any order leave nothing behind
    {
        let t1 = ws.get_root(0).unwrap();
        let t2 = t1.clone();
        let c = t2.snapshot_cursor().unwrap();
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"k3", &pattern(100_000, 9)).unwrap();
        let tc = tx.snapshot_cursor().unwrap();
        drop(t1);
        drop(tx);
        drop(tc);
        drop(t2);
        drop(c);
    }
    assert_eq!(settled_objects(&db), before);
}

#[test]
fn a_full_store_refuses_the_write_and_keeps_the_transaction() {
    let temp = Scratch::new("big-full");
    let mut cfg = config(SyncMode::None);
    cfg.max_database_size = 8 * 32 * 1024 * 1024; // eight segments
    let db = big::Database::open(temp.path(), OpenMode::CreateOnly, &cfg).unwrap();
    let ws = db.start_write_session().unwrap();
    let chunk = pattern(4 * 1024 * 1024, 1);

    // the engine's own transaction
    let mut tx = ws.start_transaction(0).unwrap();
    let mut written = 0u32;
    let refusal = loop {
        match tx.upsert(&written.to_be_bytes(), &chunk) {
            Ok(()) => written += 1,
            Err(e) => break e,
        }
        assert!(written < 100, "the store never filled");
    };
    assert!(is_storage_full(&refusal), "{refusal}");
    assert!(written > 0);
    // psitri::storage_full: before the write changed anything, the
    // transaction intact
    assert!(!tx.must_abort());
    assert_eq!(
        tx.get(&(written - 1).to_be_bytes()).unwrap().as_deref(),
        Some(&chunk[..])
    );
    assert!(tx.get(&written.to_be_bytes()).unwrap().is_none());
    assert_eq!(
        contents(tx.snapshot_cursor().unwrap()).len(),
        written as usize
    );
    tx.commit().unwrap();
    assert_eq!(
        contents(ws.get_root(0).unwrap().snapshot_cursor().unwrap()).len(),
        written as usize
    );
    let usage = db.usage().unwrap();
    assert!(usage.size_bytes <= cfg.max_database_size as u64);

    // a delta transaction: the refusal comes at commit, as the engine's
    // error, and nothing is published
    let mut tx = DeltaTransaction::<BigEngine>::new(&ws, 0).unwrap();
    for i in 0..4u32 {
        tx.upsert(&(1000 + i).to_be_bytes(), &chunk).unwrap();
    }
    tx.remove(&0u32.to_be_bytes()).unwrap();
    match tx.commit() {
        Err(TxError::Engine(e)) => assert!(is_storage_full(&e), "{e}"),
        other => panic!("{other:?}"),
    }
    let after = contents(ws.get_root(0).unwrap().snapshot_cursor().unwrap());
    assert_eq!(after.len(), written as usize);
    assert!(after.contains_key(&0u32.to_be_bytes()[..]));

    // `try_commit`, as the C++ `commit()` that throws: the refused transaction
    // is still there, reads what it read, and commits once it asks for less.
    let mut tx = DeltaTransaction::<BigEngine>::new(&ws, 0).unwrap();
    for i in 0..4u32 {
        tx.upsert(&(1000 + i).to_be_bytes(), &chunk).unwrap();
    }
    tx.upsert(b"small", b"kept").unwrap();
    let shown = contents(tx.snapshot_cursor().unwrap());
    assert_eq!(shown.len(), written as usize + 5);
    for attempt in 0..2 {
        match tx.try_commit() {
            Err(TxError::Engine(e)) => {
                assert!(is_storage_full(&e), "{e}");
                let full = e.storage_full().unwrap();
                assert_eq!(
                    full.limit_bytes, cfg.max_database_size as u64,
                    "attempt {attempt}"
                );
            }
            other => panic!("{other:?}"),
        }
        // nothing was published, and the transaction shows what it showed
        assert_eq!(
            contents(ws.get_root(0).unwrap().snapshot_cursor().unwrap()),
            after
        );
        assert_eq!(contents(tx.snapshot_cursor().unwrap()), shown);
        assert_eq!(tx.get(b"small").unwrap().as_deref(), Some(&b"kept"[..]));
        assert_eq!(tx.changed_keys(), 5);
    }
    for i in 0..4u32 {
        tx.remove(&(1000 + i).to_be_bytes()).unwrap();
    }
    tx.try_commit().unwrap();
    let mut expected = after.clone();
    expected.insert(b"small".to_vec(), b"kept".to_vec());
    assert_eq!(
        contents(ws.get_root(0).unwrap().snapshot_cursor().unwrap()),
        expected
    );
    // (a remove goes through in a full store; the rest of the test starts
    // from what was there before)
    let mut tx = ws.start_transaction(0).unwrap();
    assert_eq!(tx.remove(b"small").unwrap(), 0);
    tx.commit().unwrap();
    assert_eq!(
        contents(ws.get_root(0).unwrap().snapshot_cursor().unwrap()),
        after
    );
    // the store stays usable: removes go through, and reads
    let mut tx = DeltaTransaction::<BigEngine>::new(&ws, 0).unwrap();
    assert_eq!(
        tx.remove_range(&0u32.to_be_bytes(), &2u32.to_be_bytes())
            .unwrap(),
        2.min(written) as u64
    );
    tx.commit().unwrap();
    assert_eq!(
        contents(ws.get_root(0).unwrap().snapshot_cursor().unwrap()).len(),
        written as usize - 2.min(written) as usize
    );
}

// ── the compactor ──────────────────────────────────────────────────────────────

/// `force_defrag` works on a tree database opened as a node opens it (the
/// compactor thread on), after the compactor has been at work; leaves every
/// key and value intact; leaves the compactor running and able to compact more
/// work; and a second call copies nothing.
#[test]
fn force_defrag_on_a_tree_database_with_the_compactor_running() {
    const KEYS: u32 = 120_000;
    const SECOND: u32 = 60_000;
    // Leave every fifth key: the remaining live objects are spread through the
    // segments that hold the freed ones, so the compactor has live objects to
    // copy and keeps a destination segment for them (not only wholly freed
    // segments it can take without copying).
    const LIVE_EVERY: u32 = 5;
    const VALUE_LEN: usize = 1_500;
    const BATCH: u32 = 2_000;
    let temp = Scratch::new("big-force-defrag");
    let cfg = config(SyncMode::None);
    let db = big::Database::open_with(
        temp.path(),
        OpenMode::CreateOnly,
        &cfg,
        big::OpenOptions::default(),
    )
    .unwrap();
    assert!(big::OpenOptions::default().compactor);
    let workload = |from: u32, to: u32| {
        let ws = db.start_write_session().unwrap();
        let mut next = from;
        while next < to {
            let mut tx = ws.start_transaction(0).unwrap();
            let end = (next + BATCH).min(to);
            for i in next..end {
                let value = pattern(VALUE_LEN, i as u64);
                tx.upsert(&i.to_be_bytes(), &value).unwrap();
            }
            tx.commit().unwrap();
            next = end;
        }
        let mut next = from;
        while next < to {
            let mut tx = ws.start_transaction(0).unwrap();
            let end = (next + BATCH).min(to);
            for i in next..end {
                if i % LIVE_EVERY != 0 {
                    tx.remove(&i.to_be_bytes()).unwrap();
                }
            }
            tx.commit().unwrap();
            next = end;
        }
    };
    let wait_copied = |after: u64| {
        let start = std::time::Instant::now();
        loop {
            let h = db.health().unwrap();
            if h.compactor_bytes_copied > after {
                return h.compactor_bytes_copied;
            }
            assert!(
                start.elapsed() < std::time::Duration::from_secs(30),
                "the background compactor did not run: {h:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    workload(0, KEYS);
    // Let the background compactor copy at least one object: then its
    // destination segment is in play, as in the configuration a node runs.
    wait_copied(0);
    let check = |db: &big::Database, limit: u32| {
        let rs = db.start_read_session().unwrap();
        let mut cursor = rs.create_cursor(0).unwrap();
        let mut more = cursor.seek_begin().unwrap();
        let mut expected = 0u32;
        while more {
            assert_eq!(cursor.key(), &expected.to_be_bytes());
            let value = pattern(VALUE_LEN, expected as u64);
            assert_eq!(cursor.value().unwrap().as_deref(), Some(&value[..]));
            expected += LIVE_EVERY;
            more = cursor.next().unwrap();
        }
        assert_eq!(expected, limit);
    };
    let stats = db.force_defrag().unwrap();
    assert!(stats.segments_after < stats.segments_before, "{stats:?}");
    assert!(stats.segments_after <= 2, "{stats:?}");
    check(&db, KEYS);
    let again = db.force_defrag().unwrap();
    assert_eq!(again.segments_after, stats.segments_after, "{again:?}");
    assert_eq!(again.bytes_moved, 0, "{again:?}");
    assert_eq!(again.objects_moved, 0, "{again:?}");
    assert_eq!(again.segments_moved, 0, "{again:?}");
    check(&db, KEYS);
    // The compactor must still be running after the call, and must still compact
    // a second workload: a parked compactor that exits would leave this store
    // growing until reopened.
    std::thread::sleep(std::time::Duration::from_millis(200));
    let h = db.health().unwrap();
    assert!(
        h.compactor_running,
        "the compactor ended after force_defrag: {h:?}"
    );
    let copied_before = h.compactor_bytes_copied;
    workload(KEYS, KEYS + SECOND);
    let copied_after = wait_copied(copied_before);
    assert!(
        copied_after > copied_before,
        "the compactor did not resume after force_defrag"
    );
    assert!(db.health().unwrap().compactor_running);
    check(&db, KEYS + SECOND);
    db.close().unwrap();
    let db = big::Database::open(temp.path(), OpenMode::ReadOnly, &cfg).unwrap();
    check(&db, KEYS + SECOND);
}

/// The compactor runs under the public interface, started by `open` and
/// stopped by `close`, with the node's configuration (`psitriStorage.cpp`: no
/// read cache, nothing pinned, so the unpinned threshold of 16 MiB of dead
/// space decides). The same churn is written with it and without it
/// (`OpenOptions::compactor`), and the store without it is then compacted by
/// hand.
#[test]
fn the_compactor_runs_under_the_public_interface() {
    fn node_config() -> big::Config {
        let mut cfg = config(SyncMode::None);
        cfg.enable_read_cache = 0;
        cfg.max_pinned_cache_size_mb = 0;
        cfg
    }
    /// 200 rounds that each rewrite 1,500 values of 2,000 bytes: 600 MB
    /// written, 3 MB alive.
    fn churn(db: &big::Database) -> (Model, u64) {
        let ws = db.start_write_session().unwrap();
        let mut model = Model::new();
        let mut largest = 0;
        for round in 0..200u32 {
            let mut tx = ws.start_transaction(0).unwrap();
            for i in 0..1500u32 {
                let (key, value) = (
                    i.to_be_bytes().to_vec(),
                    pattern(2000, (round * 1500 + i) as u64),
                );
                tx.upsert(&key, &value).unwrap();
                model.insert(key, value);
            }
            tx.commit().unwrap();
            largest = largest.max(db.usage().unwrap().size_bytes);
        }
        (model, largest)
    }
    const SEGMENT: u64 = 32 * 1024 * 1024;
    let with = Scratch::new("big-compactor-on");
    let without = Scratch::new("big-compactor-off");

    let db = big::Database::open(with.path(), OpenMode::CreateOnly, &node_config()).unwrap();
    let (model, largest_with) = churn(&db);
    db.close().unwrap();

    let options = big::OpenOptions {
        compactor: false,
        ..Default::default()
    };
    let db = big::Database::open_with(
        without.path(),
        OpenMode::CreateOnly,
        &node_config(),
        options,
    )
    .unwrap();
    let (_, largest_without) = churn(&db);
    // by hand: every segment with a megabyte of dead space
    let stats = db.compact_now(1 << 20).unwrap();
    assert!(stats.segments >= 4 && stats.objects_moved > 0, "{stats:?}");
    require_same_scan(
        db.start_read_session().unwrap().create_cursor(0).unwrap(),
        &model,
    );
    db.close().unwrap();

    eprintln!(
        "600 MB written, 3 MB alive: segment file at most {} MiB with the compactor, {} MiB without;          by hand: {} segments emptied, {} objects moved",
        largest_with >> 20,
        largest_without >> 20,
        stats.segments,
        stats.objects_moved
    );
    assert!(
        largest_without >= 16 * SEGMENT,
        "the churn did not fill segments: {largest_without}"
    );
    assert!(
        largest_with * 2 <= largest_without,
        "the compactor did not keep the store small: {largest_with} against {largest_without}"
    );
    // both stores hold the same, and close leaves both small
    for dir in [with.path(), without.path()] {
        let db = big::Database::open(dir, OpenMode::ReadOnly, &node_config()).unwrap();
        require_same_scan(
            db.start_read_session().unwrap().create_cursor(0).unwrap(),
            &model,
        );
        // The 3 MB alive sit in the segment the writer (or the compactor)
        // took last, and a close cuts only the free segments above it. Which
        // segment that is depends on how the threads ran: the fifth was seen
        // in about one run in ten, with the four below it free. Waiting does
        // not change it: that segment is not compacted while it is the
        // newest (60 s tried).
        assert!(
            db.usage().unwrap().size_bytes <= 6 * SEGMENT,
            "{}: {:?}; health {:?}",
            dir.display(),
            db.usage().unwrap(),
            db.health().map(|h| (
                h.segment_count,
                h.segments_free,
                h.segments_compactable,
                h.segments_pinned,
                h.reclaimable_bytes
            ))
        );
    }
}
