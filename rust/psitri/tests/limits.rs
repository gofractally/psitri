//! `psitri::storage_full` and `database::usage()` through the public
//! interface, field by field against the C++ (`psitri_interop_gen --fill`,
//! `--usage`, in `rust/interop/cpp/psitri_interop_gen.cpp`).
//!
//! * `--fill` writes values of one size into a new store with given limits
//!   until a write is refused, and prints the refusal's fields. The same
//!   workload is run here on a store of its own, and the fields are compared:
//!   `which`, `limit_bytes`, `disk_margin_bytes` and `os_error` exactly;
//!   `disk_free_bytes` within what a busy machine's disk moves by; `size_bytes`
//!   and how many values went in are compared and printed, and may differ by
//!   the segments the C++ provider thread prepares ahead (see the test).
//! * `--usage <db> ro` prints the C++ `usage()` of a store opened read-only.
//!   Each of the two stores (the C++'s and the Rust's) is opened read-only by
//!   both, and the fields that describe the store and its limits must be
//!   equal.
//!
//! Without a generator the comparison prints SKIPPED and the Rust side is
//! checked against the definitions.
mod common;

use common::*;
use psitri::big::{self, StorageBound, StorageUsage};
use psitri::{is_storage_full, OpenMode};
use std::collections::HashMap;
use std::path::Path;

const MIB: u64 = 1024 * 1024;
const SEGMENT: u64 = 32 * MIB;

/// "name value name value ..." after the first word.
fn fields(line: &str) -> HashMap<String, String> {
    let words: Vec<&str> = line.split_whitespace().skip(1).collect();
    words
        .chunks(2)
        .map(|pair| (pair[0].to_string(), pair[1].to_string()))
        .collect()
}
fn number(fields: &HashMap<String, String>, name: &str) -> u64 {
    fields
        .get(name)
        .unwrap_or_else(|| panic!("the generator printed no {name}"))
        .parse()
        .unwrap()
}
fn bound_name(bound: StorageBound) -> &'static str {
    match bound {
        StorageBound::ConfiguredSize => "configured_size",
        StorageBound::DiskSpace => "disk_space",
    }
}
/// The value of the n-th key of the fill workload (`fill_value` in the generator).
fn fill_value(n: u32, size: usize) -> Vec<u8> {
    (0..size)
        .map(|i| (n.wrapping_mul(31).wrapping_add((i as u32).wrapping_mul(7))) as u8)
        .collect()
}
fn config(max_size: u64, min_free: u64) -> big::Config {
    let mut cfg = big::Config::default();
    cfg.max_database_size = max_size as i64;
    cfg.min_free_disk_space = min_free as i64;
    cfg
}

struct Refusal {
    full: big::StorageFull,
    written: u32,
    usage: StorageUsage,
}

/// `fill_until_full` of the generator, through `psitri::big`.
fn fill(dir: &Path, max_size: u64, min_free: u64, value_size: usize) -> Refusal {
    let db = big::Database::open(
        &dir.join("db"),
        OpenMode::CreateOnly,
        &config(max_size, min_free),
    )
    .unwrap();
    let ws = db.start_write_session().unwrap();
    let mut written = 0u32;
    let mut refusal = None;
    while refusal.is_none() {
        let mut tx = ws.start_transaction(0).unwrap();
        for _ in 0..4 {
            match tx.upsert(&written.to_be_bytes(), &fill_value(written, value_size)) {
                Ok(()) => written += 1,
                Err(e) => {
                    assert!(is_storage_full(&e), "{e}");
                    // refused before anything changed: the transaction is whole
                    assert!(!tx.must_abort());
                    let full = e
                        .storage_full()
                        .expect("the fields of storage_full")
                        .clone();
                    assert!(e.to_string().contains(&full.what));
                    refusal = Some(full);
                    break;
                }
            }
            assert!(written < 100_000, "the store never filled");
        }
        tx.commit().unwrap();
    }
    let usage = db.usage().unwrap();
    drop(ws);
    db.close().unwrap();
    Refusal {
        full: refusal.unwrap(),
        written,
        usage,
    }
}

