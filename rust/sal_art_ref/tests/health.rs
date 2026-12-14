//! `Database::health()`: the passive health figures of a store
//! (gofractally/psibase#2396), at the level of the engine and its allocator:
//! segments by state, reclaimable bytes, bytes written, the oldest reader's
//! lag, that no segment is read, and that the C++ reports the same figures
//! for the same store.
mod common;
use common::*;
use sal::{AllocatorSession, SegmentHealth, StoreHealth, SEGMENT_SIZE};
use sal_art_ref::{Database, OpenMode, OpenOptions};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const FLAG_ACTIVE: u32 = 4;
const FLAG_FREE: u32 = 16;

fn open(dir: &Path, compactor: bool) -> Database {
    Database::open_with_options(
        dir,
        OpenMode::CreateOrOpen,
        sal_art_ref::default_config(),
        OpenOptions {
            compactor,
            ..Default::default()
        },
    )
    .unwrap()
}
fn key(i: u32) -> [u8; 12] {
    let mut k = *b"key-00000000";
    k[4..].copy_from_slice(format!("{i:08}").as_bytes());
    k
}
/// What the compactor thread would take of `map`: segments that are
/// read-only and in no other state, with freed space at or over the
/// threshold of their kind (pinned or not, by the flag).
fn compactable(cfg: &sal::RuntimeConfig, map: &[SegmentHealth]) -> usize {
    let thresholds = sal::CompactThresholds {
        unpinned_bytes: sal::compact_threshold_bytes(
            cfg.compact_unpinned_unused_threshold_mb as u32,
        ),
        pinned_bytes: sal::compact_threshold_bytes(cfg.compact_pinned_unused_threshold_mb as u32),
        cannot_grow_bytes: 0,
        min_sealed_ms: 0,
    };
    map.iter()
        .enumerate()
        .filter(|(seg, s)| sal::qualifies(*seg as u32, s.freed, s.flags, 0, 0, &thresholds))
        .count()
}
fn states(h: &StoreHealth) -> u32 {
    h.segments_free
        + h.segments_active
        + h.segments_read_only
        + h.segments_pending
        + h.segments_queued
}
/// `keys` values of 4 KiB under `key(first..)`, 200 to a commit.
fn fill(db: &Database, first: u32, keys: u32) {
    let value = [b'v'; 4096];
    let mut ws = db.start_write_session().unwrap();
    let mut i = first;
    while i < first + keys {
        let mut tx = ws.start_transaction(0).unwrap();
        for _ in 0..200 {
            tx.upsert(&key(i), &value).unwrap();
            i += 1;
        }
        tx.commit().unwrap();
    }
    ws.finish().unwrap();
}
fn remove(db: &Database, keys: impl Iterator<Item = u32>) {
    let mut ws = db.start_write_session().unwrap();
    let mut tx = ws.start_transaction(0).unwrap();
    for i in keys {
        assert!(tx.remove(&key(i)).unwrap());
    }
    tx.commit().unwrap();
    ws.finish().unwrap();
}

