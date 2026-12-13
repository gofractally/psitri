//! The sessions' I/O counters at the level of the engine and its allocator
//! (gofractally/psitri#63): reads that win the read cache's draw are counted
//! as hot or cold by where their object lay, and by segment; sessions are
//! counted by what they are for; and what the sessions allocate is counted,
//! the compactor's apart from the users'.
mod common;
use common::*;
use sal::{ReadCacheSettings, SegmentHealth, SessionIoRow, SessionKind};
use sal_art_ref::{Database, OpenMode, OpenOptions};
use std::path::Path;

/// A store whose reads are sampled for the read cache, with `pinned_mb` MiB
/// of pinned segments (0: nothing is pinned), and no compactor: nothing is
/// promoted, so an object stays in the segment it was written to.
fn open(dir: &Path, pinned_mb: u64) -> Database {
    let cfg = sal::RuntimeConfig {
        enable_read_cache: 1,
        max_pinned_cache_size_mb: pinned_mb,
        ..sal_art_ref::default_config()
    };
    Database::open_with_options(
        dir,
        OpenMode::CreateOrOpen,
        cfg,
        OpenOptions {
            compactor: false,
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
fn fill(db: &Database, keys: u32) {
    let mut ws = db.start_write_session().unwrap();
    let mut i = 0;
    while i < keys {
        let mut tx = ws.start_transaction(0).unwrap();
        for _ in 0..500 {
            tx.upsert(&key(i), &[b'v'; 24]).unwrap();
            i += 1;
        }
        tx.commit().unwrap();
    }
    ws.finish().unwrap();
}
/// `reads` point reads of keys `0..keys` in a scattered order, through a
/// read session of its own.
fn read(db: &Database, keys: u32, reads: u32) {
    let mut rs = db.start_read_session();
    let snapshot = rs.snapshot(0).unwrap();
    let tree = rs.snapshot_tree(&snapshot).unwrap();
    let mut rng = Rng::new(7);
    for _ in 0..reads {
        let i = rng.below(keys as u64) as u32;
        assert!(tree.get(&key(i)).unwrap().is_some());
    }
}
fn segment_reads(db: &Database) -> Vec<f64> {
    let mut reads = vec![0.0; db.health().segment_count as usize];
    db.health_reader().segment_reads(&mut reads);
    reads
}

#[test]
fn a_sampled_read_is_hot_or_cold_by_the_segment_its_object_lay_in() {
    for (what, pinned_mb) in [("nothing pinned", 0u64), ("everything pinned", 8192)] {
        let scratch = Scratch::new(&format!("io-hot-cold-{pinned_mb}"));
        let db = open(&scratch.path().join("db"), pinned_mb);
        // (a writer reads too, on its way to what it changes: with no draw
        // to win while it writes, what is counted below is the reader's)
        db.allocator().set_read_cache_difficulty(u64::MAX);
        fill(&db, 4000);
        let h = db.health();
        assert_eq!(h.io.read_samples, 0, "{what}: no draw was won yet");
        assert_eq!(
            h.segments_pinned != 0,
            pinned_mb != 0,
            "{what}: {} pinned segments",
            h.segments_pinned
        );

        // Every read of an object of one cache line wins the draw, every
        // other one of two lines, and so on: each win stands for as many
        // reads as it takes to win once.
        //
        // (The draws are random, and the session's generator is seeded from
        // the clock: what is asserted of them below is many standard
        // deviations inside what the least favourable tree gives. Each of the
        // 20,000 reads resolves at least its leaf, a page of 16 cache lines:
        // 1,250 wins expected of the leaves alone, give or take 34; and an
        // estimate of 20,000 reads of them, give or take 550.)
        db.allocator().set_read_cache_difficulty(0);
        read(&db, 4000, 20_000);
        let h = db.health();
        let io = h.io;
        assert!(io.read_samples >= 600, "{what}: {io:?}");
        let (reads, bytes, none) = if pinned_mb == 0 {
            (
                io.cold_reads,
                io.cold_read_bytes,
                io.hot_reads + io.hot_read_bytes,
            )
        } else {
            (
                io.hot_reads,
                io.hot_read_bytes,
                io.cold_reads + io.cold_read_bytes,
            )
        };
        assert_eq!(none, 0, "{what}: {io:?}");
        // a read resolves at least a leaf, and fewer than eight objects (a
        // tree of 4,000 keys is not that deep); a win stands for at least one
        // read; an object is at least a grain of 128 bytes, and none that is
        // sampled is larger than the cache takes
        assert!(
            reads >= 15_000 && reads <= 160_000 && reads >= io.read_samples,
            "{what}: {io:?}"
        );
        assert!(
            bytes as f64 >= reads as f64 * 128.0 - 128.0
                && bytes as f64 <= reads as f64 * 4096.0 + 4096.0,
            "{what}: {io:?}"
        );

        // by segment: the same reads, in segments that hold data
        let by_segment = segment_reads(&db);
        let total: f64 = by_segment.iter().sum();
        assert!(
            (total - reads as f64).abs() <= 1.0,
            "{what}: {total} by segment, {reads} counted"
        );
        let mut map = vec![SegmentHealth::default(); by_segment.len()];
        db.health_segments(&mut map);
        for (seg, (reads, meta)) in by_segment.iter().zip(&map).enumerate() {
            if *reads != 0.0 {
                assert_eq!(meta.flags & 16, 0, "{what}: reads in free segment {seg}");
                assert_eq!(meta.flags & 2 != 0, pinned_mb != 0, "{what}: segment {seg}");
            }
        }

        // At harder odds (one draw in 16 for each cache line) fewer reads are
        // sampled, each standing for more, and the estimate comes to the same
        // reads: 200,000 more reads are ten times what was read before.
        //
        // (A leaf wins one draw in 256 here: 781 wins expected of the leaves
        // alone, give or take 28, and their part of the estimate is good to
        // 3.6 %; with the 2.7 % of the count above, the ratio below is good
        // to 4.5 % where the tree is least favourable, and 30 % is asked.)
        db.allocator()
            .set_read_cache_difficulty(u64::MAX - u64::MAX / 16);
        read(&db, 4000, 200_000);
        let after = db.health().io;
        let more_samples = after.read_samples - io.read_samples;
        let more_reads = if pinned_mb == 0 {
            after.cold_reads - io.cold_reads
        } else {
            after.hot_reads - io.hot_reads
        };
        assert!(
            more_samples > 400 && more_samples < 100_000,
            "{what}: {more_samples} samples of 200,000 reads"
        );
        let ratio = more_reads as f64 / (10.0 * reads as f64);
        assert!(
            (0.7..1.3).contains(&ratio),
            "{what}: {more_reads} reads estimated from {more_samples} samples, {reads} counted \
             for a tenth as many"
        );
        db.close().unwrap();
    }
}

#[test]
fn nothing_is_sampled_while_the_read_cache_is_off() {
    let scratch = Scratch::new("io-cache-off");
    let db = open(&scratch.path().join("db"), 0);
    let was = db.read_cache_settings();
    db.set_read_cache_settings(ReadCacheSettings {
        enabled: false,
        ..was
    })
    .unwrap();
    db.allocator().set_read_cache_difficulty(0);
    fill(&db, 1000);
    read(&db, 1000, 5_000);
    let io = db.health().io;
    assert_eq!(
        (io.read_samples, io.hot_reads, io.cold_reads),
        (0, 0, 0),
        "{io:?}"
    );
    assert!(segment_reads(&db).iter().all(|reads| *reads == 0.0));
    db.close().unwrap();
}

fn kinds(db: &Database) -> (u32, u32, u32) {
    let h = db.health();
    assert_eq!(
        h.read_sessions + h.write_sessions + h.background_sessions,
        h.sessions,
        "every session number in use has a kind"
    );
    (h.read_sessions, h.write_sessions, h.background_sessions)
}

#[test]
fn sessions_are_counted_by_what_they_are_for() {
    let scratch = Scratch::new("io-kinds");
    let db = open(&scratch.path().join("db"), 0);
    assert_eq!(kinds(&db), (0, 0, 0));
    let mut ws = db.start_write_session().unwrap();
    assert_eq!(kinds(&db), (0, 1, 0));
    let ws2 = db.start_write_session().unwrap();
    assert_eq!(kinds(&db), (0, 2, 0));
    {
        let mut tx = ws.start_transaction(0).unwrap();
        tx.upsert(b"k", b"v").unwrap();
        tx.commit().unwrap();
    }
    // a read session takes its session number at its first snapshot
    let mut rs = db.start_read_session();
    assert_eq!(kinds(&db), (0, 2, 0));
    let snapshot = rs.snapshot(0).unwrap();
    assert_eq!(kinds(&db), (1, 2, 0));

    let mut rows = [SessionIoRow::default(); 64];
    assert_eq!(db.health_reader().session_io(&mut rows), 64);
    let of = |kind| rows.iter().filter(|row| row.kind == Some(kind)).count();
    assert_eq!(
        (
            of(SessionKind::Read),
            of(SessionKind::Write),
            of(SessionKind::Background)
        ),
        (1, 2, 0)
    );
    assert_eq!(rows.iter().filter(|row| row.kind.is_none()).count(), 61);

    drop(snapshot);
    drop(rs);
    assert_eq!(kinds(&db), (0, 2, 0));
    ws2.finish().unwrap();
    ws.finish().unwrap();
    assert_eq!(kinds(&db), (0, 0, 0));
    db.close().unwrap();

    // With its threads, a store has sessions of its own. (They start while
    // this samples, and a sample's figures are loaded one after another: the
    // kinds are not compared with the count of numbers in use here.)
    let db = Database::open(scratch.path().join("db"), OpenMode::OpenExisting).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let h = db.health();
        assert_eq!((h.read_sessions, h.write_sessions), (0, 0));
        if h.background_sessions != 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no background session"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    db.close().unwrap();
}

#[test]
fn what_the_sessions_allocate_is_counted_and_told_apart() {
    let scratch = Scratch::new("io-allocated");
    let db = open(&scratch.path().join("db"), 0);
    let reader = db.health_reader();
    assert_eq!(db.health().io.allocated_bytes, 0);
    fill(&db, 500);
    let before = db.health().io;
    assert!(before.allocated_bytes > 500 * (12 + 24));

    // 4,000 keys of 12 bytes with values of 24: the objects that hold them,
    // the copies of the nodes above them, a sync header for each commit
    fill(&db, 4000);
    let after = db.health();
    let advance = after.io.allocated_bytes - before.allocated_bytes;
    let user = 4000 * (12 + 24);
    assert!(
        advance > user && advance < 64 * user,
        "{advance} bytes allocated for {user} bytes of keys and values"
    );
    // (this crate's types count no user bytes by themselves: the public
    // interface does)
    assert_eq!(after.io.user_write_bytes, 0);
    // no compactor here: all of it by the writers' sessions
    assert_eq!(after.io.background_allocated_bytes, 0);
    // every byte allocated was synced when its session ended: the store's
    // own count of the bytes its syncs closed (which rounds each closed
    // segment up to its end) is not below
    assert!(
        after.bytes_written >= after.io.allocated_bytes,
        "{} synced, {} allocated",
        after.bytes_written,
        after.io.allocated_bytes
    );
    // nothing is written: nothing moves
    read(&db, 4000, 1000);
    assert_eq!(db.health().io.allocated_bytes, after.io.allocated_bytes);

    // what the compactor copies is a background session's
    let stats = db.compact_now(0).unwrap();
    assert!(stats.bytes_moved > 0, "{stats:?}");
    let compacted = db.health().io;
    assert!(compacted.background_allocated_bytes >= stats.bytes_moved);
    assert_eq!(
        compacted.allocated_bytes - compacted.background_allocated_bytes,
        after.io.allocated_bytes
    );

    // the handle outlives the store, and the sessions' counters with it
    drop(db);
    let mut rows = [SessionIoRow::default(); 64];
    assert_eq!(reader.session_io(&mut rows), 64);
    let by_rows: u64 = rows.iter().map(|row| row.counts.allocated_bytes).sum();
    assert_eq!(by_rows, compacted.allocated_bytes);
}
