//! gofractally/psitri#64, at the engine: a commit whose flush failed is the
//! last thing the store reports. It is not closed, a read-only open refuses
//! it, and its next read-write open recovers it to one committed state: the
//! root as it was, or the root of the commit that failed (a commit that was
//! not acknowledged is not promised to be rolled back), never a mixture.
//!
//! What `tests/durability/run_matrix.py` holds for the C++ engine, which ends
//! the process there with exit code 74. This engine returns
//! [`psitri::Error::FlushFailed`] from then on and leaves the ending to the
//! process that owns it.
mod common;
use common::*;

use psitri::{big, BigEngine, Error, OpenMode, SyncMode};
use sal::{testing_fail_flush, testing_flush_calls, FlushCall};

const EIO: i32 = 5;

fn config() -> big::Config {
    <BigEngine as TestEngine>::config(SyncMode::Fsync)
}
fn write(tx: &mut big::Transaction, generation: &str) {
    let fill = generation.as_bytes()[0];
    tx.upsert(b"generation", generation.as_bytes()).unwrap();
    tx.upsert(b"payload", &vec![fill; 65536]).unwrap();
    for i in 0..100 {
        tx.upsert(format!("key{i}").as_bytes(), &[fill; 128])
            .unwrap();
    }
}
/// One generation, whole: which one.
fn generation(db: &big::Database) -> String {
    let rs = db.start_read_session().unwrap();
    let tree = rs.get_root(0).unwrap();
    let generation = String::from_utf8(tree.get(b"generation").unwrap().unwrap()).unwrap();
    assert!(generation == "old" || generation == "new", "{generation}");
    let fill = generation.as_bytes()[0];
    assert_eq!(tree.get(b"payload").unwrap().unwrap(), vec![fill; 65536]);
    for i in 0..100 {
        assert_eq!(
            tree.get(format!("key{i}").as_bytes()).unwrap().unwrap(),
            vec![fill; 128]
        );
    }
    generation
}

/// The flush calls of one kind the second commit makes when nothing fails:
/// what `run_matrix.py` counts first, too.
fn calls_of_the_commit(call: FlushCall) -> u64 {
    let temp = Scratch::new("healthy");
    let db = big::Database::open(temp.path(), OpenMode::CreateOnly, &config()).unwrap();
    let ws = db.start_write_session().unwrap();
    let mut tx = ws.start_transaction(0).unwrap();
    write(&mut tx, "old");
    tx.commit().unwrap();
    let mut tx = ws.start_transaction(0).unwrap();
    write(&mut tx, "new");
    let before = testing_flush_calls(call);
    tx.commit().unwrap();
    let calls = testing_flush_calls(call) - before;
    assert_eq!(generation(&db), "new");
    drop(ws);
    db.close().unwrap();
    calls
}

/// The second commit's flush call number `skip` (from 0) of kind `call`
/// fails. Returns the generation the store recovered to.
fn fails_at(call: FlushCall, skip: u32, name: &str) -> String {
    let temp = Scratch::new(name);
    {
        let db = big::Database::open(temp.path(), OpenMode::CreateOnly, &config()).unwrap();
        let ws = db.start_write_session().unwrap();
        let mut tx = ws.start_transaction(0).unwrap();
        write(&mut tx, "old");
        tx.commit().unwrap();

        let mut tx = ws.start_transaction(0).unwrap();
        write(&mut tx, "new");
        testing_fail_flush(call, skip, EIO);
        let failed = tx.commit().unwrap_err();
        assert!(failed.is_flush_failure(), "{name}: {failed}");

        // every later commit, and one that flushes nothing
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"more", b"x").unwrap();
        assert!(tx.commit().unwrap_err().is_flush_failure(), "{name}");
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"more", b"x").unwrap();
        assert!(
            tx.commit_synced(SyncMode::None)
                .unwrap_err()
                .is_flush_failure(),
            "{name}"
        );
        // readers of the process go on reading one whole generation
        generation(&db);

        // the close is refused, by whichever handle of the database asks
        // and however often, and the store is not marked closed
        drop(ws);
        let another = db.clone();
        assert!(db.close().unwrap_err().is_flush_failure(), "{name}");
        assert!(another.close().unwrap_err().is_flush_failure(), "{name}");
        assert!(!big::Database::closed_cleanly(temp.path()), "{name}");
    }
    match big::Database::open(temp.path(), OpenMode::ReadOnly, &config()) {
        Err(Error::NotCleanlyClosed { .. }) => {}
        other => panic!(
            "{name}: a read-only open of a store whose flush failed: {:?}",
            other.err()
        ),
    }
    let db = big::Database::open(temp.path(), OpenMode::OpenExisting, &config()).unwrap();
    assert_ne!(db.recovery_performed(), big::RecoveryMode::None, "{name}");
    let recovered = generation(&db);
    // and it is a store again: it commits, and closes
    let ws = db.start_write_session().unwrap();
    let mut tx = ws.start_transaction(0).unwrap();
    tx.upsert(b"after", recovered.as_bytes()).unwrap();
    tx.commit().unwrap();
    drop(ws);
    db.close().unwrap();
    assert!(big::Database::closed_cleanly(temp.path()), "{name}");
    recovered
}