#[test]
fn segments_by_state_reclaimable_bytes_and_bytes_written() {
    let scratch = Scratch::new("health-segments");
    let db = open(&scratch.path().join("db"), false);
    let empty = db.health();
    assert_eq!(
        empty.prior_shutdown,
        Some(sal::shutdown_record::PriorShutdown::Clean)
    ); // new
    assert!(!empty.compactor_running);
    assert_eq!(empty.sessions, 0);
    assert_eq!(empty.operations, [0; sal::SESSION_OPERATION_COUNT]);
    assert_eq!(empty.bytes_written, 0);
    assert!(empty.control_block_zones >= 1);
    assert_ne!(empty.cache_difficulty, 0);

    // A sampler on a thread that is no session, through its own handle, while
    // the writer runs: the totals never go back.
    const KEYS: u32 = 4000; // 16 MiB of values
    let reader = db.health_reader();
    let stop = AtomicBool::new(false);
    let full = std::thread::scope(|scope| {
        let sampler = scope.spawn(|| {
            let mut last = reader.sample().unwrap();
            let mut map = vec![SegmentHealth::default(); 4096];
            let mut samples = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let now = reader.sample().unwrap();
                assert!(now.bytes_written >= last.bytes_written);
                assert!(now.segment_count >= last.segment_count);
                assert!(reader.segments(&mut map).unwrap() <= map.len());
                last = now;
                samples += 1;
            }
            samples
        });
        fill(&db, 0, KEYS);
        stop.store(true, Ordering::Relaxed);
        assert!(sampler.join().unwrap() > 0);
        db.health()
    });

    // every segment of the file is in exactly one state
    assert_eq!(states(&full), full.segment_count);
    assert!(full.segment_count >= 1);
    assert_eq!(full.store_bytes, full.segment_count as u64 * SEGMENT_SIZE);
    assert_eq!(
        full.store_bytes,
        db.allocator().segment_count() * SEGMENT_SIZE
    );
    assert!(full.store_bytes >= KEYS as u64 * 4096);
    assert!(
        full.bytes_written >= KEYS as u64 * 4096,
        "{}",
        full.bytes_written
    );
    assert!(full.limit_bytes >= full.store_bytes);
    assert!(!full.cannot_grow);
    assert_eq!(full.sessions, 0); // the write session has ended
                                  // pinned: what the provider handed out while a pinned cache is configured
                                  // (a placement, by the flag); nothing is locked into memory unless asked
    let pinned_cache = sal_art_ref::default_config().max_pinned_cache_size_mb != 0;
    assert_eq!(full.segments_pinned != 0, pinned_cache);
    assert_eq!(full.mlock_failures, 0);
    assert_eq!(full, reader.sample().unwrap()); // the handle and the database: one source

    // the segment map says the same as the counts
    let mut map = vec![SegmentHealth::default(); full.segment_count as usize + 8];
    let n = db.health_segments(&mut map);
    assert_eq!(n, full.segment_count as usize);
    let live = map[..n].iter().filter(|s| s.flags & FLAG_FREE == 0);
    assert_eq!(
        live.clone().map(|s| s.freed as u64).sum::<u64>(),
        full.reclaimable_bytes
    );
    assert_eq!(
        map[..n].iter().filter(|s| s.flags & FLAG_FREE != 0).count() as u32,
        full.segments_free
    );
    assert_eq!(
        map[..n]
            .iter()
            .filter(|s| s.flags & FLAG_ACTIVE != 0)
            .count() as u32,
        full.segments_active
    );
    assert_eq!(
        map[..n].iter().filter(|s| s.flags & 2 != 0).count() as u32,
        full.segments_pinned
    );
    assert_eq!(db.health_segments(&mut map[..1]), 1);
    assert_eq!(db.health_segments(&mut []), 0);

    // Removing half of the values frees their bytes where they lie.
    remove(&db, (0..KEYS).step_by(2));
    let after = db.health();
    assert!(
        after.reclaimable_bytes >= full.reclaimable_bytes + (KEYS as u64 / 2) * 4096,
        "{} -> {}",
        full.reclaimable_bytes,
        after.reclaimable_bytes
    );
    assert!(after.bytes_written > full.bytes_written);
    // by the compactor's threshold: what it would take is what holds that much
    let n = db.health_segments(&mut map);
    assert_eq!(
        after.segments_compactable as usize,
        compactable(&sal_art_ref::default_config(), &map[..n])
    );

    // The handle does not keep the store: after the close it answers nothing.
    db.close().unwrap();
    assert!(reader.sample().is_none());
    assert!(reader.segments(&mut map).is_none());
}

