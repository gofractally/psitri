//! A smoke measurement of what the public interface costs over `sal_art_ref`
//! used directly, on one store:
//!
//!   cargo run --release -p psitri --example bench_scan -- <dir> [keys]
//!
//! It writes `keys` (default 1,000,000) keys of 24 bytes with 16-byte values
//! through `psitri::big`, then times a full forward scan and random point
//! reads three ways: a `psitri::big::Cursor` (which finds its key again on
//! every step), a `MergedCursor` over it with an empty delta, and, after the
//! store is closed and opened read-only, `sal_art_ref`'s own cursor.
use psitri::{big, DeltaStore, MergedCursor, OpenMode};
use std::time::Instant;

fn name(i: u64) -> String {
    format!(
        "acct/{:012}/bal",
        i.wrapping_mul(0x9E37_79B9_7F4A_7C15) % 1_000_000_000_000
    )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let dir = std::path::PathBuf::from(args.next().expect("usage: bench_scan <dir> [keys]"));
    let keys: u64 = args.next().map_or(1_000_000, |n| n.parse().expect("keys"));
    let _ = std::fs::remove_dir_all(&dir);
    let per = |t: Instant, n: u64| t.elapsed().as_nanos() as f64 / n as f64;
    {
        let db = big::Database::open(&dir, OpenMode::CreateOnly, &big::Config::default())?;
        let ws = db.start_write_session()?;
        let t = Instant::now();
        let mut tx = ws.start_transaction(0)?;
        for i in 0..keys {
            tx.upsert(name(i).as_bytes(), b"0000000000000000")?;
        }
        tx.commit()?;
        println!(
            "write   psitri::big::Transaction   {:8.1} ns/key",
            per(t, keys)
        );

        let tree = ws.get_root(0)?;
        let mut c = tree.snapshot_cursor()?;
        let (t, mut n, mut bytes) = (Instant::now(), 0u64, 0usize);
        let mut more = c.seek_begin()?;
        while more {
            c.get_value(|v| bytes += v.len())?;
            n += 1;
            more = c.next()?;
        }
        println!(
            "scan    psitri::big::Cursor         {:8.1} ns/key  ({n} keys, {bytes} bytes)",
            per(t, n)
        );

        let mut c = MergedCursor::new(DeltaStore::new().freeze(), tree.snapshot_cursor()?);
        let (t, mut n) = (Instant::now(), 0u64);
        let mut more = c.seek_begin()?;
        while more {
            c.get_value(|v| bytes += v.len())?;
            n += 1;
            more = c.next()?;
        }
        println!(
            "scan    MergedCursor over it        {:8.1} ns/key  ({n} keys)",
            per(t, n)
        );

        let t = Instant::now();
        let mut found = 0u64;
        for i in 0..keys {
            found += tree.get_with(name((i * 7919) % keys).as_bytes(), |_| {})? as u64;
        }
        println!(
            "get     psitri::big::Tree           {:8.1} ns/key  ({found} found)",
            per(t, keys)
        );
        drop((c, tree, ws));
        db.close()?;
    }
    let db = sal_art_ref::Database::open_read_only(&dir)?;
    let root = db.root(0)?;
    let mut c = root.cursor();
    let (t, mut n, mut bytes) = (Instant::now(), 0u64, 0usize);
    let mut more = c.seek_begin()?;
    while more {
        bytes += c.value()?.map_or(0, |v| v.len());
        n += 1;
        more = c.next()?;
    }
    println!(
        "scan    sal_art_ref::Cursor         {:8.1} ns/key  ({n} keys, {bytes} bytes)",
        per(t, n)
    );
    let t = Instant::now();
    let mut found = 0u64;
    for i in 0..keys {
        found += root.get(name((i * 7919) % keys).as_bytes())?.is_some() as u64;
    }
    println!(
        "get     sal_art_ref::Tree           {:8.1} ns/key  ({found} found)",
        per(t, keys)
    );
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
