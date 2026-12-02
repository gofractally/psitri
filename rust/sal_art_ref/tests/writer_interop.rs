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
    let Some(gen) = generator() else {
        skipped(&format!("rust_written_{name}"));
        return;
    };
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for seed in seeds() {
        let what = format!("rust-written {name} seed {seed}");
        let scratch = Scratch::new(&format!("rw-{name}-{seed}"));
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
    }
}

fn cpp_written(name: &str) {
    let Some(gen) = generator() else {
        skipped(&format!("cpp_written_{name}"));
        return;
    };
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for seed in seeds() {
        let what = format!("cpp-written {name} seed {seed}");
        let scratch = Scratch::new(&format!("cw-{name}-{seed}"));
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
