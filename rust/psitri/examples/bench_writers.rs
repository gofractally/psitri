//! What writer threads cost each other through the public interface (smoke).
//!
//! `bench_writers <dir> <seconds per run>`: 1, 2, 4 and 8 writer threads,
//! each with its own write session and its own root, in a new store for each
//! number of threads. Each thread
//!
//! * `insert`: inserts 100,000 keys of 8 bytes with values of 24, a commit
//!   every 1,000 (timed to the last thread's end);
//! * `update`: upserts the same keys again in the same batches, for the
//!   given time;
//! * `get`: reads them back through a transaction (`get_with`), 1,000 to a
//!   transaction, for the given time.
//!
//! Printed: operations per second per thread, and in all.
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
            .map_or("/tmp/psitri-bench-writers", |s| s.as_str()),
    );
    let seconds: f64 = args.get(2).map_or(1.0, |s| s.parse().unwrap());
    const KEYS: u64 = 100_000;
    const BATCH: u64 = 1_000;
    for threads in [1u64, 2, 4, 8] {
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = big::Config::default();
        cfg.set_sync_mode(SyncMode::None);
        let db = big::Database::open(&dir, OpenMode::CreateOnly, &cfg)?;
        for way in ["insert", "update", "get"] {
            let (stop, total) = (AtomicBool::new(false), AtomicU64::new(0));
            let started = Instant::now();
            std::thread::scope(|scope| {
                for t in 0..threads {
                    let (db, stop, total) = (&db, &stop, &total);
                    scope.spawn(move || {
                        let ws = db.start_write_session().unwrap();
                        let (mut i, mut n) = (t * 7919, 0u64);
                        while if way == "insert" {
                            n < KEYS
                        } else {
                            !stop.load(Relaxed)
                        } {
                            let mut tx = ws.start_transaction(t as u32).unwrap();
                            for _ in 0..BATCH {
                                i = (i + 1) % KEYS;
                                if way == "get" {
                                    assert!(tx.get_with(&key(i), |_| ()).unwrap());
                                } else {
                                    tx.upsert(&key(i), &[7u8; 24]).unwrap();
                                }
                            }
                            if way == "get" {
                                tx.abort().unwrap();
                            } else {
                                tx.commit().unwrap();
                            }
                            n += BATCH;
                        }
                        total.fetch_add(n, Relaxed);
                    });
                }
                if way != "insert" {
                    std::thread::sleep(Duration::from_secs_f64(seconds));
                    stop.store(true, Relaxed);
                }
            });
            let per_second = total.load(Relaxed) as f64 / started.elapsed().as_secs_f64();
            println!(
                "{way:6} {threads} thread(s): {:9.0} ops/s per thread, {:10.0} in all",
                per_second / threads as f64,
                per_second
            );
        }
        db.close()?;
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
