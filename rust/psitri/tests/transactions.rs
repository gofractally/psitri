//! The port of `tests/api/transactions.cpp`: the transaction types of
//! `psitri::transactions`, on every engine listed at the bottom.
//!
//! Each case drives a transaction and a plain `BTreeMap` with the same random
//! operations and requires every read to agree: point reads, bounds, scans in
//! both directions, range removes and nested savepoints, and requires a cursor
//! to keep showing the state it was created on. A read that ignored the
//! transaction's own changes, in any of those forms, fails here. The engines'
//! own transactions are held to the same reads.
//!
//! Case by case, against the C++ file:
//!
//! | C++ case | here |
//! |---|---|
//! | "a range remove is the same half-open range in every transaction" (4 sections) | `a_range_remove_is_the_same_half_open_range` |
//! | "the upper bound above every key is above every key" (3 sections) | `the_upper_bound_above_every_key` |
//! | "a key over the limit is refused when it is written" | `a_key_over_the_limit_is_refused_when_written` |
//! | "a transient transaction reads its own changes and leaves the root alone" | `a_transient_transaction_reads_its_own_changes` |
//! | "a delta transaction commits exactly what it showed" | `a_delta_transaction_commits_exactly_what_it_showed`, with the reader on another thread |
//! | "transient transactions run in parallel on one snapshot" | `transient_transactions_on_read_sessions`: four threads at once, each with its own read session |
//! | "an engine's own transaction reads its own changes" | `an_engines_own_transaction_reads_its_own_changes` |
//! | "changes kept aside are applied to a tree that is in no root" (Large Engine) | `big_changes_are_applied_to_a_tree_in_no_root` |
//! | "a nested transaction's changes fold into the outer one" | `a_nested_transactions_changes_fold_into_the_outer_one` |
//! | "a store of changes can be read as it was at each mark" | `a_store_of_changes_can_be_read_as_it_was_at_each_mark` |
//! | "an empty root is both ended and reverse-ended after a failed seek" | `an_empty_root_is_ended_and_reverse_ended` |
//! | "after a refused range remove, point reads and cursors agree" | `after_a_refused_range_remove_reads_agree` |
//! | "Bench: a small discarded transaction ..." (`[.][bench]`) | not ported: not a correctness case |
mod common;
use common::*;

use psitri::adb::{KvEngine, MergeableCursor, SharedSnapshot};
use psitri::prelude::*;
use psitri::{
    big, BigEngine, ConfigFor, DatabaseFor, DeltaStore, DeltaTransaction, Engine, MergedCursor,
    OpenMode, Savepoint, SnapshotFor, SyncMode, TransientTransaction, TxError, View,
    ABOVE_EVERY_KEY, MAX_KEY_SIZE,
};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::marker::PhantomData;
use std::path::Path;
use std::rc::Rc;

// ── one face for the three kinds of transaction ────────────────────────────────

/// What `exercise` drives: the engine's own transaction, a transient one and a
/// delta one (the C++ `exercise` is a template; its `has_savepoints` concept
/// is `SAVEPOINTS` here).
trait TestTx {
    type Cursor: MergeableCursor<Error: Debug>;
    const SAVEPOINTS: bool;
    fn upsert(&mut self, key: &[u8], value: &[u8]);
    fn remove(&mut self, key: &[u8]) -> i32;
    fn get(&self, key: &[u8]) -> Option<Vec<u8>>;
    fn cursor(&self) -> Self::Cursor;
    fn remove_range_counted(&mut self, lower: &[u8], upper: &[u8]) -> u64;
    fn save(&mut self) -> Savepoint {
        unreachable!("no savepoints")
    }
    fn rollback(&mut self, _: &Savepoint) {}
    fn release(&mut self, _: &Savepoint) {}
}