/// The fields of `usage()` that describe a store and its limits, and do not
/// depend on who has it open: compared exactly between the two
/// implementations, both reading `db` read-only.
fn compare_read_only_usage(
    gen: &Path,
    db: &Path,
    log: &Path,
    max_size: u64,
    min_free: u64,
    what: &str,
) {
    let out = run_generator(
        gen,
        &[
            "--usage",
            db.to_str().unwrap(),
            "ro",
            &max_size.to_string(),
            &min_free.to_string(),
        ],
        log,
        what,
    );
    let cpp = fields(
        out.lines()
            .find(|l| l.starts_with("usage "))
            .expect("a usage line"),
    );
    let rust = big::Database::open(db, OpenMode::ReadOnly, &config(max_size, min_free))
        .unwrap()
        .usage()
        .unwrap_or_else(|e| panic!("{what}: usage() of a database opened read-only: {e}"));
    let exact: [(&str, u64); 15] = [
        ("size_bytes", rust.size_bytes),
        ("limit_bytes", rust.limit_bytes),
        ("max_database_size", rust.max_database_size),
        ("min_free_disk_space", rust.min_free_disk_space),
        ("disk_free_known", rust.disk_free_known as u64),
        ("cannot_grow", rust.cannot_grow as u64),
        ("last_reservation_error", rust.last_reservation_error as u64),
        ("blocks_reserved", rust.blocks_reserved as u64),
        ("available_segments", rust.available_segments as u64),
        ("promised_segments", rust.promised_segments as u64),
        ("ordinary_segments_left", rust.ordinary_segments_left),
        ("reserve_segments", rust.reserve_segments as u64),
        ("growable_segments", rust.growable_segments),
        ("address_space_bytes", rust.address_space_bytes),
        ("segment_bytes", rust.segment_bytes),
    ];
    for (name, value) in exact {
        assert_eq!(
            value,
            number(&cpp, name),
            "{what}: usage().{name} (Rust, C++)\n{rust:?}\n{out}"
        );
    }
    assert_eq!(
        bound_name(rust.bound),
        cpp["bound"],
        "{what}: usage().bound"
    );
    // every file of the store by its length: the same files, the same lengths
    assert_eq!(
        rust.store_bytes,
        number(&cpp, "store_bytes"),
        "{what}: usage().store_bytes"
    );
    close_to(rust.disk_free_bytes, number(&cpp, "disk_free_bytes"), what);
    eprintln!(
        "{what}: read-only usage() equal in 17 fields: size {} MiB, limit {} MiB ({}), growable {}, \
         address space {} GiB, store {} bytes",
        rust.size_bytes / MIB,
        rust.limit_bytes / MIB,
        bound_name(rust.bound),
        rust.growable_segments,
        rust.address_space_bytes >> 30,
        rust.store_bytes
    );
}
/// Two readings of the filesystem's free space, a moment apart on a machine
/// that other work is using.
fn close_to(a: u64, b: u64, what: &str) {
    assert!(
        a.abs_diff(b) <= 16 * 1024 * MIB,
        "{what}: disk_free_bytes {a} and {b}"
    );
}

#[test]
fn the_configured_size_refuses_with_the_cpp_fields() {
    let (max_size, value_size) = (256 * MIB, 4 * MIB as usize);
    let temp = Scratch::new("limits-size");
    let rust_dir = temp.path().join("rust");
    let rust = fill(&rust_dir, max_size, 0, value_size);

    // by the definitions
    assert_eq!(rust.full.which, StorageBound::ConfiguredSize);
    assert_eq!(rust.full.limit_bytes, max_size);
    assert_eq!(rust.full.disk_margin_bytes, 0);
    assert_eq!(rust.full.os_error, 0);
    assert!(rust.full.size_bytes <= max_size && rust.full.size_bytes % SEGMENT == 0);
    assert!(rust.full.disk_free_bytes > 0);
    assert!(rust.written > 0);
    let u = &rust.usage;
    assert_eq!(u.bound, StorageBound::ConfiguredSize);
    assert_eq!(
        (u.limit_bytes, u.max_database_size, u.min_free_disk_space),
        (max_size, max_size, 0)
    );
    assert_eq!((u.segment_bytes, u.reserve_segments), (SEGMENT, 4));
    assert_eq!(
        u.growable_segments,
        (u.limit_bytes - u.size_bytes) / SEGMENT
    );
    assert_eq!(
        u.ordinary_segments_left, 0,
        "a write was just refused: {u:?}"
    );
    assert!(u.blocks_reserved && u.disk_free_known);
    assert!(u.store_bytes > u.size_bytes && u.store_disk_bytes > 0);

    let Some(gen) = generator() else {
        skipped("limits: the C++ numbers of a store at its configured size");
        return;
    };
    let cpp_dir = temp.path().join("cpp");
    let out = run_generator(
        &gen,
        &[
            "--fill",
            cpp_dir.to_str().unwrap(),
            &max_size.to_string(),
            "0",
            &value_size.to_string(),
        ],
        &temp.path().join("log"),
        "fill",
    );
    let cpp = fields(
        out.lines()
            .find(|l| l.starts_with("full "))
            .expect("a refusal"),
    );
    assert_eq!(bound_name(rust.full.which), cpp["which"]);
    assert_eq!(rust.full.limit_bytes, number(&cpp, "limit_bytes"));
    assert_eq!(
        rust.full.disk_margin_bytes,
        number(&cpp, "disk_margin_bytes")
    );
    assert_eq!(rust.full.os_error as u64, number(&cpp, "os_error"));
    close_to(
        rust.full.disk_free_bytes,
        number(&cpp, "disk_free_bytes"),
        "the refusal",
    );
    // The file's size when the write was refused, and how many values went in
    // before. Both implementations refuse an ordinary write when fewer than
    // four segments (the reserve) would be left of what the limit allows, so
    // the same number of values goes in. The file's size at that moment
    // need not be the same: the C++ provider thread adds segments ahead of
    // the writer up to the limit, the Rust adds one when a write is admitted
    // for it.
    let (cpp_size, cpp_written) = (number(&cpp, "size_bytes"), number(&cpp, "written"));
    eprintln!(
        "configured size: refused after {} values (C++: {cpp_written}); segment file {} MiB (C++: {} MiB) \
         of {} MiB",
        rust.written,
        rust.full.size_bytes / MIB,
        cpp_size / MIB,
        max_size / MIB
    );
    assert!(
        (rust.written as u64).abs_diff(cpp_written) <= 8,
        "values written before the refusal: {} and {cpp_written} (a segment holds 7)",
        rust.written
    );
    assert!(cpp_size <= max_size);
    assert!(
        rust.full.size_bytes.abs_diff(cpp_size) <= 4 * SEGMENT,
        "size_bytes at the refusal: {} and {cpp_size}",
        rust.full.size_bytes
    );

    // usage(): each store read by both, read-only, with these limits and
    // with others (a read-only open reports the limits it was given)
    let log = temp.path().join("log");
    for (db, whose) in [
        (cpp_dir.join("db"), "the C++ store"),
        (rust_dir.join("db"), "the Rust store"),
    ] {
        compare_read_only_usage(&gen, &db, &log, max_size, 0, whose);
        compare_read_only_usage(&gen, &db, &log, 512 * MIB, 12_345, whose);
        compare_read_only_usage(&gen, &db, &log, 64 * MIB, 0, whose);
    }
}

