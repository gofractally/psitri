//! Differential tests of the writer against the C++, both ways:
//!
//! * `rust_written_*`: for each of the generator's shapes and each seed, the Rust
//!   creates and fills a store and closes it; the C++ verifies it
//!   (`psitri_interop_gen --verify`: read as written, read again after
//!   `recovery_mode::full_verify`, and the number of objects allocated must be
//!   the number reachable); then four rounds of: the C++ writes more
//!   (`--continue`), the Rust opens the store read-write, reads every root
//!   against the expected file, writes more and closes, the C++ reads it as
//!   written (`--check`) and, every second round and at the end, verifies it.
//!   In the rounds without a `--verify` the next C++ writer starts from the
//!   Rust's control blocks and segment metadata as they are.
//! * `cpp_written_*`: the same alternation on a store the C++ generator created.
//!
//! One store at a time (each is at least 160 MB of files), in the system's
//! temporary directory, removed after use. `PSITRI_INTEROP_SEEDS`,
//! `PSITRI_INTEROP_GEN` and `PSITRI_INTEROP_KEEP` as in `interop.rs`; without a
//! generator the tests print SKIPPED and pass.
mod common;
use common::shapes::{continue_store, shape, Store};
use common::*;
use std::sync::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());
const ROUNDS: u64 = 4;

/// The alternation: C++ writes, Rust reads and writes, C++ verifies.
///
/// After every Rust write the C++ reads the store as written (`--check`, a
/// read-only open). After every second one it also runs `--verify`, whose
/// `full_verify` recovery rebuilds the control blocks and the segment metadata
/// from the segments. In the rounds between, the C++ that writes next
/// (`--continue`, an ordinary open with its compactor running) starts from the
/// control blocks, free maps, reference counts and segment metadata exactly as
/// the Rust left them. The last round ends with a `--verify`.
fn alternate(gen: &std::path::Path, dir: &std::path::Path, what: &str, seed: u64) {
    for round in 0..ROUNDS {
        let what = format!("{what}, round {round}");
        cpp_continue(gen, dir, seed * 100 + round, &what);
        let mut e = parse_expected(&dir.join("expected.txt"));
        let mut st = Store::open(&dir.join("db"));
        check_database(
            &format!("{what}: the Rust writer reads what the C++ wrote"),
            st.db(),
            &e,
        );
        let mut r = Rng::new(seed * 1000 + round);
        continue_store(&mut st, &mut e, &mut r);
        check_database(&format!("{what}: after the Rust wrote more"), st.db(), &e);
        st.close();
        add_absent(&mut e, &mut r);
        write_expected(&dir.join("expected.txt"), &e);
        cpp_check(
            gen,
            dir,
            &format!("{what}: the C++ reads what the Rust wrote"),
        );
        if round % 2 == 0 || round + 1 == ROUNDS {
            cpp_verify(
                gen,
                dir,
                &format!("{what}: the C++ verifies what the Rust wrote"),
            );
        }
    }
}

fn rust_written(name: &str) {
    rust_written_with(name, false)
}
fn rust_written_with(name: &str, read_cache: bool) {
    let Some(gen) = generator() else {
        skipped(&format!("rust_written_{name}"));
        return;
    };
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _cache = ReadCacheRounds::new(read_cache);
    for seed in seeds() {
        let what = format!("rust-written {name} seed {seed}");
        let scratch = Scratch::new(&format!(
            "rw{}-{name}-{seed}",
            if read_cache { "c" } else { "" }
        ));
        let dir = scratch.path();
        let mut e = Expected {
            shape: name.into(),
            seed,
            ..Default::default()
        };
        let mut r = Rng::new(
            seed.wrapping_mul(1_000_003)
                .wrapping_add(fnv1a(name.as_bytes())),
        );
        let mut st = Store::create(&dir.join("db"));
        shape(name)(&mut st, &mut e, &mut r);
        check_database(&format!("{what}: before close"), st.db(), &e);
        st.close();
        add_absent(&mut e, &mut r);
        write_expected(&dir.join("expected.txt"), &e);
        cpp_verify(&gen, dir, &format!("{what}: created by the Rust"));
        alternate(&gen, dir, &what, seed);
        if read_cache {
            cache_was_at_work(dir, &what);
        }
    }
}