/// An engine's own transaction.
struct Own<T>(T);
impl<T: psitri::EngineTransaction<Error: Debug>> TestTx for Own<T> {
    type Cursor = T::Cursor;
    const SAVEPOINTS: bool = false;
    fn upsert(&mut self, key: &[u8], value: &[u8]) {
        self.0.upsert(key, value).unwrap()
    }
    fn remove(&mut self, key: &[u8]) -> i32 {
        self.0.remove(key).unwrap()
    }
    fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.0.get(key).unwrap()
    }
    fn cursor(&self) -> T::Cursor {
        self.0.snapshot_cursor().unwrap()
    }
    fn remove_range_counted(&mut self, lower: &[u8], upper: &[u8]) -> u64 {
        self.0.remove_range_counted(lower, upper).unwrap()
    }
}
impl<S: SharedSnapshot<Error: Debug>> TestTx for TransientTransaction<S> {
    type Cursor = MergedCursor<S::Cursor>;
    const SAVEPOINTS: bool = true;
    fn upsert(&mut self, key: &[u8], value: &[u8]) {
        TransientTransaction::upsert(self, key, value).unwrap()
    }
    fn remove(&mut self, key: &[u8]) -> i32 {
        TransientTransaction::remove(self, key).unwrap()
    }
    fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        TransientTransaction::get(self, key).unwrap()
    }
    fn cursor(&self) -> Self::Cursor {
        self.snapshot_cursor().unwrap()
    }
    fn remove_range_counted(&mut self, lower: &[u8], upper: &[u8]) -> u64 {
        TransientTransaction::remove_range_counted(self, lower, upper).unwrap()
    }
    fn save(&mut self) -> Savepoint {
        TransientTransaction::save(self)
    }
    fn rollback(&mut self, point: &Savepoint) {
        TransientTransaction::rollback(self, point).unwrap()
    }
    fn release(&mut self, point: &Savepoint) {
        TransientTransaction::release(self, point).unwrap()
    }
}
impl<E: Engine<Error: Debug>> TestTx for DeltaTransaction<E> {
    type Cursor = MergedCursor<E::Cursor>;
    const SAVEPOINTS: bool = true;
    fn upsert(&mut self, key: &[u8], value: &[u8]) {
        DeltaTransaction::upsert(self, key, value).unwrap()
    }
    fn remove(&mut self, key: &[u8]) -> i32 {
        DeltaTransaction::remove(self, key).unwrap()
    }
    fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        DeltaTransaction::get(self, key).unwrap()
    }
    fn cursor(&self) -> Self::Cursor {
        self.snapshot_cursor().unwrap()
    }
    fn remove_range_counted(&mut self, lower: &[u8], upper: &[u8]) -> u64 {
        DeltaTransaction::remove_range_counted(self, lower, upper).unwrap()
    }
    fn save(&mut self) -> Savepoint {
        DeltaTransaction::save(self)
    }
    fn rollback(&mut self, point: &Savepoint) {
        DeltaTransaction::rollback(self, point).unwrap()
    }
    fn release(&mut self, point: &Savepoint) {
        DeltaTransaction::release(self, point).unwrap()
    }
}

/// Applies `steps` random operations to both and checks every read.
fn exercise<T: TestTx>(tx: &mut T, expected: &mut Model, rng: &mut Rng, steps: usize) {
    // savepoints where the transaction type has them
    let mut open: Vec<(Savepoint, Model)> = Vec::new();
    for step in 0..steps {
        let mut key = random_key(rng);
        match rng.below(14) {
            0..=3 => {
                let value = random_value(rng);
                tx.upsert(&key, &value);
                expected.insert(key, value);
            }
            4 | 5 => {
                let removed = tx.remove(&key);
                assert_eq!(
                    removed,
                    if expected.remove(&key).is_some() {
                        0
                    } else {
                        -1
                    }
                );
            }
            6 => assert_eq!(tx.get(&key), expected.get(&key).cloned()),
            7 => {
                // First key at or after.
                let mut cursor = tx.cursor();
                let found = expected.range(key.clone()..).next();
                assert_eq!(cursor.lower_bound(&key).unwrap(), found.is_some());
                match found {
                    Some((k, v)) => {
                        assert_eq!(cursor.key(), &k[..]);
                        assert_eq!(cursor.value().unwrap().as_deref(), Some(&v[..]));
                    }
                    None => assert!(cursor.is_end()),
                }
            }
            8 => {
                // Last key at or before.
                let mut cursor = tx.cursor();
                let found = expected.range(..=key.clone()).next_back();
                assert_eq!(cursor.upper_bound(&key).unwrap(), found.is_some());
                match found {
                    Some((k, _)) => assert_eq!(cursor.key(), &k[..]),
                    None => assert!(cursor.is_rend()),
                }
            }
            9 => {
                // Walk a few steps each way from a bound, changing direction.
                let mut cursor = tx.cursor();
                let keys: Vec<&Vec<u8>> = expected.keys().collect();
                let mut at = keys.partition_point(|k| **k < key);
                if !cursor.lower_bound(&key).unwrap() {
                    assert_eq!(at, keys.len());
                    continue;
                }
                for _ in 0..6 {
                    if rng.below(2) == 1 {
                        at += 1;
                        assert_eq!(cursor.next().unwrap(), at != keys.len());
                        if at == keys.len() {
                            break;
                        }
                    } else {
                        let any = at != 0;
                        assert_eq!(cursor.prev().unwrap(), any);
                        if !any {
                            break;
                        }
                        at -= 1;
                    }
                    assert_eq!(cursor.key(), &keys[at][..]);
                    assert_eq!(
                        cursor.value().unwrap().as_deref(),
                        Some(&expected[keys[at]][..])
                    );
                }
            }
            10 => {
                // A cursor keeps showing the state it was created on.
                let cursor = tx.cursor();
                let frozen = expected.clone();
                for _ in 0..3 {
                    let other = random_key(rng);
                    let value = random_value(rng);
                    if rng.below(2) == 1 {
                        tx.upsert(&other, &value);
                        expected.insert(other, value);
                    } else {
                        tx.remove(&other);
                        expected.remove(&other);
                    }
                }
                require_same_scan(cursor, &frozen);
            }
            11 => {
                let mut upper = random_key(rng);
                if upper < key {
                    std::mem::swap(&mut key, &mut upper);
                }
                if key.is_empty() || upper.is_empty() || key == upper {
                    continue;
                }
                let doomed: Vec<Vec<u8>> = expected
                    .range(key.clone()..upper.clone())
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in &doomed {
                    expected.remove(k);
                }
                assert_eq!(tx.remove_range_counted(&key, &upper), doomed.len() as u64);
            }
            12 => {
                if T::SAVEPOINTS && open.len() < 4 {
                    open.push((tx.save(), expected.clone()));
                }
            }
            _ => {
                if let Some((point, model)) = open.pop() {
                    if rng.below(2) == 1 {
                        tx.rollback(&point);
                        *expected = model;
                    } else {
                        tx.release(&point);
                    }
                }
            }
        }
        if step % 25 == 0 {
            require_same_scan(tx.cursor(), expected);
        }
    }
    while let Some((point, _)) = open.pop() {
        tx.release(&point);
    }
    require_same_scan(tx.cursor(), expected);
}

