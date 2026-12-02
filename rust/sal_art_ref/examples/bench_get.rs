//! Times random point reads of root 0 of a database, as
//! `psitri_interop_gen --bench-get` does for the C++ reader: the same keys (every
//! key of the root), the same pseudo-random order, three passes.
//!
//!   cargo run --release --example bench_get -- <dir>/db <reads>
use sal_art_ref::Database;
use std::time::Instant;

/// A key as libc++'s `std::string` holds it: up to 22 bytes in place, a longer one
/// elsewhere, one load away.
#[derive(Clone, Copy)]
struct Key {
    /// `[len, bytes..]` when `len <= 22`; else `[0xFF, offset (LE u64), length (LE u32)]`
    /// into the buffer of long keys.
    data: [u8; 24],
}
impl Key {
    fn new(key: &[u8], long_keys: &mut Vec<u8>) -> Key {
        let mut data = [0u8; 24];
        if key.len() <= 22 {
            data[0] = key.len() as u8;
            data[1..1 + key.len()].copy_from_slice(key);
        } else {
            data[0] = 0xFF;
            data[1..9].copy_from_slice(&(long_keys.len() as u64).to_le_bytes());
            data[9..13].copy_from_slice(&(key.len() as u32).to_le_bytes());
            long_keys.extend_from_slice(key);
        }
        Key { data }
    }
    fn bytes<'k>(&'k self, long_keys: &'k [u8]) -> &'k [u8] {
        if self.data[0] == 0xFF {
            let at = u64::from_le_bytes(self.data[1..9].try_into().unwrap()) as usize;
            let len = u32::from_le_bytes(self.data[9..13].try_into().unwrap()) as usize;
            &long_keys[at..at + len]
        } else {
            &self.data[1..1 + self.data[0] as usize]
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: bench_get <database dir> <reads>");
        std::process::exit(2);
    }
    let n: usize = args[2].parse()?;
    let db = Database::open_read_only(&args[1])?;
    let root = db.root(0)?;
    // The C++ loop keeps its keys in a std::vector<std::string>, where a key of up
    // to 22 bytes lies inside the 24-byte string object. The same here, so that
    // both loops pay the same number of cache misses to fetch a key.
    let mut keys: Vec<Key> = Vec::new();
    let mut long_keys: Vec<u8> = Vec::new();
    let mut c = root.cursor();
    let mut more = c.seek_begin()?;
    while more {
        keys.push(Key::new(c.key(), &mut long_keys));
        more = c.next()?;
    }
    if keys.is_empty() {
        eprintln!("root 0 is empty");
        std::process::exit(2);
    }
    // the generator's rng(42)
    let mut s: u64 = 42u64
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(0x1234567);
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
    for pass in 0..3 {
        let mut bytes = 0u64;
        let start = Instant::now();
        for &o in &order {
            if let Some(v) = root.get(keys[o as usize].bytes(&long_keys))? {
                bytes += v.len() as u64;
            }
        }
        let ns = start.elapsed().as_nanos() as f64;
        println!(
            "rust get pass {pass}: {} keys, {n} reads, {:.1} ns/op, {bytes} value bytes",
            keys.len(),
            ns / n as f64
        );
    }
    Ok(())
}
