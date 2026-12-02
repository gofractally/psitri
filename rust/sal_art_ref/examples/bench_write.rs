//! Smoke timing of the write path, the counterpart of
//! `psitri_interop_gen --bench-write <dir> <n>`: n inserts of 8-byte big-endian
//! keys in a random order with 24-byte values, a commit every 10,000, then n point
//! reads through a transaction. Same keys, same order, same sync mode (none).
//!
//!     cargo run --release --example bench_write -- <dir> <n>
use sal_art_ref::{Database, OpenMode};
use std::time::Instant;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(dir), Some(n)) = (args.next(), args.next()) else {
        eprintln!("usage: bench_write <dir> <inserts>");
        std::process::exit(2);
    };
    let n: u64 = n.parse()?;
    let dir = std::path::Path::new(&dir).join("db");
    let _ = std::fs::remove_dir_all(&dir);
    // the generator's rng(42) and its shuffle
    let mut r = Rng(42u64
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(0x1234567));
    let mut order: Vec<u64> = (0..n)
        .map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15))
        .collect();
    for i in (2..=n).rev() {
        order.swap(i as usize - 1, (r.next() % i) as usize);
    }
    let val = [b'v'; 24];
    let mut db = Database::open(&dir, OpenMode::CreateNew)?;
    let mut ws = db.start_write_session()?;
    let t0 = Instant::now();
    for batch in order.chunks(10_000) {
        let mut tx = ws.start_transaction(0)?;
        for k in batch {
            tx.upsert(&k.to_be_bytes(), &val)?;
        }
        tx.commit()?;
    }
    let t1 = Instant::now();
    let mut found = 0u64;
    {
        let tx = ws.start_transaction(0)?;
        for i in 0..n {
            let k = order[((i * 7919) % n) as usize];
            found += tx.get(&k.to_be_bytes())?.is_some() as u64;
        }
        tx.abort()?;
    }
    let t2 = Instant::now();
    let (w, g) = ((t1 - t0).as_secs_f64(), (t2 - t1).as_secs_f64());
    println!(
        "rust write: {n} inserts in {w:.3} s ({:.0}/s), {n} gets in {g:.3} s ({:.0}/s), found {found}",
        n as f64 / w,
        n as f64 / g
    );
    ws.finish()?;
    db.close()?;
    Ok(())
}