/// Each flush call of the commit in turn, as the C++ matrix does: wherever
/// the commit stops, the store recovers whole. To the root as it was where
/// the commit stopped at its first call of a kind, which is in front of the
/// record; to the commit's where it stopped at its last, which is behind it;
/// and never to the old root from a call later than one that gave the new.
#[test]
fn wherever_a_commit_stops_the_store_recovers_whole() {
    let mut seen = String::new();
    for (call, what) in [(FlushCall::Msync, "msync"), (FlushCall::Fsync, "fsync")] {
        let calls = calls_of_the_commit(call);
        assert!(calls >= 2, "{what}: {calls} calls in a commit that flushes");
        let mut recovered_to = Vec::new();
        for skip in 0..calls as u32 {
            let recovered = fails_at(call, skip, &format!("{what}-{skip}"));
            seen += &format!("{what} {} of {calls}: {recovered}; ", skip + 1);
            recovered_to.push(recovered);
        }
        assert_eq!(recovered_to[0], "old", "{what}: {recovered_to:?}");
        assert_eq!(
            recovered_to[calls as usize - 1],
            "new",
            "{what}: {recovered_to:?}"
        );
        assert!(
            recovered_to
                .windows(2)
                .all(|w| !(w[0] == "new" && w[1] == "old")),
            "{what}: {recovered_to:?}"
        );
    }
    println!("recovered to: {seen}");
}

/// A tree published as a root in one step (`set_root`) while a flush of the
/// publication fails. Behind the record, the record names the tree: the
/// reference taken for the record is the record's, whatever the publisher was
/// told, nothing of the tree is destroyed when the publisher lets go of it,
/// and a reader of the process reads it whole. In front of the record nothing
/// names it: the reference is given back, and the tree goes with its
/// publisher.
fn publish_while_a_flush_fails(behind_the_record: bool) {
    let temp = Scratch::new(if behind_the_record {
        "set-root-behind"
    } else {
        "set-root-before"
    });
    let db = big::Database::open(temp.path(), OpenMode::CreateOnly, &config()).unwrap();
    let ws = db.start_write_session().unwrap();
    let tree_of = |fill: u8| {
        let mut edit = ws.start_write_transaction(big::Tree::default()).unwrap();
        edit.upsert(b"payload", &vec![fill; 65536]).unwrap();
        for i in 0..100 {
            edit.upsert(format!("key{i}").as_bytes(), &[fill; 128])
                .unwrap();
        }
        edit.get_tree().unwrap()
    };
    // a publication that goes through: its fsync calls
    let first = tree_of(b'o');
    let before = testing_flush_calls(FlushCall::Fsync);
    ws.set_root_synced(0, &first, SyncMode::Fsync).unwrap();
    let calls = (testing_flush_calls(FlushCall::Fsync) - before) as u32;
    assert!(
        calls >= 2,
        "{calls} fsync calls in a publication that flushes"
    );
    drop(first);
    let one_tree = settled_objects(&db);

    let second = tree_of(b'n');
    let two_trees = settled_objects(&db);
    assert!(two_trees > one_tree);
    // its first fsync is in front of the record, its last one behind it
    let skip = if behind_the_record { calls - 1 } else { 0 };
    testing_fail_flush(FlushCall::Fsync, skip, EIO);
    let failed = ws.set_root_synced(0, &second, SyncMode::Fsync).unwrap_err();
    assert!(failed.is_flush_failure(), "{failed}");
    drop(second);
    let (objects, fill) = if behind_the_record {
        // nothing was destroyed: not the tree the record names, and not the
        // one it named before (what the device holds may still name that one)
        (two_trees, b'n')
    } else {
        // the tree that was not published went with its publisher
        (one_tree, b'o')
    };
    assert_eq!(settled_objects(&db), objects);
    {
        let rs = db.start_read_session().unwrap();
        let tree = rs.get_root(0).unwrap();
        assert_eq!(tree.get(b"payload").unwrap().unwrap(), vec![fill; 65536]);
        for i in 0..100 {
            assert_eq!(
                tree.get(format!("key{i}").as_bytes()).unwrap().unwrap(),
                vec![fill; 128]
            );
        }
    }
    drop(ws);
    assert!(db.close().unwrap_err().is_flush_failure());
    assert!(!big::Database::closed_cleanly(temp.path()));
}
#[test]
fn a_tree_published_as_a_root_is_the_records_though_the_flush_behind_it_failed() {
    publish_while_a_flush_fails(true);
}
#[test]
fn a_tree_that_was_not_published_goes_with_its_publisher() {
    publish_while_a_flush_fails(false);
}
