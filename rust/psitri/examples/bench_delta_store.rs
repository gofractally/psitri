//! What `psitri::DeltaStore` costs per operation, for comparison with the C++
//! `psitri::delta_store` (benchmarks/delta_store_bench.cpp runs the same
//! workloads on the same bytes; gofractally/psitri issue 60).
//!
//!   cargo run --release -p psitri --example bench_delta_store -- \
//!       <key_len> <value_len> <entries> [reps] [groups]
//!
//! `groups` is a string of letters choosing what runs (default "ABCDEFHI"):
//!
//!   A  no view ever taken: put of new keys in random order, find hit, find
//!      miss, replace, erase of existing keys (a tombstone over a value), erase
//!      of absent keys (a new tombstone), clear
//!   B  no view: put of new keys in ascending order
//!   C  reads through a frozen view of a randomly filled store: freeze itself,
//!      at_or_after of absent and of present keys, forward walk, reverse walk
//!   D  a view frozen after the fill and held: put of new keys
//!   E  the same: replace
//!   F  the same: erase of existing keys
//!   H  save() every 16 writes, the latest mark held: put of new keys
//!   I  the same: replace
//!
//! Keys: a 9-byte prefix common to all, a table prefix (2, 16 or 48 bytes for
//! keys under 32, under 96, or longer) shared by the keys of one of 16 tables,
//! 4 bytes that are a bijection of the key's number, then filler. Set A is
//! numbers 0..n, set B ("absent" / "new") n..2n.
//!
//! Each line of output is one measurement of one repetition:
//!   R,rust,<key>,<value>,<n>,<op>,<rep>,<ns/op>,<ops>,<allocs/op>,<alloc bytes/op>,<check>
//!   M,rust,<key>,<value>,<n>,<what>,<rep>,<bytes>
//! `check` is a sum over what the operation read; the C++ prints the same sums.
use psitri::DeltaStore;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::UnsafeCell;
use std::hint::black_box;
use std::time::Instant;

// ── a counting allocator (the bench is single-threaded) ──────────────────────
struct Counts {
    allocs: u64,
    bytes: u64,
    live: u64,
}
struct Counting(UnsafeCell<Counts>);
// One thread only ever allocates here.
unsafe impl Sync for Counting {}
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let c = &mut *self.0.get();
        c.allocs += 1;
        c.bytes += l.size() as u64;
        c.live += l.size() as u64;
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        let c = &mut *self.0.get();
        c.live -= l.size() as u64;
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let c = &mut *self.0.get();
        c.allocs += 1;
        c.bytes += new as u64;
        c.live = c.live + new as u64 - l.size() as u64;
        System.realloc(p, l, new)
    }
}
#[global_allocator]
static ALLOC: Counting = Counting(UnsafeCell::new(Counts {
    allocs: 0,
    bytes: 0,
    live: 0,
}));
fn counts() -> (u64, u64, u64) {
    let c = unsafe { &*ALLOC.0.get() };
    (c.allocs, c.bytes, c.live)
}