fn fill<E: TestEngine<Error: Debug>>(
    writer: &E::WriteSession,
    root: u32,
    rng: &mut Rng,
    count: usize,
) {
    let mut tx = writer.start_transaction(root).unwrap();
    for _ in 0..count {
        let key = random_key(rng);
        let value = random_value(rng);
        tx.upsert(&key, &value).unwrap();
    }
    tx.commit().unwrap();
}
fn committed<E: TestEngine<Error: Debug>>(writer: &E::WriteSession, root: u32) -> Model {
    contents(writer.get_root(root).unwrap().snapshot_cursor().unwrap())
}
fn new_db<E: TestEngine<Error: Debug>>(temp: &Scratch) -> (DatabaseFor<E>, E::WriteSession) {
    let db = open::<E>(
        &temp.path().join("db"),
        OpenMode::CreateOnly,
        SyncMode::None,
    )
    .unwrap();
    let writer = db.start_write_session().unwrap();
    (db, writer)
}
fn letter(c: u8) -> Vec<u8> {
    vec![c]
}

// ── the cases ──────────────────────────────────────────────────────────────────

// gofractally/psitri#30 (5): remove_range_counted(lower, "") removed nothing in
// the engines' own transactions (the range [lower, "") is empty) and everything
// from `lower` on in the transactions that keep their changes aside.
fn a_range_remove_is_the_same_half_open_range<E: TestEngine<Error: Debug>>() {
    let temp = Scratch::new("tx-range");
    let (_db, writer) = new_db::<E>(&temp);
    let mut letters = Model::new();
    {
        let mut tx = writer.start_transaction(1).unwrap();
        for c in b'a'..=b'z' {
            tx.upsert(&letter(c), b"v").unwrap();
            letters.insert(letter(c), b"v".to_vec());
        }
        tx.commit().unwrap();
    }
    fn check<T: TestTx>(tx: &mut T, letters: &Model) {
        let mut expected = letters.clone();
        // nothing is below the empty key, so [lower, "") is empty
        assert_eq!(tx.remove_range_counted(b"m", b""), 0);
        assert_eq!(tx.remove_range_counted(b"", b""), 0);
        // an inverted or empty range
        assert_eq!(tx.remove_range_counted(b"x", b"x"), 0);
        assert_eq!(tx.remove_range_counted(b"y", b"b"), 0);
        require_same_scan(tx.cursor(), &expected);
        // the empty lower bound is the beginning
        assert_eq!(tx.remove_range_counted(b"", b"d"), 3);
        expected.retain(|k, _| k[..] >= b"d"[..]);
        assert_eq!(tx.remove_range_counted(b"p", b"s"), 3);
        expected.retain(|k, _| !(k[..] >= b"p"[..] && k[..] < b"s"[..]));
        // to the end: the upper bound above every key
        assert_eq!(tx.remove_range_counted(b"w", ABOVE_EVERY_KEY), 4);
        expected.retain(|k, _| k[..] < b"w"[..]);
        require_same_scan(tx.cursor(), &expected);
    }
    {
        // the engine's own transaction
        let mut tx = Own(writer.start_transaction(1).unwrap());
        check(&mut tx, &letters);
        tx.0.abort().unwrap();
    }
    {
        // a transient transaction
        let mut tx = TransientTransaction::new(writer.get_root(1).unwrap());
        check(&mut tx, &letters);
    }
    {
        // a delta transaction
        let mut tx = DeltaTransaction::<E>::new(&writer, 1).unwrap();
        check(&mut tx, &letters);
        tx.abort().unwrap();
    }
    {
        // a delta transaction inside a savepoint
        let mut tx = DeltaTransaction::<E>::new(&writer, 1).unwrap();
        let point = tx.save();
        check(&mut tx, &letters);
        tx.rollback(&point).unwrap();
        require_same_scan(tx.snapshot_cursor().unwrap(), &letters);
        tx.abort().unwrap();
    }
    assert_eq!(committed::<E>(&writer, 1), letters);
}