#[test]
fn a_held_read_lock_shows_as_the_oldest_readers_lag() {
    let scratch = Scratch::new("health-lag");
    let db = open(&scratch.path().join("db"), false);
    const KEYS: u32 = 32_000; // 125 MiB: several segments
    fill(&db, 0, KEYS);
    assert_eq!(db.health().oldest_reader_lag, 0);

    // A reader that holds its read lock: what is emptied from here on waits in
    // the recycle queue behind the position the reader locked.
    let mut reader = AllocatorSession::new(db.allocator()).unwrap();
    let _ = reader.reader();
    assert!(reader.holds_read_lock());
    assert_eq!(db.health().oldest_reader_lag, 0); // locked at the queue's end
    assert_eq!(db.health().sessions, 1);

    remove(&db, 0..KEYS);
    let compacted = db.compact_now(0).unwrap();
    let held = db.health();
    assert!(held.oldest_reader_lag >= 2, "{held:?} {compacted:?}");
    // what waits behind the reader is still in the queue
    assert_eq!(held.recycled_queue_depth, held.oldest_reader_lag);
    assert_eq!(held.segments_pending, held.oldest_reader_lag);
    assert_eq!(states(&held), held.segment_count);

    // Released: no reader is behind, and the queue is taken.
    reader.release_read_lock();
    assert_eq!(db.health().oldest_reader_lag, 0);
    db.compact_now(0).unwrap();
    let released = db.health();
    assert_eq!(released.recycled_queue_depth, 0);
    assert_eq!(released.segments_pending, 0);
    assert!(released.segments_free >= held.segments_free + held.oldest_reader_lag);
    reader.finish().unwrap();
    db.close().unwrap();
}