fn cpp_written(name: &str) {
    cpp_written_with(name, false)
}
fn cpp_written_with(name: &str, read_cache: bool) {
    let Some(gen) = generator() else {
        skipped(&format!("cpp_written_{name}"));
        return;
    };
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _cache = ReadCacheRounds::new(read_cache);
    for seed in seeds() {
        let what = format!("cpp-written {name} seed {seed}");
        let scratch = Scratch::new(&format!(
            "cw{}-{name}-{seed}",
            if read_cache { "c" } else { "" }
        ));
        let dir = scratch.path();
        run_generator(
            &gen,
            &[dir.to_str().unwrap(), &seed.to_string(), name],
            dir,
            &what,
        );
        // the Rust writes first here
        let mut e = parse_expected(&dir.join("expected.txt"));
        let mut st = Store::open(&dir.join("db"));
        check_database(
            &format!("{what}: opened read-write by the Rust"),
            st.db(),
            &e,
        );
        let mut r = Rng::new(seed * 77 + 5);
        continue_store(&mut st, &mut e, &mut r);
        st.close();
        add_absent(&mut e, &mut r);
        write_expected(&dir.join("expected.txt"), &e);
        cpp_verify(&gen, dir, &format!("{what}: modified by the Rust"));
        alternate(&gen, dir, &what, seed);
        if read_cache {
            cache_was_at_work(dir, &what);
        }
    }
}

/// After the rounds with the read cache on: it did something. The totals are
/// the store's since it was created, by both languages' compactors.
fn cache_was_at_work(dir: &std::path::Path, what: &str) {
    let mut st = Store::open(&dir.join("db"));
    let totals = st.db().read_cache_totals();
    let pinned = st.db().allocator().pinned_segments();
    let health = st.db().health();
    println!(
        "{what}: read cache totals {totals:?}; pinned {pinned:?}; segments {}",
        health.segment_count
    );
    assert!(
        pinned.len() <= 2,
        "{what}: the budget is two segments: {pinned:?}"
    );
    assert_eq!(health.segments_pinned as usize, pinned.len(), "{what}");
    assert!(
        totals.policy_satisfied_bytes > 0,
        "{what}: nothing was ever taken off a promotion queue: {totals:?}"
    );
    st.close();
}

/// While it lives (under `SERIAL`), the writers of both languages open with
/// the read cache on and a pinned cache of two segments
/// (`PSITRI_INTEROP_READ_CACHE`, read by `common::shapes` and by the generator).
struct ReadCacheRounds(bool);
impl ReadCacheRounds {
    fn new(on: bool) -> Self {
        if on {
            std::env::set_var("PSITRI_INTEROP_READ_CACHE", "1");
        }
        ReadCacheRounds(on)
    }
}
impl Drop for ReadCacheRounds {
    fn drop(&mut self) {
        if self.0 {
            std::env::remove_var("PSITRI_INTEROP_READ_CACHE");
        }
    }
}

/// The alternation with the read cache on in both languages: reads are
/// sampled, the compactors promote into pinned segments, at most two
/// segments are pinned, and each language opens, reads, writes and verifies
/// what the other left (the pinned set and the cache's state included).
mod read_cache_on {
    #[test]
    fn rust_written_random100k() {
        super::rust_written_with("random100k", true);
    }
    #[test]
    fn rust_written_churn() {
        super::rust_written_with("churn", true);
    }
    #[test]
    fn cpp_written_multiroot() {
        super::cpp_written_with("multiroot", true);
    }
    #[test]
    fn cpp_written_large() {
        super::cpp_written_with("large", true);
    }
}

macro_rules! shapes {
    ($($name:ident),*) => {
        mod rust_written_store { $(#[test] fn $name() { super::rust_written(stringify!($name)); })* }
        mod cpp_written_store { $(#[test] fn $name() { super::cpp_written(stringify!($name)); })* }
    };
}
shapes!(
    empty,
    one,
    prefix,
    random100k,
    dense,
    large,
    multiroot,
    churn,
    commits,
    subtree_typed
);
