//! A small node-shaped load with the two background queues at work, and
//! their figures printed once a second from the store's health record:
//!
//! * a writer applies blocks to a chain root (one transaction each), saves
//!   each block's tree under a snapshot root and prunes the old ones: the
//!   pruned trees are what the **release** queues carry;
//! * readers take a snapshot of the chain root, read keys from it (a small
//!   hot set most of the time) and drop it: those reads are what the **read
//!   cache** (most frequently used) samples and promotes into pinned
//!   segments, and the dropped snapshots are posted to the release thread.
//!
//!   cargo run --release --example store_stats -- [seconds] [dir]
//!
//! With no directory a scratch one under the system's temporary directory
//! is made and removed.
use psitri::{big, OpenMode, ReadCacheSettings, SyncMode};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CHAIN: u32 = 0;
const SNAPSHOTS: u32 = 3;
const KEYS: u64 = 200_000;
const KEPT_SNAPSHOTS: u64 = 16;

fn key(i: u64) -> [u8; 12] {
    let mut k = *b"acct00000000";
    k[4..].copy_from_slice(format!("{i:08}").as_bytes());
    k
}
fn rng(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let seconds: u64 = args.get(1).map_or(Ok(10), |s| s.parse())?;
    let scratch = args.get(2).is_none();
    let dir = match args.get(2) {
        Some(d) => std::path::PathBuf::from(d),
        None => std::env::temp_dir().join(format!("psitri-store-stats-{}", std::process::id())),
    };
    if scratch {
        let _ = std::fs::remove_dir_all(&dir);
    }
    let mut config = big::Config::default();
    psitri::EngineConfig::set_sync_mode(&mut config, SyncMode::None);
    let db = big::Database::open(&dir, OpenMode::CreateOrOpen, &config)?;
    // the read cache on: two pinned segments, the budget spent over a minute
    db.set_read_cache_settings(ReadCacheSettings {
        enabled: true,
        window_sec: 60,
        pinned_cache_mb: 64,
    })?;

    // the chain state to start from
    {
        let ws = db.start_write_session()?;
        let mut tx = ws.start_transaction(CHAIN)?;
        for i in 0..KEYS {
            tx.upsert(&key(i), &[i as u8; 80])?;
        }
        tx.commit()?;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let blocks = Arc::new(AtomicU64::new(0));
    let reads = Arc::new(AtomicU64::new(0));

    let writer = {
        let (db, stop, blocks) = (db.clone(), stop.clone(), blocks.clone());
        std::thread::spawn(move || -> Result<(), psitri::Error> {
            let ws = db.start_write_session()?;
            let mut s = 1u64;
            let mut block = 0u64;
            while !stop.load(Relaxed) {
                // a block: one transaction on the chain root
                let mut tx = ws.start_transaction(CHAIN)?;
                for _ in 0..200 {
                    let k = rng(&mut s) % KEYS;
                    tx.upsert(&key(k), &[block as u8; 80])?;
                }
                let tree = tx.commit_tree()?;
                // its tree saved, the oldest pruned: one snapshot transaction
                let mut snap = ws.start_transaction(SNAPSHOTS)?;
                snap.upsert_subtree(format!("{block:012}/objective").as_bytes(), &tree)?;
                if block >= KEPT_SNAPSHOTS {
                    snap.remove(format!("{:012}/objective", block - KEPT_SNAPSHOTS).as_bytes())?;
                }
                snap.commit()?;
                drop(tree);
                block += 1;
                blocks.store(block, Relaxed);
            }
            Ok(())
        })
    };
    let readers: Vec<_> = (0..2u64)
        .map(|n| {
            let (db, stop, reads) = (db.clone(), stop.clone(), reads.clone());
            std::thread::spawn(move || -> Result<(), psitri::Error> {
                let rs = db.start_read_session()?;
                let mut s = 1000 + n;
                while !stop.load(Relaxed) {
                    // a query: a snapshot of the head, some reads, dropped
                    let head = rs.get_root(CHAIN)?;
                    for _ in 0..256 {
                        let r = rng(&mut s);
                        // nine reads in ten from a hot set of one key in a hundred
                        let k = if r % 10 != 0 {
                            (r >> 8) % (KEYS / 100) * 100
                        } else {
                            (r >> 8) % KEYS
                        };
                        let _ = head.get_point_with(&key(k), |_| {})?;
                    }
                    reads.fetch_add(256, Relaxed);
                }
                Ok(())
            })
        })
        .collect();

    println!(
        "{:>3} {:>7} {:>9} {:>8} | read cache: {:>10} {:>7} {:>9} {:>9} {:>8} {:>6} | release: {:>7} {:>8} {:>7} {:>9} {:>9} {:>8}",
        "sec", "blocks", "reads/s", "objects",
        "difficulty", "backlog", "cold>hot", "hot>hot", "skipped", "pinned",
        "pending", "queued", "posted", "inline", "by thread", "busy ms"
    );
    let started = Instant::now();
    let mut last_reads = 0;
    for sec in 1..=seconds {
        std::thread::sleep(Duration::from_secs(1));
        let h = db.health()?;
        let now_reads = reads.load(Relaxed);
        // difficulty as "one read in N of a one-cache-line object is a candidate"
        let gap = u64::MAX - h.cache_difficulty;
        let one_in = if gap == 0 { u64::MAX } else { u64::MAX / gap };
        println!(
            "{:>3} {:>7} {:>9} {:>8} |             {:>10} {:>7} {:>9} {:>9} {:>8} {:>6} |          {:>7} {:>8} {:>7} {:>9} {:>9} {:>8.1}",
            sec,
            blocks.load(Relaxed),
            now_reads - last_reads,
            db.object_count()?,
            format!("1/{one_in}"),
            h.read_cache_backlog,
            h.read_cache.cold_to_hot_promoted_bytes,
            h.read_cache.hot_to_hot_promoted_bytes,
            h.read_cache.young_hot_skipped_bytes,
            h.segments_pinned,
            h.release.pending,
            h.release.queued,
            h.release.posted,
            h.release.destroyed_inline,
            h.release.destroyed_background,
            h.release.busy_nanos as f64 / 1e6,
        );
        last_reads = now_reads;
    }
    stop.store(true, Relaxed);
    writer.join().expect("the writer")?;
    for r in readers {
        r.join().expect("a reader")?;
    }
    let settled = db.wait_for_compactor(Duration::from_secs(60))?;
    let h = db.health()?;
    println!("\nafter {:?}: settled {settled}", started.elapsed());
    println!("read cache totals: {:#?}", h.read_cache);
    println!("release: {:#?}", h.release);
    db.close()?;
    if scratch {
        let _ = std::fs::remove_dir_all(&dir);
    }
    Ok(())
}