#[test]
fn the_compactor_reports_being_alive() {
    let scratch = Scratch::new("health-compactor");
    let db = open(&scratch.path().join("db"), true);
    let reader = db.health_reader();
    let h = db.health();
    assert!(h.compactor_running);
    assert!(h.compactor_last_alive_ms > 0);
    // the compactor takes a session, and its heartbeat moves on
    let end = Instant::now() + Duration::from_secs(10);
    while db.health().compactor_last_alive_ms == h.compactor_last_alive_ms
        || db.health().sessions == 0
    {
        assert!(Instant::now() < end, "the heartbeat never advanced");
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(db.health().compactor_heartbeat_age_ms < 5_000);
    db.close().unwrap();
    assert!(reader.sample().is_none());
}

#[test]
fn health_reads_no_segment() {
    let scratch = Scratch::new("health-passive");
    let db = open(&scratch.path().join("db"), false); // no thread that reads segments
    fill(&db, 0, 2000);
    let reader = db.health_reader();
    let before = db.health();
    let mut map_before = vec![SegmentHealth::default(); before.segment_count as usize];
    assert_eq!(db.health_segments(&mut map_before), map_before.len());

    // The whole segment file, data and footers, made inaccessible: any read of
    // it by a sample would end the test with a fault.
    let (base, bytes) = db.allocator().testing_segment_mapping();
    assert_eq!(bytes as u64, before.store_bytes);
    // SAFETY: the mapping is this store's, nothing uses it meanwhile (no
    // session, no thread), and its access is restored below.
    assert_eq!(
        unsafe { libc::mprotect(base.cast(), bytes, libc::PROT_NONE) },
        0
    );
    let during = reader.sample().unwrap();
    let direct = db.health();
    let mut map = vec![SegmentHealth::default(); before.segment_count as usize];
    let n = reader.segments(&mut map).unwrap();
    // SAFETY: as above.
    assert_eq!(
        unsafe { libc::mprotect(base.cast(), bytes, libc::PROT_READ | libc::PROT_WRITE) },
        0
    );
    assert_eq!(during, before);
    assert_eq!(direct, before);
    assert_eq!(n, map_before.len());
    assert_eq!(map, map_before);
    db.close().unwrap();
}

// ── the same store, read by both implementations ──────────────────────────────

/// `psitri_interop_gen --health <db> ro`: the figures as `name=value`, and
/// the segment map.
fn cpp_health(
    gen: &Path,
    db: &Path,
    log: &Path,
    what: &str,
) -> (Vec<(String, u64)>, Vec<SegmentHealth>) {
    let out = run_generator(gen, &["--health", db.to_str().unwrap(), "ro"], log, what);
    let mut fields = Vec::new();
    let mut map = Vec::new();
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("seg ") {
            let n: Vec<u64> = rest.split(' ').map(|v| v.parse().unwrap()).collect();
            assert_eq!(n[0] as usize, map.len());
            map.push(SegmentHealth {
                flags: n[1] as u32,
                freed: n[2] as u32,
                vage: n[3],
            });
        } else if let Some((name, value)) = line.split_once('=') {
            fields.push((name.to_string(), value.parse().unwrap()));
        }
    }
    (fields, map)
}
/// The C++ opens `db` read-only and reports its health, then the Rust opens
/// it read-write (no compactor) and reports its own: every figure that
/// describes the store (and not who has it open) must be equal, and the
/// segment maps the same.
///
/// Read-only for the C++ because its read-write open starts its compactor and
/// its provider, which change the figures while they are printed; its
/// read-only open brings the provider's state in order in a private copy of
/// the header (segments left queued are free again), which is what the Rust's
/// read-write open does to the header itself. (A Rust read-only open maps the
/// header as the last writer left it and reports that.) The pinned flag is
/// left out: the C++ keeps what the last writer pinned, this port clears it.
fn compare_health(gen: &Path, db: &Path, log: &Path, what: &str) {
    let (cpp, cpp_map) = cpp_health(gen, db, log, what);
    // Both read-only: neither reserves for the store nor zeroes its totals, so
    // both report the three words the last read-write owner left in the header
    // (144, 152, 160), whichever implementation that was: the same bytes.
    {
        let ro = sal::Allocator::open_read_only(db).unwrap();
        let h = ro.health();
        drop(ro);
        for (name, value) in [
            ("address_space_asked_bytes", h.address_space_asked_bytes),
            ("address_space_granted_bytes", h.address_space_granted_bytes),
            ("compactor_bytes_copied", h.compactor_bytes_copied),
        ] {
            let c = cpp.iter().find(|(n, _)| n == name).unwrap().1;
            assert_eq!(value, c, "{what}: {name} read-only (Rust, C++)");
        }
        assert!(
            h.address_space_asked_bytes >= h.store_bytes,
            "{what}: {h:?}"
        );
        assert!(
            h.address_space_granted_bytes >= h.store_bytes,
            "{what}: {h:?}"
        );
    }
    let store = open(db, false);
    let rust = store.health();
    let mut rust_map = vec![SegmentHealth::default(); rust.segment_count as usize];
    assert_eq!(store.health_segments(&mut rust_map), rust_map.len());
    let cfg = store.allocator().config();
    store.close().unwrap();
    let cpp_of = |name: &str| {
        cpp.iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("{what}: the C++ printed no {name}"))
            .1
    };
    let exact: [(&str, u64); 18] = [
        ("store_bytes", rust.store_bytes),
        ("segment_count", rust.segment_count as u64),
        ("segments_free", rust.segments_free as u64),
        ("segments_active", rust.segments_active as u64),
        ("segments_read_only", rust.segments_read_only as u64),
        ("segments_pending", rust.segments_pending as u64),
        ("segments_queued", rust.segments_queued as u64),
        ("reclaimable_bytes", rust.reclaimable_bytes),
        ("oldest_reader_lag", rust.oldest_reader_lag as u64),
        ("recycled_queue_depth", rust.recycled_queue_depth as u64),
        ("control_block_zones", rust.control_block_zones as u64),
        ("cannot_grow", rust.cannot_grow as u64),
        // gofractally/psitri#52. The segment size, the thresholds and the
        // configured limit (both opened it with the default configuration),
        // and the sync totals, zeroed at open, which neither has added to.
        // (The session rows' words at 200 and 208 are asserted at compile
        // time on each side: session_op_stats.hpp, health.rs.)
        ("segment_bytes", rust.segment_bytes),
        (
            "compact_unpinned_threshold_bytes",
            rust.compact_unpinned_threshold_bytes,
        ),
        (
            "compact_pinned_threshold_bytes",
            rust.compact_pinned_threshold_bytes,
        ),
        ("max_database_size_bytes", rust.max_database_size_bytes),
        ("syncs", rust.syncs),
        ("sync_padding_bytes", rust.sync_padding_bytes),
    ];
    for (name, value) in exact {
        assert_eq!(
            value,
            cpp_of(name),
            "{what}: {name} (Rust, C++)\nRust: {rust:?}\nC++: {cpp:?}"
        );
    }
    // a store that was closed: clean for both (the C++ numbers clean 0)
    assert_eq!(
        rust.prior_shutdown,
        Some(sal::shutdown_record::PriorShutdown::Clean)
    );
    assert_eq!(cpp_of("prior_shutdown"), 0, "{what}");
    // the maps: the same states, and for what holds data the same freed bytes and age
    assert_eq!(rust_map.len(), cpp_map.len(), "{what}");
    for (seg, (r, c)) in rust_map.iter().zip(&cpp_map).enumerate() {
        assert_eq!(
            r.flags & !2,
            c.flags & !2,
            "{what}: the state of segment {seg}"
        );
        if r.flags & FLAG_FREE == 0 {
            assert_eq!(
                (r.freed, r.vage),
                (c.freed, c.vage),
                "{what}: segment {seg}"
            );
        }
    }
    // What each compactor would take: the same rule, each over its own map
    // (which segments are pinned is each implementation's own history: the
    // C++ pins only what it could lock into memory).
    assert_eq!(
        rust.segments_compactable as usize,
        compactable(&cfg, &rust_map),
        "{what}"
    );
    // (the C++ rule is `sal::qualifies` with both configured thresholds)
    let cpp_thresholds = sal::CompactThresholds {
        unpinned_bytes: sal::compact_threshold_bytes(
            cfg.compact_unpinned_unused_threshold_mb as u32,
        ),
        pinned_bytes: sal::compact_threshold_bytes(cfg.compact_pinned_unused_threshold_mb as u32),
        cannot_grow_bytes: 0,
        min_sealed_ms: 0,
    };
    assert_eq!(
        cpp_of("compact_unpinned_threshold_bytes"),
        cpp_thresholds.unpinned_bytes,
        "{what}"
    );
    assert_eq!(
        cpp_of("compact_pinned_threshold_bytes"),
        cpp_thresholds.pinned_bytes,
        "{what}"
    );
    let cpp_rule = cpp_map
        .iter()
        .enumerate()
        .filter(|(seg, s)| sal::qualifies(*seg as u32, s.freed, s.flags, 0, 0, &cpp_thresholds))
        .count();
    assert_eq!(cpp_of("segments_compactable") as usize, cpp_rule, "{what}");
    assert!(rust.segment_count > 0, "{what}");
}

