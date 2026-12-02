//! The compactor: a store written here stops growing without bound, and a store
//! with dead space, whoever wrote it, is compacted and still verifies.
mod common;
use common::*;
use sal_art_ref::{Database, OpenMode, OpenOptions};
use std::path::{Path, PathBuf};

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

/// The keys of `psitri_interop_gen --bench-write`: its `rng(42)` and its shuffle.
fn bench_order(n: u64) -> Vec<u64> {
    let mut s = 42u64
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(0x1234567);
    let mut next = || {
        s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    let mut order: Vec<u64> = (0..n)
        .map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15))
        .collect();
    for i in (2..=n).rev() {
        order.swap(i as usize - 1, (next() % i) as usize);
    }
    order
}

/// The workload of `--bench-write`: `n` inserts of 8-byte keys in a random
/// order with 24-byte values, a commit every 10,000. Returns the bytes of the
/// segment file after a clean close, and the most segments it had.
fn rust_bench_write(dir: &Path, n: u64, compactor: bool) -> (u64, u64) {
    let db = Database::open_with_options(
        dir,
        OpenMode::CreateNew,
        sal_art_ref::default_config(),
        OpenOptions {
            compactor,
            ..Default::default()
        },
    )
    .unwrap();
    let order = bench_order(n);
    let val = [b'v'; 24];
    let mut most = 0;
    {
        let mut ws = db.start_write_session().unwrap();
        for batch in order.chunks(10_000) {
            let mut tx = ws.start_transaction(0).unwrap();
            for k in batch {
                tx.upsert(&k.to_be_bytes(), &val).unwrap();
            }
            tx.commit().unwrap();
            most = most.max(ws.allocator().segment_count());
        }
        // every key is there
        let tx = ws.start_transaction(0).unwrap();
        for k in order.iter().step_by(97) {
            assert_eq!(tx.get(&k.to_be_bytes()).unwrap().as_deref(), Some(&val[..]));
        }
        tx.abort().unwrap();
        ws.finish().unwrap();
    }
    db.close().unwrap();
    (std::fs::metadata(dir.join("segs")).unwrap().len(), most)
}

/// The generator built for speed, if it is there (the one with assertions on
/// otherwise): the size a C++ writer leaves depends on how its compactor keeps
/// up with its writer, and the optimized build is the one that is used.
fn bench_generator() -> Option<PathBuf> {
    let gen = generator()?;
    let rel = gen.with_file_name("psitri_interop_gen_rel");
    Some(if rel.is_file() { rel } else { gen })
}

/// The workload the notes recorded as 9.2 GiB under the Rust and 544 MiB under
/// the C++: 5,000,000 inserts with a commit every 10,000
/// (`PSITRI_SIZE_INSERTS` to change the number). With the compactor the segment
/// file must be within 1.5 times what the C++ generator leaves for the same
/// workload.
#[test]
fn a_store_written_here_is_about_as_large_as_the_cpp_leaves_it() {
    let n = env_u64("PSITRI_SIZE_INSERTS", 5_000_000);
    let scratch = Scratch::new("compaction-size");
    let (rust_bytes, most) = rust_bench_write(&scratch.path().join("rust").join("db"), n, true);
    eprintln!(
        "compaction size: {n} inserts: rust segment file {} MiB at close ({} MiB at most)",
        rust_bytes >> 20,
        most * 32
    );
    let Some(gen) = bench_generator() else {
        skipped("the comparison of the segment file's size with the C++");
        return;
    };
    let cpp_dir = scratch.path().join("cpp");
    let out = run_generator(
        &gen,
        &["--bench-write", cpp_dir.to_str().unwrap(), &n.to_string()],
        &cpp_dir,
        "bench-write",
    );
    let cpp_bytes = std::fs::metadata(cpp_dir.join("db").join("segs"))
        .unwrap()
        .len();
    eprintln!(
        "compaction size: {n} inserts: C++ segment file {} MiB at close; ratio {:.2} ({})",
        cpp_bytes >> 20,
        rust_bytes as f64 / cpp_bytes as f64,
        out.trim()
    );
    assert!(
        rust_bytes as f64 <= 1.5 * cpp_bytes as f64,
        "the Rust left a segment file of {rust_bytes} bytes, the C++ one of {cpp_bytes}"
    );
    // and the store the Rust left, compacted as it went, is one the C++ accepts
    let mut e = Expected {
        shape: "bench".into(),
        seed: 42,
        ..Default::default()
    };
    e.roots.insert(
        0,
        bench_order(n)
            .into_iter()
            .map(|k| (k.to_be_bytes().to_vec(), Val::Bytes(vec![b'v'; 24])))
            .collect(),
    );
    let rust_dir = scratch.path().join("rust");
    write_expected(&rust_dir.join("expected.txt"), &e);
    if let Some(gen) = generator() {
        cpp_verify(&gen, &rust_dir, "the store of the size test");
    }
}