// "To the end" used to be spelled with an engine's max_key, 256 bytes of 0xFF,
// which is not above a longer key of 0xFF bytes (keys go up to 1,024).
// ABOVE_EVERY_KEY is longer than any key, so every transaction, whether it
// recognises the constant or only compares keys with it, removes to the end.
fn the_upper_bound_above_every_key<E: TestEngine<Error: Debug>>() {
    let temp = Scratch::new("tx-above");
    let (_db, writer) = new_db::<E>(&temp);
    let (ff256, ff300, ff1024) = (vec![0xFFu8; 256], vec![0xFFu8; 300], vec![0xFFu8; 1024]);
    assert!(&ff1024[..] < ABOVE_EVERY_KEY);
    {
        let mut tx = writer.start_transaction(1).unwrap();
        for k in [&b"a"[..], b"m", &ff256, &ff300, &ff1024] {
            tx.upsert(k, b"v").unwrap();
        }
        tx.commit().unwrap();
    }
    {
        let mut tx = writer.start_transaction(1).unwrap();
        assert_eq!(tx.remove_range_counted(b"b", ABOVE_EVERY_KEY).unwrap(), 4);
        tx.abort().unwrap();
    }
    {
        let mut tx = TransientTransaction::new(writer.get_root(1).unwrap());
        assert_eq!(tx.remove_range_counted(b"b", ABOVE_EVERY_KEY).unwrap(), 4);
        let mut c = tx.snapshot_cursor().unwrap();
        assert!(c.seek_begin().unwrap());
        assert_eq!(c.key(), b"a");
        assert!(!c.next().unwrap());
    }
    {
        // a delta transaction, inside a savepoint and outside
        let mut tx = DeltaTransaction::<E>::new(&writer, 1).unwrap();
        let point = tx.save();
        assert_eq!(tx.remove_range_counted(b"m", ABOVE_EVERY_KEY).unwrap(), 4);
        tx.release(&point).unwrap();
        assert_eq!(tx.remove_range_counted(b"", ABOVE_EVERY_KEY).unwrap(), 1);
        tx.commit().unwrap();
        assert!(!writer
            .get_root(1)
            .unwrap()
            .snapshot_cursor()
            .unwrap()
            .seek_begin()
            .unwrap());
    }
}

// gofractally/psitri#30 (6): a transaction that keeps its changes aside
// accepted a key over the limit and only failed when the changes reached the
// engine at commit, taking every other change of the transaction with it.
fn a_key_over_the_limit_is_refused_when_written<E: TestEngine<Error: Debug>>() {
    let temp = Scratch::new("tx-limit");
    let (_db, writer) = new_db::<E>(&temp);
    let at_limit = vec![b'k'; MAX_KEY_SIZE];
    let over = vec![b'k'; MAX_KEY_SIZE + 1];
    {
        let mut tx = DeltaTransaction::<E>::new(&writer, 1).unwrap();
        tx.upsert(b"ok", b"v").unwrap();
        tx.upsert(&at_limit, b"v").unwrap();
        assert!(matches!(
            tx.upsert(&over, b"v"),
            Err(TxError::KeyTooLong { len: 1025 })
        ));
        assert_eq!(tx.remove(&over).unwrap(), -1);
        assert_eq!(tx.changed_keys(), 2);
        tx.commit().unwrap(); // what was accepted commits
    }
    let root = committed::<E>(&writer, 1);
    assert!(root.contains_key(&b"ok"[..]));
    assert!(root.contains_key(&at_limit));
    {
        let mut tx = TransientTransaction::new(writer.get_root(1).unwrap());
        assert!(matches!(
            tx.upsert(&over, b"v"),
            Err(TxError::KeyTooLong { .. })
        ));
        tx.upsert(&at_limit, b"w").unwrap();
        assert_eq!(tx.get(&at_limit).unwrap().as_deref(), Some(&b"w"[..]));
    }
}

fn a_transient_transaction_reads_its_own_changes<E: TestEngine<Error: Debug>>() {
    let temp = Scratch::new("tx-transient");
    let (_db, writer) = new_db::<E>(&temp);
    for seed in 1..=12u64 {
        let mut rng = Rng::new(seed);
        fill::<E>(&writer, 1, &mut rng, if seed == 1 { 0 } else { 60 });
        // Start from whatever earlier rounds committed as well.
        let base = committed::<E>(&writer, 1);
        let mut tx = TransientTransaction::new(writer.get_root(1).unwrap());
        let mut expected = base.clone();
        exercise(&mut tx, &mut expected, &mut rng, 400);
        // Nothing reached the root.
        require_same_scan(
            writer.get_root(1).unwrap().snapshot_cursor().unwrap(),
            &base,
        );
        tx.reset();
        assert_eq!(tx.changed_keys(), 0);
        require_same_scan(tx.snapshot_cursor().unwrap(), &base);
    }
}