#[test]
fn the_disk_margin_refuses_with_the_cpp_fields() {
    // A margin no disk has free: the disk bound is the one in force, and the
    // first write is refused.
    let (max_size, margin, value_size) = (256 * MIB, 1u64 << 50, MIB as usize);
    let temp = Scratch::new("limits-disk");
    let rust_dir = temp.path().join("rust");
    let rust = fill(&rust_dir, max_size, margin, value_size);
    assert_eq!(rust.full.which, StorageBound::DiskSpace);
    assert_eq!(rust.full.disk_margin_bytes, margin);
    assert_eq!(
        rust.full.limit_bytes, rust.full.size_bytes,
        "nothing can be added"
    );
    assert!(rust.full.disk_free_bytes > 0 && rust.full.disk_free_bytes < margin);
    assert_eq!(rust.written, 0);
    assert_eq!(rust.usage.bound, StorageBound::DiskSpace);
    assert_eq!(rust.usage.limit_bytes, rust.usage.size_bytes);
    assert_eq!(rust.usage.growable_segments, 0);
    assert_eq!(rust.usage.min_free_disk_space, margin);

    let Some(gen) = generator() else {
        skipped("limits: the C++ numbers of a store bounded by the disk");
        return;
    };
    let cpp_dir = temp.path().join("cpp");
    let out = run_generator(
        &gen,
        &[
            "--fill",
            cpp_dir.to_str().unwrap(),
            &max_size.to_string(),
            &margin.to_string(),
            &value_size.to_string(),
        ],
        &temp.path().join("log"),
        "fill",
    );
    let cpp = fields(
        out.lines()
            .find(|l| l.starts_with("full "))
            .expect("a refusal"),
    );
    assert_eq!(bound_name(rust.full.which), cpp["which"]);
    assert_eq!(rust.full.limit_bytes, number(&cpp, "limit_bytes"));
    assert_eq!(rust.full.size_bytes, number(&cpp, "size_bytes"));
    assert_eq!(
        rust.full.disk_margin_bytes,
        number(&cpp, "disk_margin_bytes")
    );
    assert_eq!(rust.full.os_error as u64, number(&cpp, "os_error"));
    assert_eq!(rust.written as u64, number(&cpp, "written"));
    close_to(
        rust.full.disk_free_bytes,
        number(&cpp, "disk_free_bytes"),
        "the refusal",
    );
    eprintln!(
        "disk margin: refused at once by both, which {}, limit = size = {} bytes, margin {} bytes",
        cpp["which"], rust.full.limit_bytes, margin
    );
    let log = temp.path().join("log");
    for (db, whose) in [
        (cpp_dir.join("db"), "the C++ store"),
        (rust_dir.join("db"), "the Rust store"),
    ] {
        compare_read_only_usage(&gen, &db, &log, max_size, margin, whose);
    }
}