#[test]
fn both_implementations_report_the_same_health_of_a_store() {
    let Some(gen) = generator() else {
        skipped("both_implementations_report_the_same_health_of_a_store");
        return;
    };
    // a store the Rust wrote: values written, half removed, some compacted
    {
        let scratch = Scratch::new("health-interop-rust");
        let dir = scratch.path().join("db");
        let db = open(&dir, false);
        fill(&db, 0, 12_000);
        remove(&db, (0..12_000).filter(|i| i % 3 != 0));
        db.compact_now(24 << 20).unwrap();
        db.close().unwrap();
        compare_health(&gen, &dir, scratch.path(), "a store the Rust wrote");
    }
    // a store the C++ generator wrote (its compactor, its provider, its close)
    {
        let scratch = Scratch::new("health-interop-cpp");
        let dir = scratch.path();
        run_generator(
            &gen,
            &[dir.to_str().unwrap(), "7", "churn"],
            dir,
            "the C++ writes a store",
        );
        cpp_continue(&gen, dir, 71, "the C++ writes more");
        compare_health(&gen, &dir.join("db"), dir, "a store the C++ wrote");
        // and after the Rust has written to it
        let db = open(&dir.join("db"), false);
        fill(&db, 0, 3_000);
        remove(&db, 0..1_500);
        db.close().unwrap();
        compare_health(&gen, &dir.join("db"), dir, "a C++ store the Rust wrote to");
    }
}