fn a_delta_transaction_commits_exactly_what_it_showed<E: TestEngine<Error: Debug>>()
where
    psitri::DatabaseFor<E>: Sync,
{
    let temp = Scratch::new("tx-delta");
    let (db, writer) = new_db::<E>(&temp);
    let mut committed_model = Model::new();
    for seed in 1..=12u64 {
        let mut rng = Rng::new(seed * 7919);
        let keep = seed % 3 != 0;
        {
            let mut tx = DeltaTransaction::<E>::new(&writer, 2).unwrap();
            let mut expected = committed_model.clone();
            exercise(&mut tx, &mut expected, &mut rng, 400);
            // Until commit the root is unchanged for everyone else: a reader
            // on another thread, with its own read session, as in the C++.
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let reader = db.start_read_session().unwrap();
                        require_same_scan(reader.create_cursor(2).unwrap(), &committed_model);
                    })
                    .join()
                    .unwrap()
            });
            if keep {
                tx.commit().unwrap();
                committed_model = expected;
            } else {
                tx.abort().unwrap();
            }
        }
        require_same_scan(
            writer.get_root(2).unwrap().snapshot_cursor().unwrap(),
            &committed_model,
        );
    }
}

/// C++ `reader_snapshot`: a read session bound to a root, as the base of a
/// transient transaction.
struct ReaderSnapshot<E: Engine>(Rc<E::ReadSession>);
impl<E: Engine> Clone for ReaderSnapshot<E> {
    fn clone(&self) -> Self {
        ReaderSnapshot(self.0.clone())
    }
}
impl<E: Engine> KvTree for ReaderSnapshot<E> {
    type Error = E::Error;
    type Cursor = E::Cursor;
    fn snapshot_cursor(&self) -> Result<E::Cursor, E::Error> {
        self.0.create_cursor(0)
    }
}