// ── the generator shared with the C++ ────────────────────────────────────────
fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}
fn fmix32(mut h: u32) -> u32 {
    h ^= h >> 16;
    h = h.wrapping_mul(0x85EB_CA6B);
    h ^= h >> 13;
    h = h.wrapping_mul(0xC2B2_AE35);
    h ^ (h >> 16)
}
/// `len` bytes of the stream that starts at `seed`.
fn fill(out: &mut [u8], seed: u64) {
    let mut st = seed;
    for chunk in out.chunks_mut(8) {
        let w = splitmix64(&mut st).to_le_bytes();
        chunk.copy_from_slice(&w[..chunk.len()]);
    }
}
const COMMON: [u8; 9] = [0x01, 0x00, 0x00, 0x00, 0x00, 0x5A, 0x3C, 0x91, 0xE7];
const TABLES: u64 = 16;
fn table_prefix_len(key_len: usize) -> usize {
    if key_len < 32 {
        2
    } else if key_len < 96 {
        16
    } else {
        48
    }
}
fn make_key(out: &mut [u8], i: u64) {
    let p = table_prefix_len(out.len());
    out[..9].copy_from_slice(&COMMON);
    fill(&mut out[9..9 + p], 0x7461_626C_0000 + i % TABLES);
    out[9 + p..13 + p].copy_from_slice(&fmix32(i as u32).to_be_bytes());
    fill(&mut out[13 + p..], i.wrapping_mul(0xD6E8_FEB8_6659_FD93).wrapping_add(1));
}
fn permutation(n: usize, seed: u64) -> Vec<u32> {
    let mut p: Vec<u32> = (0..n as u32).collect();
    let mut st = seed;
    for i in (1..n).rev() {
        let j = (splitmix64(&mut st) % (i as u64 + 1)) as usize;
        p.swap(i, j);
    }
    p
}
fn fnv(h: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *h = (*h ^ *b as u64).wrapping_mul(0x0000_0100_0000_01B3);
    }
}

// ── measurement ─────────────────────────────────────────────────────────────
#[derive(Default, Clone)]
struct Acc {
    name: &'static str,
    ns: u128,
    ops: u64,
    allocs: u64,
    bytes: u64,
    check: u64,
}
struct Recorder {
    accs: Vec<Acc>,
}
impl Recorder {
    fn timed(&mut self, name: &'static str, ops: u64, f: impl FnOnce() -> u64) {
        let (a0, b0, _) = counts();
        let t = Instant::now();
        let check = f();
        let ns = t.elapsed().as_nanos();
        let (a1, b1, _) = counts();
        let at = match self.accs.iter().position(|a| a.name == name) {
            Some(at) => at,
            None => {
                self.accs.push(Acc {
                    name,
                    ..Acc::default()
                });
                self.accs.len() - 1
            }
        };
        let acc = &mut self.accs[at];
        acc.ns += ns;
        acc.ops += ops;
        acc.allocs += a1 - a0;
        acc.bytes += b1 - b0;
        acc.check = acc.check.wrapping_add(check);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        eprintln!("usage: bench_delta_store <key_len> <value_len> <entries> [reps] [groups]");
        std::process::exit(2);
    }
    let kl: usize = args[0].parse().expect("key_len");
    let vl: usize = args[1].parse().expect("value_len");
    let n: usize = args[2].parse().expect("entries");
    let reps: usize = args.get(3).map_or(5, |r| r.parse().expect("reps"));
    let groups = args.get(4).map_or("ABCDEFHI", |g| g.as_str());
    assert!(kl >= 16 && vl >= 1 && vl <= 256 && n >= 2);
    let rounds = (100_000 / n).max(1);
    const FREEZES: u64 = 100;

    // keys: A = 0..n, B = n..2n
    let mut keys = vec![0u8; 2 * n * kl];
    for (i, k) in keys.chunks_mut(kl).enumerate() {
        make_key(k, i as u64);
    }
    let a = |i: usize| &keys[i * kl..(i + 1) * kl];
    let b = |i: usize| &keys[(n + i) * kl..(n + i + 1) * kl];
    let mut pool = vec![0u8; 4096 + 256];
    fill(&mut pool, 0x76_616C);
    let val = |i: usize| &pool[(i * 7) % 4096..][..vl];
    let perm1 = permutation(n, 1);
    let perm2 = permutation(n, 2);
    let mut sorted: Vec<u32> = (0..n as u32).collect();
    sorted.sort_by(|x, y| a(*x as usize).cmp(a(*y as usize)));
    let mut h = 0xCBF2_9CE4_8422_2325u64;
    fnv(&mut h, &keys);
    for i in 0..n {
        fnv(&mut h, val(i));
    }
    for i in 0..n {
        fnv(&mut h, &perm1[i].to_le_bytes());
        fnv(&mut h, &perm2[i].to_le_bytes());
        fnv(&mut h, &sorted[i].to_le_bytes());
    }
    println!("I,rust,{kl},{vl},{n},input_fnv,{h:016x},rounds,{rounds}");

