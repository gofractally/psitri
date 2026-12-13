//! What reader threads cost each other through the public interface (smoke).
//!
//! `bench_readers <dir> <seconds per run>`: a store of 100,000 keys; then 1, 2,
//! 4 and 8 reader threads, each with its own read session, for the given time
//! each, in three ways:
//!
//! * `get_root`: a new tree of the committed root per read (`rs.get_root(0)`,
//!   one point read, the tree dropped): a reference taken and given back per
//!   read;
//! * `shared`: one point read through a tree the thread adopted once from a
//!   `SharedTree` (no reference taken per read);
//! * `cursor`: a cursor on the shared tree per read (`borrow_cursor`), one
//!   `lower_bound` and three `next`.
//!
//! Printed: reads per second per thread, and in all.
use psitri::{big, EngineConfig, OpenMode, SyncMode};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

fn key(i: u64) -> [u8; 8] {
    (i.wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_be_bytes()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let dir = std::path::PathBuf::from(
        args.get(1)
            .map_or("/tmp/psitri-bench-readers", |s| s.as_str()),
    );
    let seconds: f64 = args.get(2).map_or(1.0, |s| s.parse().unwrap());
    const KEYS: u64 = 100_000;
    let _ = std::fs::remove_dir_all(&dir);
    let mut cfg = big::Config::default();
    cfg.set_sync_mode(SyncMode::None);
    let db = big::Database::open(&dir, OpenMode::CreateOnly, &cfg)?;
    let ws = db.start_write_session()?;
    let mut tx = ws.start_transaction(0)?;
    for i in 0..KEYS {
        tx.upsert(&key(i), &[7u8; 24])?;
    }
    tx.commit()?;
    let shared = ws.share(ws.get_root(0)?);
    for way in ["get_root", "shared", "cursor"] {
        for threads in [1u64, 2, 4, 8] {
            let (stop, total) = (AtomicBool::new(false), AtomicU64::new(0));
            let started = Instant::now();
            std::thread::scope(|scope| {
                for t in 0..threads {
                    let (db, shared, stop, total) = (&db, &shared, &stop, &total);
                    scope.spawn(move || {
                        let rs = db.start_read_session().unwrap();
                        let adopted = rs.adopt(shared).unwrap();
                        let (mut i, mut n) = (t * 7919, 0u64);
                        while !stop.load(Relaxed) {
                            for _ in 0..64 {
                                i = (i + 1) % KEYS;
                                match way {
                                    "get_root" => {
                                        let tree = rs.get_root(0).unwrap();
                                        assert!(tree.get_with(&key(i), |_| ()).unwrap());
                                    }
                                    "shared" => assert!(adopted.get_with(&key(i), |_| ()).unwrap()),
                                    _ => {
                                        let mut c = rs.borrow_cursor(shared).unwrap();
                                        assert!(c.lower_bound(&key(i)).unwrap());
                                        for _ in 0..3 {
                                            c.next().unwrap();
                                        }
                                    }
                                }
                                n += 1;
                            }
                        }
                        total.fetch_add(n, Relaxed);
                    });
                }
                std::thread::sleep(Duration::from_secs_f64(seconds));
                stop.store(true, Relaxed);
            });
            let per_second = total.load(Relaxed) as f64 / started.elapsed().as_secs_f64();
            println!(
                "{way:9} {threads} thread(s): {:9.0} reads/s per thread, {:10.0} in all",
                per_second / threads as f64,
                per_second
            );
        }
    }
    drop((shared, ws));
    db.close()?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