fn transient_transactions_on_read_sessions<E: TestEngine<Error: Debug>>()
where
    psitri::DatabaseFor<E>: Sync,
{
    let temp = Scratch::new("tx-readers");
    let db = open::<E>(
        &temp.path().join("db"),
        OpenMode::CreateOnly,
        SyncMode::None,
    )
    .unwrap();
    let committed_model;
    {
        let writer = db.start_write_session().unwrap();
        let mut rng = Rng::new(42);
        fill::<E>(&writer, 0, &mut rng, 200);
        committed_model = committed::<E>(&writer, 0);
    }
    // Four workers at once, as in the C++ ("transient transactions run in
    // parallel on one snapshot"): each on its own thread, reading through its
    // own read session, all over the same committed root.
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4u64)
            .map(|t| {
                let (db, committed_model) = (&db, &committed_model);
                scope.spawn(move || {
                    let base = ReaderSnapshot::<E>(Rc::new(db.start_read_session().unwrap()));
                    let mut rng = Rng::new(1000 + t);
                    for _round in 0..20 {
                        let mut tx = TransientTransaction::new(base.clone());
                        let mut expected = committed_model.clone();
                        for _ in 0..200 {
                            let key = random_key(&mut rng);
                            if rng.below(3) != 0 {
                                let value = random_value(&mut rng);
                                tx.upsert(&key, &value).unwrap();
                                expected.insert(key, value);
                            } else {
                                tx.remove(&key).unwrap();
                                expected.remove(&key);
                            }
                        }
                        require_same_scan(tx.snapshot_cursor().unwrap(), &expected);
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
    });
}

fn an_engines_own_transaction_reads_its_own_changes<E: TestEngine<Error: Debug>>() {
    let temp = Scratch::new("tx-own");
    let (_db, writer) = new_db::<E>(&temp);
    let mut committed_model = Model::new();
    for seed in 1..=12u64 {
        let mut rng = Rng::new(seed * 104729);
        let keep = seed % 3 != 0;
        {
            let mut tx = Own(writer.start_transaction(4).unwrap());
            let mut expected = committed_model.clone();
            exercise(&mut tx, &mut expected, &mut rng, 400);
            if keep {
                tx.0.commit().unwrap();
                committed_model = expected;
            } else {
                tx.0.abort().unwrap();
            }
        }
        require_same_scan(
            writer.get_root(4).unwrap().snapshot_cursor().unwrap(),
            &committed_model,
        );
    }
}

/// C++ `block_so_far`: cursors on a delta transaction, as the base of a
/// transient transaction nested in it. (The C++ holds a pointer to the block;
/// here the block is shared, because the nested transaction's changes are
/// written into it while the nested transaction still refers to it.)
struct BlockSoFar<E: Engine>(Rc<RefCell<DeltaTransaction<E>>>);
impl<E: Engine> Clone for BlockSoFar<E> {
    fn clone(&self) -> Self {
        BlockSoFar(self.0.clone())
    }
}
impl<E: Engine> KvTree for BlockSoFar<E> {
    type Error = E::Error;
    type Cursor = MergedCursor<E::Cursor>;
    fn snapshot_cursor(&self) -> Result<Self::Cursor, E::Error> {
        self.0.borrow().snapshot_cursor()
    }
}

fn a_nested_transactions_changes_fold_into_the_outer_one<E: TestEngine<Error: Debug>>() {
    let temp = Scratch::new("tx-nested");
    let (_db, writer) = new_db::<E>(&temp);
    let mut rng = Rng::new(11);
    fill::<E>(&writer, 5, &mut rng, 200);
    let committed_model = committed::<E>(&writer, 5);

    // The block: one delta transaction. Each transaction in it works on its
    // own changes over the block so far and is folded in, or dropped, whole.
    let block = Rc::new(RefCell::new(
        DeltaTransaction::<E>::new(&writer, 5).unwrap(),
    ));
    let mut expected = committed_model.clone();
    for n in 0..30 {
        let mut tx = TransientTransaction::new(BlockSoFar::<E>(block.clone()));
        let mut inner = expected.clone();
        exercise(&mut tx, &mut inner, &mut rng, 60);
        if n % 4 == 3 {
            continue; // this transaction failed: nothing of it remains
        }
        tx.apply_to(&mut *block.borrow_mut()).unwrap();
        expected = inner;
        require_same_scan(block.borrow().snapshot_cursor().unwrap(), &expected);
        // the nested transaction still reads the same, now through the block
        require_same_scan(tx.snapshot_cursor().unwrap(), &expected);
    }
    // nothing published yet
    require_same_scan(
        writer.get_root(5).unwrap().snapshot_cursor().unwrap(),
        &committed_model,
    );
    let block = Rc::try_unwrap(block)
        .ok()
        .expect("no nested transaction is left")
        .into_inner();
    block.commit().unwrap();
    require_same_scan(
        writer.get_root(5).unwrap().snapshot_cursor().unwrap(),
        &expected,
    );
}

fn an_empty_root_is_ended_and_reverse_ended<E: TestEngine<Error: Debug>>() {
    let temp = Scratch::new("tx-empty");
    let (_db, writer) = new_db::<E>(&temp);
    let mut cursor = writer.get_root(3).unwrap().snapshot_cursor().unwrap();
    assert!(!cursor.seek_begin().unwrap());
    assert!(cursor.is_end());
    assert!(!cursor.seek_last().unwrap());
    assert!(cursor.is_rend());
    assert!(!cursor.lower_bound(b"a").unwrap());
    assert!(cursor.is_end());
    assert!(!cursor.upper_bound(b"a").unwrap());
    assert!(cursor.is_rend());
    {
        let mut tx = writer.start_transaction(3).unwrap();
        tx.upsert(b"m", b"v").unwrap();
        tx.commit().unwrap();
    }
    let mut one = writer.get_root(3).unwrap().snapshot_cursor().unwrap();
    assert!(!one.lower_bound(b"n").unwrap());
    assert!(one.is_end());
    assert!(!one.upper_bound(b"l").unwrap());
    assert!(one.is_rend());
    assert!(one.seek_last().unwrap());
    assert!(!one.prev().unwrap());
    assert!(one.is_rend());
    assert!(one.seek_begin().unwrap());
    assert!(!one.next().unwrap());
    assert!(one.is_end());
    // the same through a merged cursor with nothing kept aside
    let tx = TransientTransaction::new(writer.get_root(3).unwrap());
    let mut merged = tx.snapshot_cursor().unwrap();
    assert!(!merged.lower_bound(b"n").unwrap());
    assert!(merged.is_end());
    assert!(!merged.upper_bound(b"l").unwrap());
    assert!(merged.is_rend());
}

// ── an engine whose transaction refuses a range remove on request ──────────────
//
// As an engine's own does with storage_full when the store has no room.
// Everything else is the engine `E`.

thread_local! {
    static REFUSE: Cell<bool> = const { Cell::new(false) };
}
struct Refusing<E>(PhantomData<E>);
struct RefusingTransaction<E: Engine>(E::Transaction);
struct RefusingSession<E: Engine>(E::WriteSession);
struct RefusingDatabase<E: Engine>(DatabaseFor<E>);

impl<E: Engine> KvWriter for RefusingTransaction<E> {
    type Error = E::Error;
    fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<(), E::Error> {
        self.0.upsert(key, value)
    }
    fn remove(&mut self, key: &[u8]) -> Result<i32, E::Error> {
        self.0.remove(key)
    }
}
impl<E: Engine> KvTransaction for RefusingTransaction<E> {
    fn commit(self) -> Result<(), E::Error> {
        self.0.commit()
    }
    fn get_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<bool, E::Error> {
        self.0.get_with(key, callback)
    }
}
impl<E: Engine> AbortableTransaction for RefusingTransaction<E> {
    fn abort(self) -> Result<(), E::Error> {
        self.0.abort()
    }
}
impl<E: TestEngine> psitri::EngineTransaction for RefusingTransaction<E> {
    type Cursor = E::Cursor;
    fn snapshot_cursor(&self) -> Result<E::Cursor, E::Error> {
        self.0.snapshot_cursor()
    }
    fn remove_range_counted(&mut self, lower: &[u8], upper: &[u8]) -> Result<u64, E::Error> {
        if REFUSE.get() {
            return Err(E::refusal());
        }
        self.0.remove_range_counted(lower, upper)
    }
}
impl<E: TestEngine> KvWriteSession for RefusingSession<E> {
    type Error = E::Error;
    type Transaction = RefusingTransaction<E>;
    type Tree = SnapshotFor<E>;
    fn start_transaction(&self, root: u32) -> Result<RefusingTransaction<E>, E::Error> {
        Ok(RefusingTransaction(self.0.start_transaction(root)?))
    }
    fn get_root(&self, root: u32) -> Result<SnapshotFor<E>, E::Error> {
        self.0.get_root(root)
    }
}
impl<E: TestEngine> KvDatabase for RefusingDatabase<E> {
    type Error = E::Error;
    type WriteSession = RefusingSession<E>;
    type ReadSession = E::ReadSession;
    fn start_write_session(&self) -> Result<RefusingSession<E>, E::Error> {
        Ok(RefusingSession(self.0.start_write_session()?))
    }
    fn start_read_session(&self) -> Result<E::ReadSession, E::Error> {
        self.0.start_read_session()
    }
}
impl<E: TestEngine> OpenableDatabase<OpenMode> for RefusingDatabase<E> {
    type Config = ConfigFor<E>;
    fn open(dir: &Path, mode: OpenMode, config: &ConfigFor<E>) -> Result<Self, E::Error> {
        Ok(RefusingDatabase(<DatabaseFor<E> as OpenableDatabase<
            OpenMode,
        >>::open(dir, mode, config)?))
    }
}
impl<E: TestEngine> KvEngine for Refusing<E> {
    type Error = E::Error;
    type Database = RefusingDatabase<E>;
    type WriteSession = RefusingSession<E>;
    type ReadSession = E::ReadSession;
    type Transaction = RefusingTransaction<E>;
    type Cursor = E::Cursor;
}

// A range remove with both bounds first writes the changes made so far to the
// engine's transaction. If the engine then refuses the removal, those changes
// are in the engine's transaction all the same, and every read must find them:
// a point read as well as a cursor.
fn after_a_refused_range_remove_reads_agree<R>(temp: Scratch, config: ConfigFor<R>)
where
    R: Engine<Error: Debug>, // C++ `static_assert(psitri::engine<R>)`
{
    let db = <DatabaseFor<R> as OpenableDatabase<OpenMode>>::open(
        &temp.path().join("db"),
        OpenMode::CreateOnly,
        &config,
    )
    .unwrap();
    let writer = db.start_write_session().unwrap();
    {
        let mut setup = DeltaTransaction::<R>::new(&writer, 2).unwrap();
        setup.upsert(b"base", b"committed").unwrap();
        setup.upsert(b"gone", b"committed").unwrap();
        setup.commit().unwrap();
    }
    let model = |entries: &[(&str, &str)]| -> Model {
        entries
            .iter()
            .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec()))
            .collect()
    };
    let expected = model(&[
        ("base", "committed"),
        ("mine", "pending"),
        ("other", "pending"),
    ]);
    for read_first in [false, true] {
        let mut tx = DeltaTransaction::<R>::new(&writer, 2).unwrap();
        tx.upsert(b"mine", b"pending").unwrap();
        tx.upsert(b"other", b"pending").unwrap();
        tx.remove(b"gone").unwrap();
        if read_first {
            // A point read that goes past the changes: the reader on the root is made.
            assert_eq!(tx.get(b"base").unwrap().as_deref(), Some(&b"committed"[..]));
            assert!(tx.get(b"absent").unwrap().is_none());
        }
        REFUSE.set(true);
        assert!(matches!(
            tx.remove_range_counted(b"x", b"z"),
            Err(TxError::Engine(_))
        ));
        REFUSE.set(false);

        require_same_scan(tx.snapshot_cursor().unwrap(), &expected);
        for (key, value) in &expected {
            assert_eq!(
                tx.get(key).unwrap().as_deref(),
                Some(&value[..]),
                "{read_first}"
            );
        }
        assert!(tx.get(b"gone").unwrap().is_none());
        // And it carries on: a range remove that is not refused, then more reads.
        assert_eq!(tx.remove_range_counted(b"o", b"p").unwrap(), 1);
        assert!(tx.get(b"other").unwrap().is_none());
        assert_eq!(tx.get(b"mine").unwrap().as_deref(), Some(&b"pending"[..]));
        tx.abort().unwrap();
    }
    require_same_scan(
        writer.get_root(2).unwrap().snapshot_cursor().unwrap(),
        &model(&[("base", "committed"), ("gone", "committed")]),
    );
}