/// Without the compactor the same workload grows the store many times over:
/// what the compactor is there for (a smaller run: this one writes gigabytes).
#[test]
fn without_the_compactor_the_store_only_grows() {
    let n = env_u64("PSITRI_SIZE_INSERTS", 5_000_000) / 10;
    let scratch = Scratch::new("compaction-none");
    let (with, _) = rust_bench_write(&scratch.path().join("with").join("db"), n, true);
    let (without, _) = rust_bench_write(&scratch.path().join("without").join("db"), n, false);
    eprintln!(
        "compaction: {n} inserts: {} MiB with the compactor, {} MiB without",
        with >> 20,
        without >> 20
    );
    assert!(without > 2 * with, "{without} bytes without, {with} with");
}

/// A store the C++ wrote, with dead space in it, is compacted by the Rust
/// (every segment, on demand) and reads the same, to the Rust and to the C++.
#[test]
fn a_store_the_cpp_wrote_is_compacted_and_still_verifies() {
    let Some(gen) = generator() else {
        skipped("compaction of stores the C++ wrote");
        return;
    };
    let options = OpenOptions {
        compactor: false, // compaction happens when this test says
        ..Default::default()
    };
    for shape in ["churn", "random100k", "large", "subtree_typed", "dense"] {
        for seed in seeds() {
            let what = format!("compaction of {shape}-{seed}");
            let scratch = Scratch::new(&format!("compaction-{shape}-{seed}"));
            run_generator(
                &gen,
                &[scratch.path().to_str().unwrap(), &seed.to_string(), shape],
                scratch.path(),
                &what,
            );
            let e = parse_expected(&scratch.path().join("expected.txt"));
            let dir = scratch.path().join("db");
            let bytes_before = std::fs::metadata(dir.join("segs")).unwrap().len();
            let db = Database::open_with_options(
                &dir,
                OpenMode::OpenExisting,
                sal_art_ref::default_config(),
                options,
            )
            .unwrap();
            check_database(&format!("{what}: before"), &db, &e);
            let objects = db.allocator().control_blocks().total_allocations();
            let dead_before: u64 = (0..db.allocator().segment_count() as u32)
                .map(|s| db.allocator().segment_freed_space(s) as u64)
                .sum();
            // every segment that is nobody's, whatever its dead space
            let stats = db.compact_now(0).unwrap();
            assert!(
                stats.segments > 0 && stats.objects_moved > 0,
                "{what}: nothing was compacted: {stats:?}"
            );
            assert_eq!(stats.left_behind, 0, "{what}: {stats:?}");
            assert_eq!(
                db.allocator().control_blocks().total_allocations(),
                objects,
                "{what}: compaction changed the number of objects"
            );
            check_database(&format!("{what}: after"), &db, &e);
            // a second pass moves what the first one wrote, and nothing is lost
            let again = db.compact_now(0).unwrap();
            check_database(&format!("{what}: after a second pass"), &db, &e);
            db.close().unwrap();
            let bytes_after = std::fs::metadata(dir.join("segs")).unwrap().len();
            eprintln!(
                "{what}: {objects} objects; pass 1 {stats:?}; pass 2 {again:?}; dead space \
                 before {} KiB; segment file {} -> {} MiB",
                dead_before >> 10,
                bytes_before >> 20,
                bytes_after >> 20
            );
            assert_eq!(cpp_verify(&gen, scratch.path(), &what), objects, "{what}");
            // and the C++ goes on writing it
            cpp_continue(&gen, scratch.path(), seed, &what);
            cpp_verify(&gen, scratch.path(), &format!("{what}, continued"));
        }
    }
}
