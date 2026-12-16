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

        // the close is refused, and the store is not marked closed
        drop(ws);
        assert!(db.close().unwrap_err().is_flush_failure(), "{name}");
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
/// the commit stops, the store recovers whole.
#[test]
fn wherever_a_commit_stops_the_store_recovers_whole() {
    let mut seen = String::new();
    for (call, what) in [(FlushCall::Msync, "msync"), (FlushCall::Fsync, "fsync")] {
        let calls = calls_of_the_commit(call);
        assert!(calls >= 2, "{what}: {calls} calls in a commit that flushes");
        for skip in 0..calls as u32 {
            let recovered = fails_at(call, skip, &format!("{what}-{skip}"));
            seen += &format!("{what} {} of {calls}: {recovered}; ", skip + 1);
        }
    }
    println!("recovered to: {seen}");
}