macro_rules! engine_tests {
    ($module:ident, $engine:ty) => {
        mod $module {
            #[test]
            fn a_range_remove_is_the_same_half_open_range() {
                super::a_range_remove_is_the_same_half_open_range::<$engine>();
            }
            #[test]
            fn the_upper_bound_above_every_key() {
                super::the_upper_bound_above_every_key::<$engine>();
            }
            #[test]
            fn a_key_over_the_limit_is_refused_when_written() {
                super::a_key_over_the_limit_is_refused_when_written::<$engine>();
            }
            #[test]
            fn a_transient_transaction_reads_its_own_changes() {
                super::a_transient_transaction_reads_its_own_changes::<$engine>();
            }
            #[test]
            fn a_delta_transaction_commits_exactly_what_it_showed() {
                super::a_delta_transaction_commits_exactly_what_it_showed::<$engine>();
            }
            #[test]
            fn transient_transactions_on_read_sessions() {
                super::transient_transactions_on_read_sessions::<$engine>();
            }
            #[test]
            fn an_engines_own_transaction_reads_its_own_changes() {
                super::an_engines_own_transaction_reads_its_own_changes::<$engine>();
            }
            #[test]
            fn a_nested_transactions_changes_fold_into_the_outer_one() {
                super::a_nested_transactions_changes_fold_into_the_outer_one::<$engine>();
            }
            #[test]
            fn an_empty_root_is_ended_and_reverse_ended() {
                super::an_empty_root_is_ended_and_reverse_ended::<$engine>();
            }
            #[test]
            fn after_a_refused_range_remove_reads_agree() {
                use super::{Refusing, Scratch, SyncMode, TestEngine};
                super::after_a_refused_range_remove_reads_agree::<Refusing<$engine>>(
                    Scratch::new("tx-refused"),
                    <$engine>::config(SyncMode::None),
                );
            }
        }
    };
}
engine_tests!(big_engine, psitri::BigEngine);

