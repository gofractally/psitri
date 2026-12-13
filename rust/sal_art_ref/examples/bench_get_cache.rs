//! What the read cache costs a reader: random point reads of root 0 of a
//! database opened for writing (where reads are sampled), with the cache off,
//! with it on at a difficulty no draw wins (the sampling alone: one random
//! number and one comparison for every object a read passes through), with
//! it on at the initial difficulty (one draw in 1024 per cache line wins:
//! marks and queue pushes as well), and with it on at the easiest difficulty
//! (every read of an object of one cache line wins: what a store that is
//! hardly read relaxes to). The compactor does not run, so nothing is
//! promoted: this measures the read path only.
//!
//!   cargo run --release --example bench_get_cache -- <dir>/db <reads>
//!
//! The store is opened read-write and its read-cache settings are changed;
//! use a scratch copy.
use sal::ReadCacheSettings;
use sal_art_ref::{Database, OpenMode, OpenOptions};
use std::time::Instant;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: bench_get_cache <database dir> <reads>");
        std::process::exit(2);
    }
    let n: usize = args[2].parse()?;
    let db = Database::open_with_options(
        &args[1],
        OpenMode::OpenExisting,
        sal_art_ref::default_config(),
        OpenOptions {
            compactor: false,
            ..Default::default()
        },
    )?;
    let mut rs = db.start_read_session();
    let snapshot = rs.snapshot(0)?;
    let keys: Vec<Vec<u8>> = {
        let tree = rs.snapshot_tree(&snapshot)?;
        let mut c = tree.cursor();
        let mut keys = Vec::new();
        let mut more = c.seek_begin()?;
        while more {
            keys.push(c.key().to_vec());
            more = c.next()?;
        }
        keys
    };
    if keys.is_empty() {
        eprintln!("root 0 is empty");
        std::process::exit(2);
    }
    let mut s: u64 = 42;
    let mut next = || {
        s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    let order: Vec<u32> = (0..n)
        .map(|_| (next() % keys.len() as u64) as u32)
        .collect();
    let was = db.read_cache_settings();
    let on = ReadCacheSettings {
        enabled: true,
        window_sec: was.window_sec.max(1),
        pinned_cache_mb: 64,
    };
    let modes: [(&str, bool, Option<u64>); 4] = [
        ("off", false, None),
        ("on, no draw wins", true, Some(u64::MAX)),
        (
            "on, initial difficulty",
            true,
            Some(u64::MAX - u64::MAX / 1024),
        ),
        // the easiest odds an idle store relaxes to: a read of an object of
        // one cache line always wins
        ("on, every draw wins", true, Some(0)),
    ];
    // interleaved rounds, so that drift of the machine falls on every mode alike
    let mut best = [f64::MAX; 4];
    for round in 0..5 {
        for (i, (name, enabled, difficulty)) in modes.iter().enumerate() {
            db.set_read_cache_settings(ReadCacheSettings {
                enabled: *enabled,
                ..on
            })?;
            if let Some(d) = difficulty {
                db.allocator().set_read_cache_difficulty(*d);
            }
            let tree = rs.snapshot_tree(&snapshot)?;
            let mut bytes = 0u64;
            let start = Instant::now();
            for &o in &order {
                if let Some(v) = tree.get(&keys[o as usize])? {
                    bytes += v.len() as u64;
                }
            }
            let ns = start.elapsed().as_nanos() as f64 / n as f64;
            best[i] = best[i].min(ns);
            println!(
                "round {round} {name}: {ns:.1} ns/op ({bytes} value bytes, backlog {})",
                db.read_cache_backlog()
            );
        }
    }
    println!("keys {}, reads {n}", keys.len());
    for (i, (name, ..)) in modes.iter().enumerate() {
        println!(
            "best {name}: {:.1} ns/op ({:+.1}% vs off)",
            best[i],
            (best[i] / best[0] - 1.0) * 100.0
        );
    }
    db.set_read_cache_settings(was)?;
    Ok(())
}
