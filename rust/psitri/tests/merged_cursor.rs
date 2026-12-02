//! `MergedCursor` against a model: for random base contents and random deltas
//! (with tombstones), every positioning operation, point reads, values and
//! scans in both directions equal a `BTreeMap`.
//!
//! The base is an in-memory cursor over a sorted list (so that many shapes can
//! be tried quickly: empty bases, empty deltas, deltas that remove everything,
//! tombstones for keys the base never had), then a Large Engine tree, then
//! another merged cursor (a transaction stacked on a transaction).
mod common;
use common::*;

use psitri::adb::{KvCursor, MergeableCursor};
use psitri::prelude::*;
use psitri::{big, DeltaStore, EmptyCursor, MergedCursor, OpenMode};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt::Debug;
use std::ops::Bound;
use std::rc::Rc;

// ── an in-memory base ──────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Place {
    Rend,
    At(usize),
    End,
}

/// A cursor over a sorted list with the rules of an engine cursor.
#[derive(Clone)]
struct ListCursor {
    entries: Rc<Vec<(Vec<u8>, Vec<u8>)>>,
    place: Place,
}
impl ListCursor {
    fn new(model: &Model) -> ListCursor {
        ListCursor {
            entries: Rc::new(model.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
            place: Place::End,
        }
    }
    fn at(&mut self, index: usize) -> bool {
        self.place = if index < self.entries.len() { Place::At(index) } else { Place::End };
        self.place != Place::End
    }
}
impl KvCursor for ListCursor {
    type Error = Infallible;
    fn seek_begin(&mut self) -> Result<bool, Infallible> {
        Ok(self.at(0))
    }
    fn lower_bound(&mut self, key: &[u8]) -> Result<bool, Infallible> {
        let index = self.entries.partition_point(|(k, _)| &k[..] < key);
        Ok(self.at(index))
    }
    fn next(&mut self) -> Result<bool, Infallible> {
        Ok(match self.place {
            Place::End => false,
            Place::Rend => self.at(0),
            Place::At(i) => self.at(i + 1),
        })
    }
    fn is_end(&self) -> bool {
        self.place == Place::End
    }
    fn key(&self) -> &[u8] {
        match self.place {
            Place::At(i) => &self.entries[i].0,
            _ => &[],
        }
    }
    fn value(&mut self) -> Result<Option<Vec<u8>>, Infallible> {
        Ok(match self.place {
            Place::At(i) => Some(self.entries[i].1.clone()),
            _ => None,
        })
    }
}
impl MergeableCursor for ListCursor {
    fn seek_last(&mut self) -> Result<bool, Infallible> {
        self.place = match self.entries.len() {
            0 => Place::Rend,
            n => Place::At(n - 1),
        };
        Ok(self.place != Place::Rend)
    }
    fn upper_bound(&mut self, key: &[u8]) -> Result<bool, Infallible> {
        let above = self.entries.partition_point(|(k, _)| &k[..] <= key);
        self.place = if above == 0 { Place::Rend } else { Place::At(above - 1) };
        Ok(self.place != Place::Rend)
    }
    fn prev(&mut self) -> Result<bool, Infallible> {
        match self.place {
            Place::Rend => Ok(false),
            Place::End => self.seek_last(),
            Place::At(0) => {
                self.place = Place::Rend;
                Ok(false)
            }
            Place::At(i) => {
                self.place = Place::At(i - 1);
                Ok(true)
            }
        }
    }
    fn is_rend(&self) -> bool {
        self.place == Place::Rend
    }
    fn is_subtree(&mut self) -> Result<bool, Infallible> {
        Ok(false)
    }
    fn get_value(&mut self, callback: impl FnOnce(&[u8])) -> Result<bool, Infallible> {
        match self.place {
            Place::At(i) => {
                callback(&self.entries[i].1);
                Ok(true)
            }
            _ => Ok(false),
        }
    }
    fn get_with(&mut self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<bool, Infallible> {
        // A point read moves this cursor, as an engine's may: the merged
        // cursor must not rely on the base staying where it was.
        if self.lower_bound(key)? && self.key() == key {
            let i = match self.place {
                Place::At(i) => i,
                _ => unreachable!(),
            };
            callback(&self.entries[i].1);
            return Ok(true);
        }
        Ok(false)
    }
}

// ── the property ───────────────────────────────────────────────────────────────

fn probe_key(rng: &mut Rng) -> Vec<u8> {
    match rng.below(12) {
        0 => Vec::new(),
        1 => vec![0xFF; 1 + rng.below(3) as usize],
        2 => {
            // just below or above an ordinary key
            let mut key = random_key(rng);
            key.push(if rng.below(2) == 0 { 0 } else { 0xFF });
            key
        }
        _ => random_key(rng),
    }
}

/// A delta over `base`: the store, and what the merge must show.
fn random_delta(rng: &mut Rng, base: &Model, writes: usize) -> (DeltaStore, Model, usize) {
    let mut store = DeltaStore::new();
    let mut merged = base.clone();
    let mut tombstones = BTreeMap::new();
    for _ in 0..writes {
        // mostly keys near the base's, some the base has, some new
        let key = if !base.is_empty() && rng.below(3) == 0 {
            base.keys().nth(rng.below(base.len() as u64) as usize).unwrap().clone()
        } else {
            probe_key(rng)
        };
        if rng.below(5) < 2 {
            store.erase(&key);
            merged.remove(&key);
            tombstones.insert(key, ());
        } else {
            let value = random_value(rng);
            store.put(&key, &value).unwrap();
            tombstones.remove(&key);
            merged.insert(key, value);
        }
    }
    (store, merged, tombstones.len())
}

/// Everything a merged cursor can be asked, against `expected`.
fn check<B>(make: &dyn Fn() -> MergedCursor<B>, expected: &Model, rng: &mut Rng, probes: usize)
where
    B: MergeableCursor,
    B::Error: Debug,
{
    let keys: Vec<&Vec<u8>> = expected.keys().collect();
    // a new cursor is before the first key
    let mut cursor = make();
    assert!(cursor.is_rend() && !cursor.is_end());
    assert!(cursor.value().unwrap().is_none());
    assert!(!cursor.get_value(|_| panic!("no value before the first key")).unwrap());
    assert_eq!(cursor.next().unwrap(), !keys.is_empty());
    if let Some(first) = keys.first() {
        assert_eq!(cursor.key(), &first[..]);
    }
    // both scan directions, values and keys
    require_same_scan(make(), expected);
    // a reverse scan with values, then forward again on the same cursor
    let mut cursor = make();
    let mut rit = expected.iter().rev();
    let mut more = cursor.seek_last().unwrap();
    while more {
        let (k, v) = rit.next().expect("more keys than the model");
        assert_eq!(cursor.key(), &k[..]);
        let mut seen = None;
        assert!(cursor.get_value(|bytes| seen = Some(bytes.to_vec())).unwrap());
        assert_eq!(seen.as_deref(), Some(&v[..]));
        assert!(!cursor.is_subtree().unwrap());
        more = cursor.prev().unwrap();
    }
    assert!(rit.next().is_none());
    assert!(cursor.is_rend());
    assert!(!cursor.prev().unwrap(), "prev before the first key stays there");
    assert!(cursor.is_rend());
    assert_eq!(cursor.next().unwrap(), !keys.is_empty(), "next from before the first key");
    if !keys.is_empty() {
        assert_eq!(cursor.key(), &keys[0][..]);
        assert!(cursor.seek_last().unwrap());
        assert!(!cursor.next().unwrap());
        assert!(cursor.is_end());
        assert!(!cursor.next().unwrap(), "next after the last key stays there");
        assert!(cursor.prev().unwrap(), "prev from after the last key");
        assert_eq!(cursor.key(), &keys[keys.len() - 1][..]);
    }

    for _ in 0..probes {
        let key = probe_key(rng);
        let mut cursor = make();
        // the model's position: an index, or one of the two ends
        let mut place;
        if rng.below(2) == 0 {
            let index = keys.partition_point(|k| k[..] < key[..]);
            let found = index < keys.len();
            assert_eq!(cursor.lower_bound(&key).unwrap(), found, "lower_bound");
            assert_eq!(
                expected.range::<[u8], _>((Bound::Included(&key[..]), Bound::Unbounded)).next().is_some(),
                found
            );
            place = if found { Place::At(index) } else { Place::End };
        } else {
            let above = keys.partition_point(|k| k[..] <= key[..]);
            assert_eq!(cursor.upper_bound(&key).unwrap(), above != 0, "upper_bound");
            place = if above == 0 { Place::Rend } else { Place::At(above - 1) };
        }
        for _ in 0..(2 + rng.below(8)) {
            // where the cursor is
            match place {
                Place::At(i) => {
                    assert!(!cursor.is_end() && !cursor.is_rend());
                    assert_eq!(cursor.key(), &keys[i][..]);
                    if rng.below(2) == 0 {
                        assert_eq!(cursor.value().unwrap().as_deref(), Some(&expected[keys[i]][..]));
                    }
                }
                Place::End => {
                    assert!(cursor.is_end() && !cursor.is_rend());
                    assert!(cursor.value().unwrap().is_none());
                }
                Place::Rend => {
                    assert!(cursor.is_rend() && !cursor.is_end());
                    assert!(cursor.value().unwrap().is_none());
                }
            }
            match rng.below(5) {
                0 | 1 => {
                    let stepped = cursor.next().unwrap();
                    place = match place {
                        Place::End => Place::End,
                        Place::Rend if keys.is_empty() => Place::End,
                        Place::Rend => Place::At(0),
                        Place::At(i) if i + 1 < keys.len() => Place::At(i + 1),
                        Place::At(_) => Place::End,
                    };
                    assert_eq!(stepped, matches!(place, Place::At(_)), "next");
                }
                2 | 3 => {
                    let stepped = cursor.prev().unwrap();
                    place = match place {
                        Place::Rend => Place::Rend,
                        Place::End if keys.is_empty() => Place::Rend,
                        Place::End => Place::At(keys.len() - 1),
                        Place::At(0) => Place::Rend,
                        Place::At(i) => Place::At(i - 1),
                    };
                    assert_eq!(stepped, matches!(place, Place::At(_)), "prev");
                }
                _ => {
                    // a point read does not change where the cursor is
                    let other = probe_key(rng);
                    assert_eq!(cursor.get(&other).unwrap(), expected.get(&other).cloned(), "get");
                    let mut calls = 0;
                    let found = cursor.get_with(&other, |_| calls += 1).unwrap();
                    assert_eq!((found, calls), (expected.contains_key(&other), expected.contains_key(&other) as i32));
                }
            }
        }
    }
}

#[test]
fn a_merged_cursor_equals_the_model_over_a_list() {
    let mut rng = Rng::new(20261202);
    let mut tombstones = 0usize;
    let mut shapes = [0usize; 4];
    for round in 0..600 {
        // base and delta sizes cover: both empty, one empty, small, larger
        let base_size = [0, 0, 1, 3, 20, 80][rng.below(6) as usize];
        let writes = [0, 1, 4, 30, 120][rng.below(5) as usize];
        let mut base = Model::new();
        for _ in 0..base_size {
            base.insert(probe_key(&mut rng), random_value(&mut rng));
        }
        let (mut store, mut merged, dead) = random_delta(&mut rng, &base, writes);
        if round % 37 == 0 {
            // a delta that removes everything the base has
            for key in base.keys() {
                store.erase(key);
            }
            merged.retain(|k, _| !base.contains_key(k));
        }
        tombstones += dead;
        shapes[(base.is_empty() as usize) * 2 + (store.empty() as usize)] += 1;
        let view = store.freeze();
        let list = ListCursor::new(&base);
        check(&|| MergedCursor::new(view.clone(), list.clone()), &merged, &mut rng, 40);
        // the view is a snapshot: writes after the freeze do not show
        store.put(b"written after the freeze", b"x").unwrap();
        store.erase(b"a");
        require_same_scan(MergedCursor::new(view.clone(), list.clone()), &merged);
    }
    assert!(tombstones > 1000, "the deltas held tombstones ({tombstones})");
    assert!(shapes.iter().all(|&n| n > 0), "every combination of empty and not: {shapes:?}");
}

#[test]
fn a_merged_cursor_over_nothing_shows_the_delta() {
    let mut rng = Rng::new(5);
    for _ in 0..100 {
        let writes = [0usize, 1, 10, 60][rng.below(4) as usize];
        let (store, merged, _) = random_delta(&mut rng, &Model::new(), writes);
        let view = store.freeze();
        check(&|| MergedCursor::new(view.clone(), EmptyCursor), &merged, &mut rng, 30);
    }
}

#[test]
fn a_merged_cursor_equals_the_model_over_a_tree_and_over_another_merge() {
    let temp = Scratch::new("merged-tree");
    let db = big::Database::open(temp.path(), OpenMode::CreateOnly, &BigEngineConfig::none()).unwrap();
    let ws = db.start_write_session().unwrap();
    let mut rng = Rng::new(77);
    for round in 0..40u32 {
        // a base of its own each round, in a tree that is in no root
        let mut base = Model::new();
        let mut edit = ws.start_write_transaction(ws.create_temporary_tree().unwrap()).unwrap();
        for _ in 0..[0, 2, 40, 400][(round % 4) as usize] {
            let (key, value) = (probe_key(&mut rng), random_value(&mut rng));
            edit.upsert(&key, &value).unwrap();
            base.insert(key, value);
        }
        let tree = edit.get_tree().unwrap();
        let (lower, merged, _) = random_delta(&mut rng, &base, 60);
        let lower_view = lower.freeze();
        check(
            &|| MergedCursor::new(lower_view.clone(), tree.snapshot_cursor().unwrap()),
            &merged,
            &mut rng,
            25,
        );
        // a second delta over the first merge: a transaction on a transaction
        let (upper, stacked, _) = random_delta(&mut rng, &merged, 40);
        let upper_view = upper.freeze();
        check(
            &|| {
                MergedCursor::new(
                    upper_view.clone(),
                    MergedCursor::new(lower_view.clone(), tree.snapshot_cursor().unwrap()),
                )
            },
            &stacked,
            &mut rng,
            25,
        );
    }
}

struct BigEngineConfig;
impl BigEngineConfig {
    fn none() -> big::Config {
        let mut cfg = big::Config::default();
        cfg.set_sync_mode(psitri::SyncMode::None);
        cfg
    }
}