// ── the Large Engine's own case, and the store of changes ──────────────────────

#[test]
fn big_changes_are_applied_to_a_tree_in_no_root() {
    let temp = Scratch::new("tx-detached");
    let (db, writer) = new_db::<BigEngine>(&temp);
    let mut rng = Rng::new(7);

    // A tree of its own, never installed in a root.
    let mut contents_model = Model::new();
    let mut base: big::Tree = {
        let mut edit = writer
            .start_write_transaction(writer.create_temporary_tree().unwrap())
            .unwrap();
        for _ in 0..300 {
            let key = random_key(&mut rng);
            let value = random_value(&mut rng);
            edit.upsert(&key, &value).unwrap();
            contents_model.insert(key, value);
        }
        require_same_scan(edit.snapshot_cursor().unwrap(), &contents_model);
        edit.get_tree().unwrap()
    };

    for round in 0..8 {
        // Work on it without touching it...
        let mut tx = TransientTransaction::new(base.clone());
        let mut expected = contents_model.clone();
        exercise(&mut tx, &mut expected, &mut rng, 300);
        require_same_scan(base.snapshot_cursor().unwrap(), &contents_model);
        if round % 3 == 2 {
            continue; // ...and sometimes throw the work away.
        }
        // ...then write the changes into a copy of it in one pass.
        let mut edit = writer.start_write_transaction(base.clone()).unwrap();
        tx.apply_to(&mut edit).unwrap();
        let next = edit.get_tree().unwrap();
        // the old tree is as it was
        require_same_scan(base.snapshot_cursor().unwrap(), &contents_model);
        require_same_scan(next.snapshot_cursor().unwrap(), &expected);
        base = next;
        contents_model = expected;
    }
    // no root was touched, and giving the trees up leaves nothing allocated
    for root in 0..8 {
        assert!(committed::<BigEngine>(&writer, root).is_empty());
    }
    drop(base);
    assert_eq!(settled_objects(&db), 0);
}

fn view_contents(view: &View) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let mut result = BTreeMap::new();
    view.for_each(|key, entry| {
        // "" stands for removed
        result.insert(
            key.to_vec(),
            if entry.removed {
                Vec::new()
            } else {
                entry.value().to_vec()
            },
        );
    });
    result
}

#[test]
fn a_store_of_changes_can_be_read_as_it_was_at_each_mark() {
    // An embedder that folds its changes into a tree while savepoints are open
    // needs the changes as of each savepoint, not only as they are now.
    let mut store = DeltaStore::new();
    let mut marks = Vec::new();
    let mut expected: Vec<BTreeMap<Vec<u8>, Vec<u8>>> = Vec::new();
    let mut model = BTreeMap::new();
    let mut rng = Rng::new(7);
    assert_eq!(store.bytes(), 0);
    for level in 0..6 {
        marks.push(store.save());
        expected.push(model.clone());
        for i in 0..200 {
            let key = format!("k{}", rng.below(300)).into_bytes();
            if rng.below(4) == 0 {
                store.erase(&key);
                model.insert(key, Vec::new());
            } else {
                let value = format!("v{level}-{i}").into_bytes();
                store.put(&key, &value).unwrap();
                model.insert(key, value);
            }
        }
    }
    for (mark, want) in marks.iter().zip(&expected) {
        assert_eq!(&view_contents(&store.at(mark)), want);
    }
    assert_eq!(view_contents(&store.freeze()), model);
    assert_eq!(store.size() as usize, model.len());

    // Rolling back leaves the earlier marks readable and does not shrink the region.
    let used = store.bytes();
    assert!(used > 0);
    store.restore(&marks[3]);
    assert_eq!(view_contents(&store.freeze()), expected[3]);
    assert_eq!(store.size() as usize, expected[3].len());
    for i in 0..=3 {
        assert_eq!(view_contents(&store.at(&marks[i])), expected[i]);
    }
    assert!(store.bytes() >= used);
    store.clear();
    assert_eq!(store.bytes(), 0);
    assert!(store.bytes_held() >= used);
    assert!(store.empty());
    // (Rust only: the marks own what they show, so they outlive the clear.)
    assert_eq!(view_contents(&store.at(&marks[5])), expected[5]);
}