    let has = |g: char| groups.contains(g);
    for rep in 0..reps {
        let mut r = Recorder { accs: Vec::new() };
        let mut mem: Vec<(&'static str, u64)> = Vec::new();
        let mut note = |what: &'static str, v: u64| {
            if !mem.iter().any(|m| m.0 == what) {
                mem.push((what, v));
            }
        };
        let nn = n as u64;
        // A store that has never been frozen or saved, and one that has.
        let mut plain = DeltaStore::new();
        let mut cow = DeltaStore::new();
        for _round in 0..rounds {
            if has('A') {
                let s = &mut plain;
                s.clear();
                let (_, _, live0) = counts();
                r.timed("put_new_random", nn, || {
                    for i in 0..n {
                        s.put(a(i), val(i)).unwrap();
                    }
                    s.size() as u64
                });
                note("bytes_after_fill", s.bytes());
                note("heap_live_after_fill", counts().2 - live0);
                r.timed("find_hit", nn, || {
                    let mut sum = 0u64;
                    for &j in &perm1 {
                        let e = s.find(a(j as usize)).unwrap();
                        sum += e.value()[0] as u64 + e.size() as u64;
                    }
                    sum
                });
                r.timed("find_miss", nn, || {
                    let mut sum = 0u64;
                    for i in 0..n {
                        sum += s.find(b(i)).is_none() as u64;
                    }
                    sum
                });
                r.timed("replace", nn, || {
                    for &j in &perm1 {
                        s.put(a(j as usize), val(j as usize + 1)).unwrap();
                    }
                    s.size() as u64
                });
                note("bytes_after_fill_replace", s.bytes());
                note("heap_live_after_fill_replace", counts().2 - live0);
                r.timed("erase_existing", nn, || {
                    for &j in &perm2 {
                        s.erase(a(j as usize));
                    }
                    s.size() as u64
                });
                r.timed("erase_absent", nn, || {
                    for i in 0..n {
                        s.erase(b(i));
                    }
                    s.size() as u64
                });
                note("bytes_after_fill_replace_erase_erase", s.bytes());
                r.timed("clear_per_entry", 2 * nn, || {
                    s.clear();
                    s.size() as u64
                });
            }
            if has('B') {
                let s = &mut plain;
                s.clear();
                r.timed("put_new_ascending", nn, || {
                    for &j in &sorted {
                        s.put(a(j as usize), val(j as usize)).unwrap();
                    }
                    s.size() as u64
                });
                note("bytes_after_ascending_fill", s.bytes());
                s.clear();
            }
            if has('C') {
                let s = &mut cow;
                s.clear();
                for i in 0..n {
                    s.put(a(i), val(i)).unwrap();
                }
                r.timed("freeze", FREEZES, || {
                    let mut sum = 0u64;
                    for _ in 0..FREEZES {
                        let v = s.freeze();
                        sum += black_box(&v).is_empty() as u64;
                    }
                    sum
                });
                r.timed("save", FREEZES, || {
                    let mut sum = 0u64;
                    for _ in 0..FREEZES {
                        let m = s.save();
                        sum += black_box(&m).size() as u64;
                    }
                    sum
                });
                let v = s.freeze();
                r.timed("at_or_after_absent", nn, || {
                    let mut sum = 0u64;
                    for i in 0..n {
                        let it = v.at_or_after(b(i));
                        if !it.is_end() {
                            sum += it.key()[kl - 1] as u64 + 1;
                        }
                    }
                    sum
                });
                r.timed("at_or_after_present", nn, || {
                    let mut sum = 0u64;
                    for &j in &perm1 {
                        let it = v.at_or_after(a(j as usize));
                        if !it.is_end() {
                            sum += it.key()[kl - 1] as u64 + 1;
                        }
                    }
                    sum
                });
                r.timed("walk_forward", nn, || {
                    let mut sum = 0u64;
                    let mut it = v.begin();
                    while !it.is_end() {
                        sum += it.key()[kl - 1] as u64 + it.value().value()[0] as u64 + 1;
                        it.advance();
                    }
                    sum
                });
                r.timed("walk_reverse", nn, || {
                    let mut sum = 0u64;
                    let mut it = v.end();
                    while it.retreat() {
                        sum += it.key()[kl - 1] as u64 + it.value().value()[0] as u64 + 1;
                    }
                    sum
                });
            }
            if has('D') {
                let s = &mut cow;
                s.clear();
                for i in 0..n {
                    s.put(a(i), val(i)).unwrap();
                }
                let before = s.bytes();
                let v = s.freeze();
                r.timed("view_put_new_random", nn, || {
                    for i in 0..n {
                        s.put(b(i), val(i)).unwrap();
                    }
                    s.size() as u64
                });
                note("view_put_new_bytes_added", s.bytes() - before);
                black_box(&v);
            }
            if has('E') {
                let s = &mut cow;
                s.clear();
                for i in 0..n {
                    s.put(a(i), val(i)).unwrap();
                }
                let before = s.bytes();
                let v = s.freeze();
                r.timed("view_replace", nn, || {
                    for &j in &perm1 {
                        s.put(a(j as usize), val(j as usize + 1)).unwrap();
                    }
                    s.size() as u64
                });
                note("view_replace_bytes_added", s.bytes() - before);
                black_box(&v);
            }
            if has('F') {
                let s = &mut cow;
                s.clear();
                for i in 0..n {
                    s.put(a(i), val(i)).unwrap();
                }
                let before = s.bytes();
                let v = s.freeze();
                r.timed("view_erase_existing", nn, || {
                    for &j in &perm2 {
                        s.erase(a(j as usize));
                    }
                    s.size() as u64
                });
                note("view_erase_bytes_added", s.bytes() - before);
                black_box(&v);
            }
            if has('H') {
                let s = &mut cow;
                s.clear();
                for i in 0..n {
                    s.put(a(i), val(i)).unwrap();
                }
                let before = s.bytes();
                let mut mark = s.save();
                r.timed("save16_put_new_random", nn, || {
                    for i in 0..n {
                        if i % 16 == 0 {
                            mark = s.save();
                        }
                        s.put(b(i), val(i)).unwrap();
                    }
                    s.size() as u64 + mark.size() as u64
                });
                note("save16_put_new_bytes_added", s.bytes() - before);
            }
            if has('I') {
                let s = &mut cow;
                s.clear();
                for i in 0..n {
                    s.put(a(i), val(i)).unwrap();
                }
                let before = s.bytes();
                let mut mark = s.save();
                r.timed("save16_replace", nn, || {
                    for (i, &j) in perm1.iter().enumerate() {
                        if i % 16 == 0 {
                            mark = s.save();
                        }
                        s.put(a(j as usize), val(j as usize + 1)).unwrap();
                    }
                    s.size() as u64 + mark.size() as u64
                });
                note("save16_replace_bytes_added", s.bytes() - before);
            }
        }
        for acc in &r.accs {
            println!(
                "R,rust,{kl},{vl},{n},{},{rep},{:.2},{},{:.3},{:.1},{}",
                acc.name,
                acc.ns as f64 / acc.ops as f64,
                acc.ops,
                acc.allocs as f64 / acc.ops as f64,
                acc.bytes as f64 / acc.ops as f64,
                acc.check
            );
        }
        for (what, v) in &mem {
            println!("M,rust,{kl},{vl},{n},{what},{rep},{v}");
        }
    }
}
