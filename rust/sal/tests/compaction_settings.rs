//! gofractally/psitri#52: the compaction thresholds as a run-time setting, the
//! one function that decides whether a segment qualifies (`sal::qualifies`),
//! what this port prepares ahead for its write sessions (nothing), and the
//! health figures added with them (segment size, thresholds, address space
//! asked and granted, bytes the compactor copied, syncs and their padding).
//!
//! The C++ has the same cases, but those of the wait since sealing, which
//! is this port's so far: `libraries/sal/test/compaction_settings_tests.cpp`.
use sal::{
    compact_threshold_bytes, qualifies, testing_fail_flush, Allocator, AllocatorSession,
    CompactThresholds, DestroyContext, FlushCall, HeaderType, Object, ObjectTypeOps, OpenMode,
    PtrAddress, RecoveryContext, Result, RuntimeConfig, SegmentHealth, StoreHealth, SyncType,
    GIVES_A_SEGMENT_BACK, MAX_COMPACT_THRESHOLD_MB, SEGMENT_SIZE, WHOLLY_FREED_BYTES,
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MIB: u64 = 1024 * 1024;
const READ_ONLY: u32 = 1;
const PINNED: u32 = 2;
const ACTIVE: u32 = 4;
const PENDING: u32 = 8;
const FREE: u32 = 16;
const QUEUED: u32 = 32;

struct Plain;
impl ObjectTypeOps for Plain {
    fn destroy(&self, _: Object<'_>, _: &mut DestroyContext<'_>) -> Result<()> {
        Ok(())
    }
    fn registered_types(&self) -> u128 {
        1 << 5
    }
    fn recovery_walk(&self, _: Object<'_>, _: &mut RecoveryContext<'_>) -> Result<()> {
        Ok(())
    }
}

struct Scratch(PathBuf);
impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "sal-compaction-settings-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        Scratch(dir)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// No pinned cache: nothing is pinned, and the unpinned threshold is the one
/// every segment goes by.
fn config(unpinned_mb: u8, pinned_mb: u8) -> RuntimeConfig {
    RuntimeConfig {
        max_pinned_cache_size_mb: 0,
        enable_read_cache: 0,
        compact_unpinned_unused_threshold_mb: unpinned_mb,
        compact_pinned_unused_threshold_mb: pinned_mb,
        ..RuntimeConfig::default()
    }
}
fn open(dir: &Scratch, cfg: RuntimeConfig, mode: OpenMode) -> Arc<Allocator> {
    Arc::new(Allocator::open_read_write(&dir.0, cfg, mode, Box::new(Plain)).unwrap())
}
fn close(alloc: Arc<Allocator>) {
    Arc::try_unwrap(alloc)
        .ok()
        .expect("the only owner")
        .close()
        .unwrap();
}
fn eventually(mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(60);
    while !done() {
        if Instant::now() > end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}
fn segments(a: &Allocator) -> Vec<SegmentHealth> {
    let mut out = vec![SegmentHealth::default(); a.health().segment_count as usize];
    let n = a.health_segments(&mut out);
    out.truncate(n);
    out
}
/// The figures through the passive reader are the figures (what moves between
/// two samples left out: the heartbeat).
fn through_reader(a: &Allocator) -> StoreHealth {
    let mut direct = a.health();
    let mut passive = a.health_reader().sample().expect("the store is open");
    for h in [&mut direct, &mut passive] {
        h.compactor_last_alive_ms = 0;
        h.compactor_heartbeat_age_ms = 0;
    }
    assert_eq!(
        (
            direct.segment_bytes,
            direct.compact_unpinned_threshold_bytes,
            direct.compact_pinned_threshold_bytes,
            direct.address_space_asked_bytes,
            direct.address_space_granted_bytes,
        ),
        (
            passive.segment_bytes,
            passive.compact_unpinned_threshold_bytes,
            passive.compact_pinned_threshold_bytes,
            passive.address_space_asked_bytes,
            passive.address_space_granted_bytes,
        )
    );
    passive
}
fn segment_of(a: &Allocator, ses: &AllocatorSession<'_>, address: PtrAddress) -> u32 {
    let at = ses.resolve(address).unwrap().bytes().as_ptr() as usize;
    ((at - a.testing_segment_mapping().0 as usize) / SEGMENT_SIZE as usize) as u32
}
/// Where the object ends in its segment: the allocation position after it.
fn end_in_segment(a: &Allocator, ses: &AllocatorSession<'_>, address: PtrAddress) -> u32 {
    let bytes = ses.resolve(address).unwrap().bytes();
    ((bytes.as_ptr() as usize - a.testing_segment_mapping().0 as usize) % SEGMENT_SIZE as usize
        + bytes.len()) as u32
}

const OBJECT_BYTES: u32 = 64 * 1024;
const TYPE: HeaderType = HeaderType(5);
struct Filled {
    by_segment: BTreeMap<u32, Vec<PtrAddress>>,
    active: u32,
}
/// Fills `whole` segments with objects of 64 KiB and starts one more (which
/// stays the session's active one).
fn fill(a: &Allocator, ses: &mut AllocatorSession<'_>, whole: usize) -> Filled {
    fill_paced(a, ses, whole, Duration::ZERO)
}
/// [`fill`], with a pause behind the first object of each segment: a segment's
/// virtual age is the average of the times its objects were allocated at, in
/// milliseconds, so a pause of a few of them gives each segment an age above
/// the one filled before it.
fn fill_paced(
    a: &Allocator,
    ses: &mut AllocatorSession<'_>,
    whole: usize,
    pause: Duration,
) -> Filled {
    let mut by_segment: BTreeMap<u32, Vec<PtrAddress>> = BTreeMap::new();
    let mut last = u32::MAX;
    let active = loop {
        let address = ses
            .alloc(TYPE, OBJECT_BYTES as usize, &[], |_, _| {})
            .unwrap();
        let seg = segment_of(a, ses, address);
        by_segment.entry(seg).or_default().push(address);
        if seg != last && by_segment.len() == whole + 1 {
            break seg;
        }
        if seg != last && !pause.is_zero() {
            std::thread::sleep(pause);
        }
        last = seg;
    };
    ses.sync(SyncType::None, &[]).unwrap();
    Filled { by_segment, active }
}
/// Releases objects of `seg` until its freed count is the largest it can be
/// below `below` bytes; with `one_more`, one object further (at or over it).
fn free_to_just_under(
    a: &Allocator,
    ses: &mut AllocatorSession<'_>,
    f: &mut Filled,
    seg: u32,
    below: u64,
    one_more: bool,
) -> u32 {
    let base = segments(a)[seg as usize].freed as u64;
    assert!(base < below);
    let count = (below - 1 - base) / OBJECT_BYTES as u64 + one_more as u64;
    let objects = f.by_segment.get_mut(&seg).unwrap();
    assert!((count as usize) < objects.len());
    for _ in 0..count {
        ses.release(objects.pop().unwrap()).unwrap();
    }
    let want = (base + count * OBJECT_BYTES as u64) as u32;
    assert_eq!(segments(a)[seg as usize].freed, want);
    want
}
fn none_moved(a: &Allocator, ses: &AllocatorSession<'_>, f: &Filled, seg: u32) -> bool {
    f.by_segment[&seg]
        .iter()
        .all(|&o| segment_of(a, ses, o) == seg)
}
fn all_moved(a: &Allocator, ses: &AllocatorSession<'_>, f: &Filled, seg: u32) -> bool {
    f.by_segment[&seg]
        .iter()
        .all(|&o| segment_of(a, ses, o) != seg)
}
fn count_qualifying(a: &Allocator) -> u32 {
    let t = a.compact_thresholds_now();
    let now = sal::current_time_msec();
    segments(a)
        .iter()
        .enumerate()
        .filter(|(i, s)| {
            let sealed = a.segment_sealed_ms(*i as u32);
            qualifies(*i as u32, s.freed, s.flags, sealed, now, &t)
        })
        .count() as u32
}

/// The same table as `libraries/sal/test/compaction_settings_tests.cpp`
/// ("qualifies: the cases").
#[test]
fn qualifies_cases() {
    let t = CompactThresholds {
        unpinned_bytes: 16 * MIB,
        pinned_bytes: 4 * MIB,
        cannot_grow_bytes: 0,
        min_sealed_ms: 0,
    };
    let seg_bytes = SEGMENT_SIZE as u32;
    let m16 = (16 * MIB) as u32;
    let m4 = (4 * MIB) as u32;
    let table: &[(u32, u32, bool)] = &[
        // read-only, not pinned: the unpinned threshold
        (m16, READ_ONLY, true),      // exactly at the threshold
        (m16 - 1, READ_ONLY, false), // one byte under
        (m16 + 1, READ_ONLY, true),
        (m4, READ_ONLY, false), // the pinned threshold is not its
        (0, READ_ONLY, false),
        (seg_bytes, READ_ONLY, true),
        // read-only and pinned: the pinned threshold
        (m4, READ_ONLY | PINNED, true),
        (m4 - 1, READ_ONLY | PINNED, false),
        (m16, READ_ONLY | PINNED, true),
        // states that are not the compactor's, however much is freed
        (seg_bytes, ACTIVE, false),
        (seg_bytes, ACTIVE | PINNED, false),
        (seg_bytes, READ_ONLY | PENDING, false), // compacted, waiting for readers
        (seg_bytes, READ_ONLY | PENDING | PINNED, false),
        (seg_bytes, FREE, false),
        (seg_bytes, QUEUED, false),
        (seg_bytes, QUEUED | PINNED, false),
        (seg_bytes, READ_ONLY | ACTIVE, false),
        (seg_bytes, 0, false), // never used
        (seg_bytes, PINNED, false),
    ];
    for &(freed, flags, expect) in table {
        assert_eq!(
            qualifies(7, freed, flags, 1000, 1234, &t),
            expect,
            "freed {freed} flags {flags}"
        );
        // with no wait since sealing set, neither the segment's number nor
        // the times decide
        assert_eq!(
            qualifies(0, freed, flags, 0, 0, &t),
            expect,
            "freed {freed} flags {flags}"
        );
        assert_eq!(
            qualifies(0, freed, flags, 1234, 1234, &t),
            expect,
            "freed {freed} flags {flags}"
        );
    }
    // a threshold of 0: everything the compactor may take
    let zero = CompactThresholds::default();
    assert!(qualifies(1, 0, READ_ONLY, 0, 0, &zero));
    assert!(qualifies(1, 0, READ_ONLY | PINNED, 0, 0, &zero));
    assert!(!qualifies(1, 0, ACTIVE, 0, 0, &zero));
    // the largest threshold: only a segment with nothing live
    let whole = compact_threshold_bytes(MAX_COMPACT_THRESHOLD_MB);
    let most = CompactThresholds {
        unpinned_bytes: whole,
        pinned_bytes: whole,
        cannot_grow_bytes: 0,
        min_sealed_ms: 0,
    };
    assert_eq!(whole, SEGMENT_SIZE - 64);
    assert_eq!(whole, WHOLLY_FREED_BYTES);
    assert!(qualifies(1, whole as u32, READ_ONLY, 0, 0, &most));
    assert!(!qualifies(1, whole as u32 - 128, READ_ONLY, 0, 0, &most));
    assert!(qualifies(1, whole as u32, READ_ONLY | PINNED, 0, 0, &most));
    // A store that cannot grow: from 64 KiB of freed space on, whatever the
    // kind; the state word decides as before.
    let full = CompactThresholds {
        cannot_grow_bytes: sal::DEADEST_MIN_FREED_BYTES,
        ..t
    };
    assert_eq!(sal::DEADEST_MIN_FREED_BYTES, 64 * 1024);
    assert!(qualifies(1, 64 * 1024, READ_ONLY, 0, 0, &full));
    assert!(!qualifies(1, 64 * 1024 - 1, READ_ONLY, 0, 0, &full));
    assert!(qualifies(1, 64 * 1024, READ_ONLY | PINNED, 0, 0, &full));
    assert!(!qualifies(1, seg_bytes, ACTIVE, 0, 0, &full));
    assert!(!qualifies(1, seg_bytes, READ_ONLY | PENDING, 0, 0, &full));
    assert!(!qualifies(1, 64 * 1024, READ_ONLY, 0, 0, &t)); // can grow
                                                            // what each pass goes by
    assert_eq!(full.for_threshold_pass(), t);
    let deadest = CompactThresholds::for_deadest_pass();
    assert!(qualifies(1, 64 * 1024, READ_ONLY, 0, 0, &deadest));
    assert!(!qualifies(1, 64 * 1024 - 1, READ_ONLY, 0, 0, &deadest));
    assert!(!qualifies(1, seg_bytes, QUEUED, 0, 0, &deadest));

    // gofractally/psitri#63: a wait since sealing. Over the threshold of its
    // kind AND sealed for that long.
    let wait = CompactThresholds {
        min_sealed_ms: 30_000,
        ..t
    };
    let now = 1_000_000;
    for (flags, freed) in [(READ_ONLY, m16), (READ_ONLY | PINNED, m4)] {
        assert!(!qualifies(1, freed, flags, now, now, &wait)); // sealed this moment
        assert!(!qualifies(1, freed, flags, now - 29_999, now, &wait));
        assert!(qualifies(1, freed, flags, now - 30_000, now, &wait)); // exactly that long
        assert!(qualifies(1, freed, flags, now - 30_001, now, &wait));
        assert!(qualifies(1, freed, flags, 1, now, &wait));
        // however dead: the wait is not a second threshold
        assert!(!qualifies(1, seg_bytes, flags, now - 29_999, now, &wait));
        // the wait does not make a segment qualify that is under its threshold
        assert!(!qualifies(1, freed - 1, flags, now - 30_000, now, &wait));
        // a time that is not known, and one after now (sealed before the
        // machine was last started): long ago, the segment waits for nothing
        assert!(qualifies(
            1,
            freed,
            flags,
            sal::SEALED_NOT_KNOWN,
            now,
            &wait
        ));
        assert!(qualifies(1, freed, flags, now + 1, now, &wait));
        assert!(qualifies(1, freed, flags, u64::MAX, now, &wait));
        // (and in the first 30 s after the machine's start nothing known waits longer)
        assert!(!qualifies(1, freed, flags, 5, 29_000, &wait));
        assert!(qualifies(1, freed, flags, 5, 30_005, &wait));
    }
    // the state word decides as before
    assert!(!qualifies(1, seg_bytes, ACTIVE, 1, now, &wait));
    assert!(!qualifies(1, seg_bytes, READ_ONLY | PENDING, 1, now, &wait));
    // a store that cannot grow does not wait
    let full_wait = CompactThresholds {
        cannot_grow_bytes: sal::DEADEST_MIN_FREED_BYTES,
        ..wait
    };
    assert!(qualifies(1, 64 * 1024, READ_ONLY, now, now, &full_wait));
    assert!(qualifies(1, m16, READ_ONLY, now, now, &full_wait));
    assert!(!qualifies(
        1,
        64 * 1024 - 1,
        READ_ONLY,
        now,
        now,
        &full_wait
    ));
    // what each pass goes by: the threshold pass waits, the deadest pass does not
    assert_eq!(full_wait.for_threshold_pass(), wait);
    assert_eq!(CompactThresholds::for_deadest_pass().min_sealed_ms, 0);
    assert_eq!(sal::SEALED_NOT_KNOWN, 0);
    // MiB to bytes
    assert_eq!(compact_threshold_bytes(0), 0);
    assert_eq!(compact_threshold_bytes(16), 16 * MIB);
    assert_eq!(compact_threshold_bytes(31), 31 * MIB);
    assert_eq!(MAX_COMPACT_THRESHOLD_MB as u64, SEGMENT_SIZE / MIB);
    // above the range (only a configuration given at open can hold it): never reached
    assert_eq!(compact_threshold_bytes(255), 255 * MIB);
}

#[test]
fn thresholds_defaults_range_and_what_health_reports() {
    let dir = Scratch::new("range");
    {
        let a = open(&dir, RuntimeConfig::default(), OpenMode::CreateNew);
        // the defaults are what they were
        assert_eq!(a.compact_thresholds(), (16, 4));
        let h = through_reader(&a);
        assert_eq!(h.segment_bytes, SEGMENT_SIZE);
        assert_eq!(h.compact_unpinned_threshold_bytes, 16 * MIB);
        assert_eq!(h.compact_pinned_threshold_bytes, 4 * MIB);

        // out of range: refused, nothing changed (neither value)
        assert!(a
            .set_compact_thresholds(MAX_COMPACT_THRESHOLD_MB + 1, 2)
            .is_err());
        assert!(a
            .set_compact_thresholds(2, MAX_COMPACT_THRESHOLD_MB + 1)
            .is_err());
        assert!(a.set_compact_thresholds(u32::MAX, u32::MAX).is_err());
        assert!(a.set_compact_thresholds(256, 0).is_err()); // (not 0 mod 256)
        assert_eq!(a.compact_thresholds(), (16, 4));

        // the ends of the range
        a.set_compact_thresholds(0, MAX_COMPACT_THRESHOLD_MB)
            .unwrap();
        assert_eq!(a.compact_thresholds(), (0, 32));
        let h = through_reader(&a);
        assert_eq!(h.compact_unpinned_threshold_bytes, 0);
        assert_eq!(h.compact_pinned_threshold_bytes, SEGMENT_SIZE - 64);
        assert_eq!(a.config().compact_unpinned_unused_threshold_mb, 0);
        assert_eq!(a.config().compact_pinned_unused_threshold_mb, 32);

        a.set_compact_thresholds(9, 3).unwrap();
        let h = through_reader(&a);
        assert_eq!(h.compact_unpinned_threshold_bytes, 9 * MIB);
        assert_eq!(h.compact_pinned_threshold_bytes, 3 * MIB);
        close(a);
    }
    {
        // the setting is the opener's: a reopen has what its configuration says
        let a = open(&dir, RuntimeConfig::default(), OpenMode::OpenExisting);
        assert_eq!(a.compact_thresholds(), (16, 4));
        close(a);
    }
}

#[test]
fn thresholds_set_at_run_time_decide_what_the_compactor_takes() {
    let dir = Scratch::new("thresholds");
    // Opened at the largest threshold: nothing is taken unless it is wholly freed.
    let a = open(&dir, config(32, 32), OpenMode::CreateNew);
    let mut bg = Allocator::start_background_threads(&a).unwrap();
    let mut ses = AllocatorSession::new(&a).unwrap();

    const UNDER: usize = 5;
    const OVER: usize = 5;
    let mut f = fill(&a, &mut ses, UNDER + OVER);
    let whole: Vec<u32> = f
        .by_segment
        .keys()
        .copied()
        .filter(|&s| s != f.active)
        .collect();
    let (under, over) = whole.split_at(UNDER);
    assert_eq!(over.len(), OVER);
    for &seg in &whole {
        assert_eq!(segments(&a)[seg as usize].flags & !PINNED, READ_ONLY);
    }

    // Freed to just under 8 MiB (under) and to just over it (over): one object apart.
    let t = 8 * MIB;
    let mut freed = BTreeMap::new();
    for &seg in under {
        let now = free_to_just_under(&a, &mut ses, &mut f, seg, t, false) as u64;
        assert!(now < t && now + OBJECT_BYTES as u64 >= t);
        freed.insert(seg, now as u32);
    }
    for &seg in over {
        let now = free_to_just_under(&a, &mut ses, &mut f, seg, t, true) as u64;
        assert!(now >= t && now < t + OBJECT_BYTES as u64);
        freed.insert(seg, now as u32);
    }
    ses.sync(SyncType::None, &[]).unwrap();

    // At 32 the running compactor takes none of them, pass after pass.
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(through_reader(&a).segments_compactable, 0);
    assert_eq!(through_reader(&a).compactor_bytes_copied, 0);
    for &seg in f.by_segment.keys() {
        assert!(none_moved(&a, &ses, &f, seg));
    }

    // What health counts as compactable is what qualifies for the pass: with the
    // compactor stopped, at each threshold, the count is the one
    // `sal::qualifies` gives for the segments as they are, and at 8 MiB it is
    // the segments freed to just over it.
    assert!(bg.stop());
    for mb in [0u32, 1, 7, 8, 9, 16, 31, 32] {
        a.set_compact_thresholds(mb, mb).unwrap();
        let h = through_reader(&a);
        assert_eq!(h.segments_compactable, count_qualifying(&a), "{mb} MiB");
        match mb {
            0 => assert_eq!(h.segments_compactable, h.segments_read_only),
            7 => assert_eq!(h.segments_compactable as usize, UNDER + OVER),
            8 => assert_eq!(h.segments_compactable as usize, OVER),
            _ if mb >= 9 => assert_eq!(h.segments_compactable, 0, "{mb} MiB"),
            _ => {}
        }
    }
    a.set_compact_thresholds(8, 8).unwrap();
    let written_before = a.health().bytes_written;
    let live_in = |f: &Filled, segs: &[u32]| -> u64 {
        segs.iter()
            .map(|s| f.by_segment[s].len() as u64 * OBJECT_BYTES as u64)
            .sum()
    };
    let live_in_over = live_in(&f, over);
    let mut bg = Allocator::start_background_threads(&a).unwrap();

    // 8 MiB: the segments just over it are compacted, those just under are not.
    assert!(eventually(|| over
        .iter()
        .all(|&s| all_moved(&a, &ses, &f, s))));
    std::thread::sleep(Duration::from_millis(100));
    for &seg in under {
        assert!(none_moved(&a, &ses, &f, seg), "segment {seg}");
        assert_eq!(segments(&a)[seg as usize].freed, freed[&seg]);
        assert_eq!(segments(&a)[seg as usize].flags & !PINNED, READ_ONLY);
    }
    assert!(none_moved(&a, &ses, &f, f.active));
    // what the compactor copied is what was live in the segments it took
    let h = through_reader(&a);
    assert_eq!(h.compactor_bytes_copied, live_in_over);
    // ... and the store's bytes written count the compactor's writes too (its
    // session is one of the 64 summed; the writer wrote nothing meanwhile)
    assert!(eventually(
        || a.health().bytes_written - written_before >= live_in_over
    ));
    println!(
        "[settings] compactor copied {} bytes; bytes_written rose by {}",
        h.compactor_bytes_copied,
        a.health().bytes_written - written_before
    );

    // Lowered while the compactor runs: in force at its next pass.
    a.set_compact_thresholds(7, 7).unwrap();
    assert!(eventually(|| under
        .iter()
        .all(|&s| all_moved(&a, &ses, &f, s))));
    assert!(none_moved(&a, &ses, &f, f.active));
    // (the compactor counts an object's bytes a moment after it has moved it)
    assert!(eventually(
        || a.health().compactor_bytes_copied >= live_in_over + live_in(&f, under)
    ));
    assert_eq!(
        through_reader(&a).compactor_bytes_copied,
        live_in_over + live_in(&f, under)
    );
    // this port prepares no segment ahead
    assert_eq!(a.health().segments_queued, 0);

    assert!(bg.stop());
    ses.finish().unwrap();
    close(a);
}

#[test]
fn the_largest_threshold_takes_only_a_segment_that_is_wholly_freed() {
    let dir = Scratch::new("whole");
    let a = open(&dir, config(32, 32), OpenMode::CreateNew);
    let mut ses = AllocatorSession::new(&a).unwrap();
    let mut f = fill(&a, &mut ses, 4);
    let segs: Vec<u32> = f
        .by_segment
        .keys()
        .copied()
        .filter(|&s| s != f.active)
        .collect();
    assert_eq!(segs.len(), 4);
    // two wholly freed, one with a single object left, one untouched
    for (i, seg) in segs.iter().take(3).enumerate() {
        let objects = f.by_segment.get_mut(seg).unwrap();
        while objects.len() > (i == 2) as usize {
            ses.release(objects.pop().unwrap()).unwrap();
        }
    }
    let whole = (SEGMENT_SIZE - 64) as u32;
    let s = segments(&a);
    assert_eq!(s[segs[0] as usize].freed, whole);
    assert_eq!(s[segs[1] as usize].freed, whole);
    assert_eq!(s[segs[2] as usize].freed, whole - OBJECT_BYTES);
    let h = through_reader(&a);
    assert_eq!(h.compact_unpinned_threshold_bytes, whole as u64);
    assert_eq!(h.segments_compactable, 2);
    assert_eq!(count_qualifying(&a), 2);

    let mut bg = Allocator::start_background_threads(&a).unwrap();
    // the two with nothing live come back (their state is no longer read-only alone)
    assert!(eventually(|| {
        let s = segments(&a);
        s[segs[0] as usize].flags & !PINNED != READ_ONLY
            && s[segs[1] as usize].flags & !PINNED != READ_ONLY
    }));
    std::thread::sleep(Duration::from_millis(100));
    // one object alive keeps a segment, at the largest threshold
    assert!(none_moved(&a, &ses, &f, segs[2]));
    assert!(none_moved(&a, &ses, &f, segs[3]));
    assert_eq!(segments(&a)[segs[2] as usize].flags & !PINNED, READ_ONLY);
    assert_eq!(a.health().compactor_bytes_copied, 0); // nothing was live in what it took

    // 0: every segment the compactor may take qualifies
    assert!(bg.stop());
    a.set_compact_thresholds(0, 0).unwrap();
    let h = through_reader(&a);
    assert_eq!(h.segments_compactable, h.segments_read_only);
    assert!(h.segments_compactable >= 2);

    ses.finish().unwrap();
    close(a);
}

/// gofractally/psitri#67: one segment with nothing live in it passes the gate
/// of a pass by itself. It holds what a segment gives back, which is the
/// segment less its footer and not the segment size: compared with the
/// segment size it waited until a second segment of its kind qualified.
#[test]
fn a_wholly_freed_segment_comes_back_though_no_other_segment_qualifies() {
    assert_eq!(GIVES_A_SEGMENT_BACK, WHOLLY_FREED_BYTES);
    assert_eq!(GIVES_A_SEGMENT_BACK, SEGMENT_SIZE - 64);
    let dir = Scratch::new("whole-alone");
    let a = open(&dir, config(32, 32), OpenMode::CreateNew);
    let mut ses = AllocatorSession::new(&a).unwrap();
    let mut f = fill(&a, &mut ses, 3);
    let segs: Vec<u32> = f
        .by_segment
        .keys()
        .copied()
        .filter(|&s| s != f.active)
        .collect();
    assert_eq!(segs.len(), 3);
    // one wholly freed, one with a single object left, one untouched
    for (i, seg) in segs.iter().take(2).enumerate() {
        let objects = f.by_segment.get_mut(seg).unwrap();
        while objects.len() > i {
            ses.release(objects.pop().unwrap()).unwrap();
        }
    }
    ses.sync(SyncType::None, &[]).unwrap();
    let s = segments(&a);
    assert_eq!(s[segs[0] as usize].freed as u64, WHOLLY_FREED_BYTES);
    assert_eq!(
        s[segs[1] as usize].freed as u64,
        WHOLLY_FREED_BYTES - OBJECT_BYTES as u64
    );
    assert_eq!(through_reader(&a).segments_compactable, 1);
    assert_eq!(count_qualifying(&a), 1);

    let mut bg = Allocator::start_background_threads(&a).unwrap();
    // it comes back (its state is no longer read-only alone)
    assert!(
        eventually(|| segments(&a)[segs[0] as usize].flags & !PINNED != READ_ONLY),
        "the one wholly freed segment was left: {:?}",
        segments(&a)[segs[0] as usize]
    );
    // and all the way: recycled (free, or handed out again), not left waiting.
    // (What the compactor took waits for the read locks that were held then,
    // and this session has held its own since it first read: given back.)
    ses.release_read_lock();
    assert!(
        eventually(|| segments(&a)[segs[0] as usize].flags & (READ_ONLY | PENDING) == 0),
        "the wholly freed segment was taken and not recycled: {:?}",
        segments(&a)[segs[0] as usize]
    );
    assert!(bg.stop());
    assert!(none_moved(&a, &ses, &f, segs[1]));
    assert!(none_moved(&a, &ses, &f, segs[2]));
    assert_eq!(a.health().compactor_bytes_copied, 0); // nothing was live in it

    ses.finish().unwrap();
    close(a);
}

/// gofractally/psitri#64: once a flush of the store has failed, a segment the
/// compactor emptied is not given out again. What the device holds is unknown
/// from then on and may still name what is in it. (Without the failure it
/// comes back as soon as no read lock of that time is held, and the next
/// writer that needs a segment takes it: the case above.)
#[test]
fn a_segment_the_compactor_emptied_is_not_given_out_once_a_flush_has_failed() {
    let dir = Scratch::new("whole-flush-failed");
    let a = open(&dir, config(32, 32), OpenMode::CreateNew);
    let mut ses = AllocatorSession::new(&a).unwrap();
    let mut f = fill(&a, &mut ses, 2);
    let emptied = *f.by_segment.keys().find(|&&s| s != f.active).unwrap();
    for object in f.by_segment.get_mut(&emptied).unwrap().drain(..) {
        ses.release(object).unwrap();
    }
    ses.sync(SyncType::None, &[]).unwrap();
    assert_eq!(
        segments(&a)[emptied as usize].freed as u64,
        WHOLLY_FREED_BYTES
    );
    let mut bg = Allocator::start_background_threads(&a).unwrap();
    // The compactor takes it; it waits for the read lock this session holds.
    assert!(
        eventually(|| segments(&a)[emptied as usize].flags & !PINNED == READ_ONLY | PENDING),
        "the wholly freed segment was not taken: {:?}",
        segments(&a)[emptied as usize]
    );

    // a flush of the store fails
    ses.alloc(TYPE, OBJECT_BYTES as usize, &[], |_, _| {})
        .unwrap();
    testing_fail_flush(FlushCall::Msync, 0, 5);
    assert!(ses
        .sync(SyncType::MsyncSync, &[])
        .unwrap_err()
        .is_flush_failure());

    // No read lock of that time is held any more, and a writer needs a
    // segment: the emptied one, the lowest free, is what it would be given.
    ses.release_read_lock();
    let mut writer = AllocatorSession::new(&a).unwrap();
    let mut taken = Vec::new();
    while taken.len() < 2 {
        let address = writer
            .alloc(TYPE, OBJECT_BYTES as usize, &[], |_, _| {})
            .unwrap();
        let seg = segment_of(&a, &writer, address);
        if !taken.contains(&seg) {
            taken.push(seg);
        }
    }
    assert!(
        !taken.contains(&emptied),
        "a segment given up before the flush failure was written again: {taken:?}"
    );
    assert_eq!(
        segments(&a)[emptied as usize].flags & !PINNED,
        READ_ONLY | PENDING,
        "{:?}",
        segments(&a)[emptied as usize]
    );
    assert!(bg.stop());
    let _ = writer.finish();
    let _ = ses.finish();
}

/// The same on a store that cannot grow, for the pass that takes the deadest
/// segments whatever the thresholds are: its gate is the same one. The
/// thresholds are above their range here (33 MiB, which a configuration given
/// at open can hold): by them nothing qualifies, so the threshold passes,
/// which would take the segment first, take nothing.
#[test]
fn on_a_store_that_cannot_grow_a_wholly_freed_segment_comes_back_by_itself() {
    let dir = Scratch::new("whole-alone-full");
    let size;
    let emptied;
    {
        // Three whole segments and the writer's; the first emptied.
        let a = open(&dir, config(32, 32), OpenMode::CreateNew);
        let mut ses = AllocatorSession::new(&a).unwrap();
        let mut f = fill(&a, &mut ses, 3);
        emptied = *f.by_segment.keys().find(|&&s| s != f.active).unwrap();
        // The writer's own segment is filled as the others are: left with
        // one object in it, the rest of it would count as freed once the
        // close has sealed it, and it would qualify beside the emptied one.
        let full = f.by_segment[&emptied].len();
        while f.by_segment[&f.active].len() < full {
            let address = ses
                .alloc(TYPE, OBJECT_BYTES as usize, &[], |_, _| {})
                .unwrap();
            assert_eq!(segment_of(&a, &ses, address), f.active);
            f.by_segment.get_mut(&f.active).unwrap().push(address);
        }
        for o in std::mem::take(f.by_segment.get_mut(&emptied).unwrap()) {
            ses.release(o).unwrap();
        }
        ses.sync(SyncType::None, &[]).unwrap();
        assert_eq!(
            segments(&a)[emptied as usize].freed as u64,
            WHOLLY_FREED_BYTES
        );
        size = a.health().store_bytes;
        ses.finish().unwrap();
        close(a);
    }
    // Opened again with the size it has as its limit: it cannot grow.
    let cfg = RuntimeConfig {
        max_database_size: size as i64,
        ..config(33, 33)
    };
    let a = open(&dir, cfg, OpenMode::OpenExisting);
    assert_eq!(a.storage().room_segments, 0);
    let s = segments(&a);
    assert_eq!(s[emptied as usize].freed as u64, WHOLLY_FREED_BYTES);
    assert_eq!(s[emptied as usize].flags & !PINNED, READ_ONLY);
    // the emptied segment is the only one the compactor may take that
    // qualifies (what the others have freed is the end no object fitted in:
    // under the 64 KiB a full store asks for), and by the thresholds not
    // even it does
    let t = a.compact_thresholds_now();
    assert_eq!(t.unpinned_bytes, 33 * MIB);
    assert_eq!(count_qualifying(&a), 1, "{s:?}");
    assert_eq!(through_reader(&a).segments_compactable, 1);
    let by_threshold = t.for_threshold_pass();
    assert!(!qualifies(
        emptied,
        s[emptied as usize].freed,
        s[emptied as usize].flags,
        0,
        0,
        &by_threshold
    ));

    let free_before = a.health().segments_free;
    let mut bg = Allocator::start_background_threads(&a).unwrap();
    assert!(
        eventually(|| segments(&a)[emptied as usize].flags & !PINNED != READ_ONLY),
        "the one wholly freed segment was left: {:?}",
        segments(&a)[emptied as usize]
    );
    assert!(eventually(|| a.health().segments_free > free_before));
    assert!(bg.stop());
    assert_eq!(a.health().compactor_bytes_copied, 0);
    assert_eq!(a.health().store_bytes, size);
    close(a);
}

/// The unpinned threshold pass's lists over the segments as they are, as the
/// pass makes them: scanned by number, of the segments that qualify the 8
/// youngest (by virtual age; of two of one age the one scanned first) and the
/// 8 deadest (by freed space; of two equally dead the one scanned first).
/// For a store with no wait since sealing set: the scan asks for none.
struct Scan {
    /// The freed space of every segment that was in the list of the youngest
    /// at some point of the scan (what the gate summed before psitri#66).
    entered: u64,
    /// The youngest, by number, and the freed space they hold between them.
    youngest: Vec<u32>,
    youngest_hold: u64,
    /// The deadest, the deadest first, and what they hold.
    deadest: Vec<u32>,
    deadest_hold: u64,
}
fn threshold_scan(a: &Allocator) -> Scan {
    const N: usize = 8;
    let t = a.compact_thresholds_now().for_threshold_pass();
    let mut youngest: Vec<(u32, u64, u64)> = Vec::new(); // (segment, age, freed)
    let mut deadest: Vec<(u32, u64)> = Vec::new(); // (segment, freed)
    let mut entered = 0u64;
    for (seg, s) in segments(a).iter().enumerate() {
        if s.flags & PINNED != 0 || !qualifies(seg as u32, s.freed, s.flags, 0, 0, &t) {
            continue;
        }
        let freed = s.freed as u64;
        if youngest.len() < N || s.vage > youngest[youngest.len() - 1].1 {
            let at = youngest.partition_point(|&(_, v, _)| v >= s.vage);
            youngest.insert(at, (seg as u32, s.vage, freed));
            youngest.truncate(N);
            entered += freed;
        }
        if deadest.len() < N || freed > deadest[deadest.len() - 1].1 {
            let at = deadest.partition_point(|&(_, f)| f >= freed);
            deadest.insert(at, (seg as u32, freed));
            deadest.truncate(N);
        }
    }
    let mut by_number: Vec<u32> = youngest.iter().map(|&(seg, _, _)| seg).collect();
    by_number.sort_unstable();
    Scan {
        entered,
        youngest: by_number,
        youngest_hold: youngest.iter().map(|&(_, _, freed)| freed).sum(),
        deadest: deadest.iter().map(|&(seg, _)| seg).collect(),
        deadest_hold: deadest.iter().map(|&(_, freed)| freed).sum(),
    }
}
/// Ten segments filled one after the other, each younger than the one before:
/// the two oldest and the eight youngest (the pass's n for segments that are
/// not pinned), by number.
fn two_old_and_eight_young(
    a: &Allocator,
    ses: &mut AllocatorSession<'_>,
) -> (Filled, Vec<u32>, Vec<u32>) {
    let f = fill_paced(a, ses, 10, Duration::from_millis(4));
    let whole: Vec<u32> = f
        .by_segment
        .keys()
        .copied()
        .filter(|&s| s != f.active)
        .collect();
    assert_eq!(whole.len(), 10);
    // filled in the order of their numbers, each younger than the one before
    for pair in whole.windows(2) {
        let s = segments(a);
        assert!(s[pair[0] as usize].vage < s[pair[1] as usize].vage);
        assert_eq!(s[pair[0] as usize].flags & !PINNED, READ_ONLY);
        assert_eq!(s[pair[1] as usize].flags & !PINNED, READ_ONLY);
    }
    let young = whole[2..].to_vec();
    (f, whole[..2].to_vec(), young)
}

/// gofractally/psitri#66: the threshold pass moves segments when the ones it
/// MOVES give back a whole segment between them. A segment that was in the
/// list of the youngest during the scan and was pushed out of it by a younger
/// one does not count for them.
///
/// Ten segments, the two oldest freed to just over 7 MiB, the eight youngest
/// to just over 2.25 MiB, at a threshold of 1 MiB: all ten qualify. Over the
/// scan the list of the youngest held 32.6 MiB; at its end it holds 18.5, and
/// the eight deadest hold 28. No eight of them give a segment back: moving
/// the eight youngest would write 237 MiB to get 18.5 back.
#[test]
fn the_threshold_pass_counts_the_freed_space_of_the_segments_it_moves() {
    let dir = Scratch::new("gate-sum");
    let a = open(&dir, config(32, 32), OpenMode::CreateNew);
    let mut ses = AllocatorSession::new(&a).unwrap();
    let (mut f, old, young) = two_old_and_eight_young(&a, &mut ses);

    for &seg in &old {
        let now = free_to_just_under(&a, &mut ses, &mut f, seg, 7 * MIB, true) as u64;
        assert!(now >= 7 * MIB && now < 7 * MIB + OBJECT_BYTES as u64);
    }
    for &seg in &young {
        let now = free_to_just_under(&a, &mut ses, &mut f, seg, 9 * MIB / 4, true) as u64;
        assert!(now >= 9 * MIB / 4 && now < 9 * MIB / 4 + OBJECT_BYTES as u64);
    }
    ses.sync(SyncType::None, &[]).unwrap();
    a.set_compact_thresholds(1, 1).unwrap();

    // The case: every one of the ten qualifies; over the scan the list held a
    // segment's worth of freed space and more; at its end it does not, and
    // neither do the eight deadest.
    assert_eq!(a.health().segments_compactable, 10);
    let scan = threshold_scan(&a);
    assert_eq!(scan.youngest, young);
    assert!(scan.entered >= GIVES_A_SEGMENT_BACK, "{}", scan.entered);
    assert!(
        scan.youngest_hold < GIVES_A_SEGMENT_BACK,
        "{}",
        scan.youngest_hold
    );
    assert!(
        scan.deadest_hold < GIVES_A_SEGMENT_BACK,
        "{}",
        scan.deadest_hold
    );

    // Nothing is moved, pass after pass.
    let mut bg = Allocator::start_background_threads(&a).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(a.health().compactor_bytes_copied, 0);
    for &seg in old.iter().chain(&young) {
        assert!(none_moved(&a, &ses, &f, seg), "segment {seg}");
        assert_eq!(segments(&a)[seg as usize].flags & !PINNED, READ_ONLY);
    }
    assert!(bg.stop());

    // The eight youngest freed to just over 4 MiB each: now they hold a whole
    // segment, and they are the ones that are moved, though the two old ones
    // are deader. Those two are what qualifies after that, with 14 MiB between
    // them: they stay.
    for &seg in &young {
        free_to_just_under(&a, &mut ses, &mut f, seg, 4 * MIB, true);
    }
    ses.sync(SyncType::None, &[]).unwrap();
    let scan = threshold_scan(&a);
    assert_eq!(scan.youngest, young);
    assert!(
        scan.youngest_hold >= GIVES_A_SEGMENT_BACK,
        "{}",
        scan.youngest_hold
    );
    let live_in_young: u64 = young
        .iter()
        .map(|s| f.by_segment[s].len() as u64 * OBJECT_BYTES as u64)
        .sum();
    let mut bg = Allocator::start_background_threads(&a).unwrap();
    assert!(eventually(|| young
        .iter()
        .all(|&s| all_moved(&a, &ses, &f, s))));
    std::thread::sleep(Duration::from_millis(150));
    for &seg in &old {
        assert!(none_moved(&a, &ses, &f, seg), "segment {seg}");
        assert_eq!(segments(&a)[seg as usize].flags & !PINNED, READ_ONLY);
    }
    assert_eq!(a.health().compactor_bytes_copied, live_in_young);

    assert!(bg.stop());
    ses.finish().unwrap();
    close(a);
}

/// gofractally/psitri#66, the other half: when the n youngest that qualify do
/// not hold a segment between them and there are more than n, the pass does
/// not wait for them: it takes the n DEADEST of the segments that qualify, if
/// those hold one. Without this a store with a low threshold stops being
/// compacted: the list of the youngest is full of segments that have only
/// just crossed the threshold, and whatever is older waits behind them,
/// however dead.
///
/// Ten segments, the two oldest freed to just over 15 MiB, the eight youngest
/// to just over 1 MiB, at a threshold of 1 MiB. The eight youngest hold
/// 8.5 MiB. The eight deadest are the two old ones and six of the young, with
/// 36.5 MiB: those are moved, the two old ones among them. The two that are
/// left hold 2 MiB and stay.
#[test]
fn when_the_youngest_do_not_hold_a_segment_the_deadest_that_do_are_moved() {
    let dir = Scratch::new("gate-deadest");
    let a = open(&dir, config(32, 32), OpenMode::CreateNew);
    let mut ses = AllocatorSession::new(&a).unwrap();
    let (mut f, old, young) = two_old_and_eight_young(&a, &mut ses);

    for &seg in &old {
        let now = free_to_just_under(&a, &mut ses, &mut f, seg, 15 * MIB, true) as u64;
        assert!(now >= 15 * MIB && now < 15 * MIB + OBJECT_BYTES as u64);
    }
    for &seg in &young {
        let now = free_to_just_under(&a, &mut ses, &mut f, seg, MIB, true) as u64;
        assert!(now >= MIB && now < MIB + OBJECT_BYTES as u64);
    }
    ses.sync(SyncType::None, &[]).unwrap();
    a.set_compact_thresholds(1, 1).unwrap();

    // The case: the list of the youngest is full and does not hold a segment;
    // the deadest do, and the two old ones are the first of them.
    assert_eq!(a.health().segments_compactable, 10);
    let scan = threshold_scan(&a);
    assert_eq!(scan.youngest, young);
    assert!(
        scan.youngest_hold < GIVES_A_SEGMENT_BACK,
        "{}",
        scan.youngest_hold
    );
    assert!(
        scan.deadest_hold >= GIVES_A_SEGMENT_BACK,
        "{}",
        scan.deadest_hold
    );
    assert_eq!(scan.deadest.len(), 8);
    let mut first_two = scan.deadest[..2].to_vec();
    first_two.sort_unstable();
    assert_eq!(first_two, old);
    let left: Vec<u32> = young
        .iter()
        .copied()
        .filter(|s| !scan.deadest.contains(s))
        .collect();
    assert_eq!(left.len(), 2);
    let live_in_deadest: u64 = scan
        .deadest
        .iter()
        .map(|s| f.by_segment[s].len() as u64 * OBJECT_BYTES as u64)
        .sum();

    let mut bg = Allocator::start_background_threads(&a).unwrap();
    assert!(eventually(|| scan
        .deadest
        .iter()
        .all(|&s| all_moved(&a, &ses, &f, s))));
    // what is left does not hold a segment, and is not a full list
    std::thread::sleep(Duration::from_millis(150));
    for &seg in &left {
        assert!(none_moved(&a, &ses, &f, seg), "segment {seg}");
        assert_eq!(segments(&a)[seg as usize].flags & !PINNED, READ_ONLY);
    }
    assert_eq!(a.health().compactor_bytes_copied, live_in_deadest);

    assert!(bg.stop());
    ses.finish().unwrap();
    close(a);
}

/// gofractally/psitri#63, rule b: with a wait since sealing set, a segment
/// that is over its threshold is taken once it has been sealed for that long
/// and not before, and health counts it as compactable from then on.
///
/// Four segments freed to just over 8 MiB each, at a threshold of 8 MiB: the
/// gate needs all four (three hold 24 MiB and a little), so nothing is moved
/// before the youngest of them has been sealed for the wait.
#[test]
fn a_segment_over_its_threshold_waits_until_it_has_been_sealed_for_the_time_set() {
    let dir = Scratch::new("sealed-wait");
    let a = open(&dir, config(8, 8), OpenMode::CreateNew);
    let mut ses = AllocatorSession::new(&a).unwrap();
    // the default: no wait
    assert_eq!(a.compact_min_sealed_ms(), 0);
    assert_eq!(a.health().compact_min_sealed_ms, 0);
    assert_eq!(a.compact_thresholds_now().min_sealed_ms, 0);

    let before_fill = sal::current_time_msec();
    let mut f = fill(&a, &mut ses, 4);
    let whole: Vec<u32> = f
        .by_segment
        .keys()
        .copied()
        .filter(|&s| s != f.active)
        .collect();
    assert_eq!(whole.len(), 4);
    for &seg in &whole {
        let now = free_to_just_under(&a, &mut ses, &mut f, seg, 8 * MIB, true) as u64;
        assert!(now >= 8 * MIB && now < 8 * MIB + OBJECT_BYTES as u64);
    }
    ses.sync(SyncType::None, &[]).unwrap();
    let live: u64 = whole
        .iter()
        .map(|s| f.by_segment[s].len() as u64 * OBJECT_BYTES as u64)
        .sum();

    // When each was sealed is in its footer, on the store's clock; a segment
    // that is being written has no such time, nor has one past the file.
    let sealed: Vec<u64> = whole.iter().map(|&s| a.segment_sealed_ms(s)).collect();
    let after_fill = sal::current_time_msec();
    for &at in &sealed {
        assert!(at >= before_fill.max(1) && at <= after_fill, "{at}");
    }
    let youngest = *sealed.iter().max().unwrap();
    assert_eq!(a.segment_sealed_ms(f.active), 0);
    assert_eq!(a.segment_sealed_ms(u32::MAX), 0);

    // No wait: all four qualify.
    assert_eq!(through_reader(&a).segments_compactable, 4);
    assert_eq!(count_qualifying(&a), 4);

    // A wait far longer than this test: none qualifies, and the running
    // compactor takes none, pass after pass.
    a.set_compact_min_sealed_ms(600_000).unwrap();
    let h = through_reader(&a);
    assert_eq!(h.compact_min_sealed_ms, 600_000);
    assert_eq!(a.compact_min_sealed_ms(), 600_000);
    assert_eq!(a.compact_thresholds_now().min_sealed_ms, 600_000);
    assert_eq!(h.segments_compactable, 0);
    assert_eq!(count_qualifying(&a), 0);
    // A wait that is over for all four (no compactor runs yet): health
    // counts them again, as the pass would take them.
    a.set_compact_min_sealed_ms(1).unwrap();
    assert!(eventually(|| sal::current_time_msec() > youngest));
    assert_eq!(through_reader(&a).segments_compactable, 4);
    assert_eq!(count_qualifying(&a), 4);
    a.set_compact_min_sealed_ms(600_000).unwrap();
    assert_eq!(through_reader(&a).segments_compactable, 0);
    let mut bg = Allocator::start_background_threads(&a).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(a.health().compactor_bytes_copied, 0);
    for &seg in &whole {
        assert!(none_moved(&a, &ses, &f, seg), "segment {seg}");
    }

    // The wait shortened while the compactor runs, to end a second and a half
    // after the youngest was sealed. Until then: nothing compactable, nothing
    // copied. (The clock is read AFTER each sample: a sample taken before the
    // wait was over must show nothing.)
    const WAIT: u64 = 1500;
    a.set_compact_min_sealed_ms(WAIT).unwrap();
    let oldest = *sealed.iter().min().unwrap();
    let mut seen_waiting = 0;
    let moved_at = loop {
        let h = a.health();
        let now = sal::current_time_msec();
        if h.compactor_bytes_copied != 0 {
            break now;
        }
        if now < oldest + WAIT {
            assert_eq!(h.segments_compactable, 0);
            seen_waiting += 1;
        }
        assert!(now < youngest + WAIT + 60_000, "nothing was moved");
        std::thread::sleep(Duration::from_millis(5));
    };
    // (the pass that moved decided on a time before this reading of the clock)
    assert!(
        moved_at >= youngest + WAIT,
        "moved {} ms after the youngest was sealed",
        moved_at - youngest
    );
    assert!(eventually(|| whole
        .iter()
        .all(|&s| all_moved(&a, &ses, &f, s))));
    // (the compactor counts an object's bytes a moment after it has moved it)
    assert!(eventually(|| a.health().compactor_bytes_copied >= live));
    assert_eq!(a.health().compactor_bytes_copied, live);
    // (how many samples fell into the wait depends on how the machine ran
    // this test: printed, not asserted)
    println!(
        "[settings] a wait of {WAIT} ms: first move seen {} ms after the youngest was sealed, \
         {seen_waiting} samples before it showed nothing compactable",
        moved_at - youngest
    );

    assert!(bg.stop());
    ses.finish().unwrap();
    close(a);
    // The wait is a setting of an open, not of the store: gone with it.
    let a = open(&dir, config(8, 8), OpenMode::OpenExisting);
    assert_eq!(a.compact_min_sealed_ms(), 0);
    assert_eq!(a.health().compact_min_sealed_ms, 0);
    close(a);
}

/// The wait since sealing is the compactor thread's: `compact_now`, which
/// takes what its caller's threshold says, does not wait.
#[test]
fn compact_now_does_not_wait_since_sealing() {
    let dir = Scratch::new("sealed-now");
    let a = open(&dir, config(8, 8), OpenMode::CreateNew);
    let mut ses = AllocatorSession::new(&a).unwrap();
    let mut f = fill(&a, &mut ses, 2);
    let whole: Vec<u32> = f
        .by_segment
        .keys()
        .copied()
        .filter(|&s| s != f.active)
        .collect();
    for &seg in &whole {
        free_to_just_under(&a, &mut ses, &mut f, seg, 8 * MIB, true);
    }
    ses.sync(SyncType::None, &[]).unwrap();
    a.set_compact_min_sealed_ms(600_000).unwrap();
    assert_eq!(through_reader(&a).segments_compactable, 0);
    let stats = a.compact_now((8 * MIB) as u32).unwrap();
    assert_eq!(stats.segments, 2);
    for &seg in &whole {
        assert!(all_moved(&a, &ses, &f, seg), "segment {seg}");
    }
    ses.finish().unwrap();
    close(a);
}

/// A close cuts the free segments off the end of the file. With a wait since
/// sealing set a health sample reads segment footers, so the cut holds
/// samples back for its moment; it does not end them: after
/// `close_in_place` a reader goes on answering, with the segments that are
/// left, and it answers `None` only once the store is dropped.
///
/// (What this shows is that much. That no sample is under way during the cut
/// is the gate's doing, tested on the gate in `sal/src/health.rs`: here the
/// segments that are cut are free, and a sample reads no free segment's
/// footer but in the instant between two of its loads.)
#[test]
fn a_reader_answers_through_a_close_that_cuts_the_file_and_until_the_drop() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
    let dir = Scratch::new("sealed-close");
    let a = open(&dir, config(8, 8), OpenMode::CreateNew);
    let mut ses = AllocatorSession::new(&a).unwrap();
    let mut f = fill(&a, &mut ses, 6);
    // Everything but the first segment's objects is released, and the
    // segments that held it are taken back (nothing is live in them, nothing
    // is copied): what is behind the first segment is free at the close.
    let first = *f.by_segment.keys().next().unwrap();
    for (&seg, objects) in f.by_segment.iter_mut() {
        if seg != first {
            for o in objects.drain(..) {
                ses.release(o).unwrap();
            }
        }
    }
    ses.sync(SyncType::None, &[]).unwrap();
    ses.finish().unwrap();
    // (the first has freed only the end no object fitted in)
    assert!(segments(&a)[first as usize].freed < OBJECT_BYTES);
    let stats = a.compact_now(OBJECT_BYTES).unwrap();
    assert_eq!((stats.segments, stats.bytes_moved), (6, 0));
    // The first segment is over its threshold, and a wait is set: a sample
    // reads its footer.
    let mut ses = AllocatorSession::new(&a).unwrap();
    free_to_just_under(&a, &mut ses, &mut f, first, 8 * MIB, true);
    ses.finish().unwrap();
    assert_eq!(through_reader(&a).segments_compactable, 1);
    a.set_compact_min_sealed_ms(600_000).unwrap();
    assert_eq!(through_reader(&a).segments_compactable, 0);
    let reader = a.health_reader();
    let before = reader.sample().expect("open").segment_count;
    assert!(before >= 7, "{before}");

    let stop = AtomicBool::new(false);
    let samples = AtomicU64::new(0);
    let mut a = Arc::try_unwrap(a).ok().expect("the only owner");
    // (the sampler is told to stop however this scope is left: a failure
    // below is a failure, not a test that never ends)
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Relaxed);
        }
    }
    std::thread::scope(|scope| {
        let _stop = Stop(&stop);
        let sampler = scope.spawn(|| {
            // every sample answers, before, during and after the cut
            while !stop.load(Relaxed) {
                let h = reader.sample().expect("the store is not dropped");
                assert!(h.segment_count <= before);
                samples.fetch_add(1, Relaxed);
            }
        });
        let at_least = |n: u64| {
            let from = samples.load(Relaxed);
            assert!(eventually(|| samples.load(Relaxed) >= from + n));
        };
        at_least(100);
        a.close_in_place().unwrap();
        at_least(100);
        stop.store(true, Relaxed);
        sampler.join().unwrap();
    });
    let after = reader.sample().expect("closed in place, not dropped");
    assert!(
        after.segment_count < before,
        "the close cut nothing: {} of {before} segments left",
        after.segment_count
    );
    assert_eq!(after.segment_count, first + 1);
    assert_eq!(after.compact_min_sealed_ms, 600_000);
    assert_eq!(after.segments_compactable, 0);
    drop(a);
    assert!(reader.sample().is_none());
}

/// The C++ keeps one prepared segment per active write session. This port
/// prepares none, with any number of writers: a session that needs a segment
/// takes a free one or grows the file under the provider's lock. A burst in
/// which every session needs a segment at the same moment makes progress.
#[test]
fn no_segment_is_prepared_ahead_and_a_burst_of_writers_makes_progress() {
    let dir = Scratch::new("burst");
    let a = open(&dir, config(255, 255), OpenMode::CreateNew);
    const THREADS: u32 = 16;
    const ROUNDS: u32 = 2;
    let ready = AtomicU32::new(0);
    let taken = AtomicU32::new(0);
    let go = AtomicBool::new(false);
    let hold = AtomicBool::new(true);
    assert_eq!(a.health().segments_queued, 0);
    std::thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|| {
                let mut ses = AllocatorSession::new(&a).unwrap();
                let first = ses.alloc(TYPE, 256, &[], |_, _| {}).unwrap(); // its first segment
                ses.release(first).unwrap();
                ready.fetch_add(1, SeqCst);
                while !go.load(SeqCst) {
                    std::thread::yield_now();
                }
                // every session's segment is "full" at the same moment
                for _ in 0..ROUNDS {
                    ses.next_allocation_segment();
                    let o = ses.alloc(TYPE, 256, &[], |_, _| {}).unwrap();
                    ses.release(o).unwrap();
                    taken.fetch_add(1, SeqCst);
                }
                ses.sync(SyncType::None, &[]).unwrap();
                while hold.load(SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                ses.finish().unwrap();
            });
        }
        assert!(eventually(|| ready.load(SeqCst) == THREADS));
        let h = a.health();
        assert_eq!(h.sessions, THREADS);
        assert_eq!(h.segments_active, THREADS);
        assert_eq!(h.segments_queued, 0);
        let t0 = Instant::now();
        go.store(true, SeqCst);
        assert!(eventually(|| taken.load(SeqCst) == THREADS * ROUNDS));
        println!(
            "[settings] burst: {THREADS} sessions took {} segments in {} ms; prepared ahead: {}",
            THREADS * ROUNDS,
            t0.elapsed().as_millis(),
            a.health().segments_queued
        );
        assert_eq!(a.health().segments_queued, 0);
        hold.store(false, SeqCst);
    });
    assert_eq!(a.health().segments_queued, 0);
    close(a);
}

#[test]
fn health_reports_the_address_space_asked_for_and_granted() {
    const GIB: u64 = 1024 * MIB;
    let dir = Scratch::new("address-space");
    let cfg = RuntimeConfig {
        max_database_size: GIB as i64, // a limit: the store asks for 64 GiB
        ..config(16, 4)
    };
    {
        let a = open(&dir, cfg, OpenMode::CreateNew);
        let h = through_reader(&a);
        assert_eq!(h.address_space_asked_bytes, 64 * GIB);
        assert_eq!(h.address_space_granted_bytes, 64 * GIB);
        assert_eq!(a.storage().address_space_bytes, 64 * GIB);
        close(a);
    }
    {
        // The system refuses anything above 20 GiB (the test's seam: on this
        // thread a request above it is answered as mmap answers one it cannot
        // grant). The store halves what it asks until it is granted, opens all
        // the same, and says so.
        sal::testing_refuse_address_space_above(20 * GIB);
        let a = open(&dir, cfg, OpenMode::OpenExisting);
        sal::testing_refuse_address_space_above(0);
        let h = through_reader(&a);
        assert_eq!(h.address_space_asked_bytes, 64 * GIB);
        assert_eq!(h.address_space_granted_bytes, 16 * GIB);
        assert!(h.address_space_granted_bytes < h.address_space_asked_bytes);
        // refused, but not capped below the configured size: 16 GiB hold the 1 GiB limit
        assert_eq!(h.max_database_size_bytes, GIB);
        assert!(h.address_space_granted_bytes >= h.max_database_size_bytes);
        // the usable size is capped by what was granted
        assert_eq!(a.storage().address_space_bytes, 16 * GIB);
        // and the store works
        let mut ses = AllocatorSession::new(&a).unwrap();
        let o = ses.alloc(TYPE, 256, &[], |_, _| {}).unwrap();
        ses.release(o).unwrap();
        ses.finish().unwrap();
        close(a);
    }
    {
        // the record is of this open, not of the last one
        let a = open(&dir, cfg, OpenMode::OpenExisting);
        assert_eq!(through_reader(&a).address_space_granted_bytes, 64 * GIB);
        close(a);
    }
    {
        // Capped below the configured size: the system grants less than the
        // limit. granted < asked AND granted < max_database_size_bytes is that
        // condition.
        sal::testing_refuse_address_space_above(512 * MIB);
        let a = open(&dir, cfg, OpenMode::OpenExisting);
        sal::testing_refuse_address_space_above(0);
        let h = through_reader(&a);
        assert_eq!(h.address_space_asked_bytes, 64 * GIB);
        assert_eq!(h.address_space_granted_bytes, 512 * MIB);
        assert_eq!(h.max_database_size_bytes, GIB);
        assert!(
            h.address_space_granted_bytes < h.address_space_asked_bytes
                && h.address_space_granted_bytes < h.max_database_size_bytes
        );
        assert_eq!(a.storage().address_space_bytes, 512 * MIB);
        close(a);
    }
    {
        // a read-only open reserves nothing: it reports what the last
        // read-write owner recorded
        // (the shutdown record is the engine's to write; a read-only open asks for it)
        sal::shutdown_record::mark_clean(&dir.0, SyncType::None).unwrap();
        let a = Allocator::open_read_only(&dir.0).unwrap();
        let h = a.health();
        assert_eq!(h.address_space_asked_bytes, 64 * GIB);
        assert_eq!(h.address_space_granted_bytes, 512 * MIB);
        assert_eq!(h.segment_bytes, SEGMENT_SIZE);
        assert_eq!(h.compact_unpinned_threshold_bytes, 16 * MIB);
        // and its configuration cannot be changed
        assert!(a.set_compact_thresholds(8, 8).is_err());
        // (nor a wait set for a compactor it does not have)
        assert!(a.set_compact_min_sealed_ms(1).is_err());
        assert_eq!(h.compact_min_sealed_ms, 0);
    }
}

/// What a sync takes of its segment. A sync type that protects pages (every
/// one but `None`) ends at the next page boundary that leaves its header 64
/// bytes; `None` protects nothing and takes one grain (128 bytes) for its
/// header, wherever in the page that is. Either way the header's region is
/// counted as freed.
#[test]
fn health_counts_syncs_and_the_padding_their_headers_take() {
    let page = sal::mapped_memory::segment::os_page_size() as u32;
    // The rule: a sync pads to the page boundary if and only if it protects
    // pages, and whether it protects is the store's switch
    // (`write_protect_on_commit`), whatever its flush level; `Mprotect` is
    // "no flush, protected" by itself.
    for st in [
        SyncType::None,
        SyncType::Mprotect,
        SyncType::MsyncAsync,
        SyncType::MsyncSync,
        SyncType::Fsync,
        SyncType::Full,
    ] {
        assert_eq!(st.flushes_pages(), st >= SyncType::MsyncAsync);
        assert!(st.protects_pages(true));
        assert_eq!(st.protects_pages(false), st == SyncType::Mprotect);
        assert_eq!(st.pads_to_page(true), st.protects_pages(true));
        assert_eq!(st.pads_to_page(false), st.protects_pages(false));
    }
    assert_eq!(RuntimeConfig::default().write_protect_on_commit, 0); // the default: off
    for (st, protect, name) in [
        (SyncType::None, false, "none"),
        (SyncType::None, true, "none+protect"),
        (SyncType::Mprotect, false, "mprotect"),
        (SyncType::MsyncSync, false, "msync_sync"),
        (SyncType::MsyncSync, true, "msync_sync+protect"),
        (SyncType::Fsync, false, "fsync"),
        (SyncType::Fsync, true, "fsync+protect"),
    ] {
        let pads = st.pads_to_page(protect);
        let store_config = RuntimeConfig {
            write_protect_on_commit: protect as u8,
            ..config(255, 255)
        };
        let dir = Scratch::new(&format!("syncs-{name}"));
        {
            let a = open(&dir, store_config, OpenMode::CreateNew);
            assert_eq!((a.health().syncs, a.health().sync_padding_bytes), (0, 0));
            let mut ses = AllocatorSession::new(&a).unwrap();
            const N: u64 = 12;
            let mut expect_padding = 0u64;
            let mut objects = Vec::new();
            let mut seg = 0;
            for i in 0..N {
                // a small write (100 bytes; more of them each round), then a sync
                let mut pos = 0;
                for _ in 0..=i % 3 {
                    let o = ses.alloc(TYPE, 100, &[], |_, _| {}).unwrap();
                    pos = end_in_segment(&a, &ses, o); // the allocation position
                    seg = segment_of(&a, &ses, o);
                    objects.push(o);
                }
                let region = if pads {
                    (pos + 64).next_multiple_of(page) - pos
                } else {
                    128
                };
                expect_padding += region as u64 - 64;
                let freed_before = segments(&a)[seg as usize].freed;
                ses.sync(st, &[]).unwrap();
                let h = through_reader(&a);
                assert_eq!(h.syncs, i + 1, "{name}");
                assert_eq!(h.sync_padding_bytes, expect_padding, "{name}");
                // The header's whole region is counted as freed in the segment,
                // as a released object's bytes are: nothing copies it when the
                // segment is compacted.
                assert_eq!(
                    segments(&a)[seg as usize].freed,
                    freed_before + region,
                    "{name}"
                );
                if i == 0 {
                    // the next object starts right behind the region
                    let o = ses.alloc(TYPE, 100, &[], |_, _| {}).unwrap();
                    assert_eq!(end_in_segment(&a, &ses, o), pos + region + 128, "{name}");
                    ses.release(o).unwrap();
                    println!(
                        "[settings] {name}: a 100-byte write then a sync: the object took 128 \
                         bytes, the sync header's region {region}, padding {} (OS page {page})",
                        region - 64
                    );
                }
            }
            // a sync with nothing new writes no header and counts nothing
            let syncs_now = a.health().syncs;
            ses.sync(st, &[]).unwrap();
            ses.sync(st, &[]).unwrap();
            let h = through_reader(&a);
            assert_eq!(h.syncs, syncs_now);
            println!(
                "[settings] {name}: {N} syncs after small writes: {} bytes of objects, freed \
                 count {}, padding {}",
                objects.len() * 128,
                segments(&a)[seg as usize].freed,
                h.sync_padding_bytes
            );
            for o in objects {
                ses.release(o).unwrap();
            }
            ses.finish().unwrap();
            close(a);
        }
        {
            // zeroed at open
            let a = open(&dir, store_config, OpenMode::OpenExisting);
            let h = through_reader(&a);
            assert_eq!(
                (h.syncs, h.sync_padding_bytes, h.compactor_bytes_copied),
                (0, 0, 0)
            );
            close(a);
        }
    }
}

/// The boundary of what may be modified in place is a position, not a page:
/// under `SyncType::None` a sync header lies mid-page, with committed objects
/// before it and new ones after it in the same page.
#[test]
fn a_sync_without_page_protection_the_modify_boundary_is_right_behind_its_header() {
    let page = sal::mapped_memory::segment::os_page_size() as u32;
    let dir = Scratch::new("boundary");
    let a = open(&dir, config(255, 255), OpenMode::CreateNew);
    let mut ses = AllocatorSession::new(&a).unwrap();
    let start = |ses: &AllocatorSession<'_>, o| end_in_segment(&a, ses, o) - 128;

    let before = ses.alloc(TYPE, 100, &[], |_, _| {}).unwrap();
    assert!(ses.can_modify(before)); // not committed yet: its writer may modify it
    ses.sync(SyncType::None, &[]).unwrap();
    let after = ses.alloc(TYPE, 100, &[], |_, _| {}).unwrap();
    // one grain for the header between them, all in one page
    assert_eq!(start(&ses, after), start(&ses, before) + 128 + 128);
    assert_eq!(start(&ses, before) / page, start(&ses, after) / page);
    // the committed object is not modifiable; the new one behind the header is
    assert!(!ses.can_modify(before));
    assert!(ses.can_modify(after));
    // the next sync sees the new object (it is not "nothing new") and closes it
    let syncs = a.health().syncs;
    ses.sync(SyncType::None, &[]).unwrap();
    assert_eq!(a.health().syncs, syncs + 1);
    assert!(!ses.can_modify(after));
    // a sync that protects pages after ones that did not: it pads to the page
    // boundary and protects the page, whose first part was already committed
    let third = ses.alloc(TYPE, 100, &[], |_, _| {}).unwrap();
    assert!(ses.can_modify(third));
    ses.sync(SyncType::Mprotect, &[]).unwrap();
    assert!(!ses.can_modify(third));
    let fourth = ses.alloc(TYPE, 100, &[], |_, _| {}).unwrap();
    assert_eq!(start(&ses, fourth) % page, 0);
    assert_eq!(start(&ses, fourth) / page, start(&ses, third) / page + 1);
    assert!(ses.can_modify(fourth));
    // and one that does not, after it: mid-page again
    ses.sync(SyncType::None, &[]).unwrap();
    let fifth = ses.alloc(TYPE, 100, &[], |_, _| {}).unwrap();
    assert_eq!(start(&ses, fifth), start(&ses, fourth) + 256);
    assert!(!ses.can_modify(fourth));
    assert!(ses.can_modify(fifth));
    ses.finish().unwrap();
    close(a);
}

/// 10,000 commits of 100 bytes each: what they take of the segment file.
#[test]
fn ten_thousand_small_commits_the_space_they_take() {
    let page = sal::mapped_memory::segment::os_page_size() as u64;
    for (st, protect, n, name) in [
        (SyncType::None, false, 10_000u64, "none"),
        (SyncType::None, true, 10_000, "none+protect"),
        (SyncType::MsyncSync, false, 10_000, "msync_sync"),
        (SyncType::Fsync, false, 1_000, "fsync"),
        (SyncType::Fsync, true, 1_000, "fsync+protect"),
    ] {
        let pads = st.pads_to_page(protect);
        let dir = Scratch::new(&format!("commits-{name}"));
        let store_config = RuntimeConfig {
            write_protect_on_commit: protect as u8,
            ..config(255, 255)
        };
        let a = open(&dir, store_config, OpenMode::CreateNew);
        let mut ses = AllocatorSession::new(&a).unwrap();
        #[allow(non_snake_case)]
        let N: u64 = n;
        for _ in 0..N {
            ses.alloc(TYPE, 100, &[], |_, _| {}).unwrap();
            ses.sync(st, &[]).unwrap();
        }
        let h = through_reader(&a);
        assert_eq!(h.syncs, N);
        // every byte taken: the objects, and what the syncs took
        let taken = N * 128 + N * 64 + h.sync_padding_bytes;
        if pads {
            // a page a commit (less the footer of each segment that was filled)
            assert!(taken <= N * page && taken >= N * page - 16 * 64, "{taken}");
        } else {
            assert_eq!(taken, N * 256); // the object and one grain of header
        }
        println!(
            "[settings] {N} commits of 100 bytes under {name}: {taken} bytes of segment ({} a \
             commit), {} segments written or being written",
            taken / N,
            h.segments_active + h.segments_read_only
        );
        ses.finish().unwrap();
        close(a);
    }
}

#[test]
fn the_compactors_copied_bytes_are_what_it_moved_and_zero_after_a_reopen() {
    let dir = Scratch::new("copied");
    {
        let a = open(&dir, config(1, 1), OpenMode::CreateNew);
        let mut ses = AllocatorSession::new(&a).unwrap();
        let mut f = fill(&a, &mut ses, 3);
        // half of every whole segment dies
        let mut kept = 0u64;
        for (seg, objects) in f.by_segment.iter_mut() {
            if *seg == f.active {
                continue;
            }
            for o in objects.split_off(objects.len() / 2) {
                ses.release(o).unwrap();
            }
            kept += objects.len() as u64 * OBJECT_BYTES as u64;
        }
        ses.sync(SyncType::None, &[]).unwrap();
        // on the calling thread, every segment with a megabyte freed
        let stats = a.compact_now(MIB as u32).unwrap();
        assert_eq!(stats.bytes_moved, kept);
        assert_eq!(through_reader(&a).compactor_bytes_copied, kept);
        ses.finish().unwrap();
        close(a);
    }
    {
        let a = open(&dir, config(255, 255), OpenMode::OpenExisting);
        assert_eq!(through_reader(&a).compactor_bytes_copied, 0);
        close(a);
    }
}

/// On a store that cannot grow the compactor goes by the cannot-grow clause of
/// `sal::qualifies`, and so does the health figures' count: the two agree on
/// a full store too.
#[test]
fn health_and_the_compactor_agree_on_a_store_that_cannot_grow() {
    let dir = Scratch::new("full");
    let size;
    {
        // Seven whole segments and the writer's: the first two emptied and
        // given back (free segments inside the file), half of the others dead.
        let a = open(&dir, config(32, 32), OpenMode::CreateNew);
        let mut ses = AllocatorSession::new(&a).unwrap();
        let mut f = fill(&a, &mut ses, 7);
        let whole: Vec<u32> = f
            .by_segment
            .keys()
            .copied()
            .filter(|&s| s != f.active)
            .collect();
        for (i, seg) in whole.iter().enumerate() {
            let objects = f.by_segment.get_mut(seg).unwrap();
            let keep = if i < 2 { 0 } else { objects.len() / 2 };
            for o in objects.split_off(keep) {
                ses.release(o).unwrap();
            }
        }
        ses.sync(SyncType::None, &[]).unwrap();
        ses.release_read_lock();
        let stats = a.compact_now(WHOLLY_FREED_BYTES as u32).unwrap();
        assert_eq!((stats.segments, stats.bytes_moved), (2, 0));
        assert_eq!(a.health().segments_free, 2);
        // an emptied segment's freed count is its last use's: gone with it
        // (it showed as a wholly dead segment in the health map before)
        let free: Vec<SegmentHealth> = segments(&a)
            .into_iter()
            .filter(|s| s.flags & FREE != 0)
            .collect();
        assert_eq!(free.len(), 2);
        assert!(free.iter().all(|s| s.freed == 0), "{free:?}");
        size = a.health().store_bytes;
        ses.finish().unwrap();
        close(a);
    }
    // Opened again with the size it has as its limit: it cannot grow.
    let cfg = RuntimeConfig {
        max_database_size: size as i64,
        ..config(32, 32)
    };
    let a = open(&dir, cfg, OpenMode::OpenExisting);
    assert_eq!(a.storage().room_segments, 0);
    let t = a.compact_thresholds_now();
    assert_eq!(t.cannot_grow_bytes, sal::DEADEST_MIN_FREED_BYTES);
    let h = through_reader(&a);
    assert_eq!(h.max_database_size_bytes, size);
    assert_eq!(h.segments_compactable, count_qualifying(&a));
    assert!(h.segments_compactable >= 5, "{h:?}");
    // by the thresholds alone (32 MiB) none would qualify
    let by_threshold = t.for_threshold_pass();
    assert_eq!(
        segments(&a)
            .iter()
            .enumerate()
            .filter(|(i, s)| qualifies(*i as u32, s.freed, s.flags, 0, 0, &by_threshold))
            .count(),
        0
    );
    // and the compactor takes them: space comes back without the store growing
    let mut bg = Allocator::start_background_threads(&a).unwrap();
    assert!(
        eventually(|| {
            let h = a.health();
            h.compactor_bytes_copied > 0 && h.segments_free + h.segments_pending >= 3
        }),
        "{:?}",
        a.health()
    );
    assert_eq!(a.health().store_bytes, size);
    assert!(bg.stop());
    close(a);
}

// ── gofractally/psitri#69: a stop that finds the compactor inside a segment ──

/// Where `objects` lie now, by segment.
fn where_now(
    a: &Allocator,
    ses: &mut AllocatorSession<'_>,
    objects: &[PtrAddress],
) -> BTreeMap<u32, Vec<PtrAddress>> {
    let mut by_segment: BTreeMap<u32, Vec<PtrAddress>> = BTreeMap::new();
    for &o in objects {
        by_segment.entry(segment_of(a, ses, o)).or_default().push(o);
    }
    ses.release_read_lock();
    by_segment
}

/// A stop is obeyed between two segments, not inside one. To copy a segment
/// the compactor takes a free one, and it gives one back when the segment it
/// copies is empty. Stopped in between it had taken one and given none back:
/// the next open found a free segment fewer, and the copies made so far held
/// the place until a later pass ran to its end. A store with one free segment
/// and no room to grow had no later pass: nothing could be compacted there
/// and nothing removed (gofractally/psitri#69). The sequence here: one free
/// segment, open, close at once, six times over.
#[test]
fn a_stop_right_after_an_open_costs_no_free_segment() {
    let dir = Scratch::new("stop-inside-a-segment");
    let size;
    let objects: Vec<PtrAddress>;
    {
        // Nine whole segments of 64 KiB objects and the writer's own, closed
        // with 201 in it. The first is emptied and given back: the one free
        // segment. In each of the other eight 300 objects die: nine segments
        // qualify (4 MiB), any two of them with a segment's worth of freed
        // space between them.
        let a = open(&dir, config(4, 4), OpenMode::CreateNew);
        let mut ses = AllocatorSession::new(&a).unwrap();
        let mut f = fill(&a, &mut ses, 9);
        for _ in 0..200 {
            let o = ses
                .alloc(TYPE, OBJECT_BYTES as usize, &[], |_, _| {})
                .unwrap();
            assert_eq!(segment_of(&a, &ses, o), f.active);
            f.by_segment.get_mut(&f.active).unwrap().push(o);
        }
        let first = *f.by_segment.keys().find(|&&seg| seg != f.active).unwrap();
        for o in f.by_segment.remove(&first).unwrap() {
            ses.release(o).unwrap();
        }
        for (&seg, held) in f.by_segment.iter_mut() {
            if seg != f.active {
                assert!(held.len() > 500, "{}", held.len());
                for o in held.split_off(held.len() - 300) {
                    ses.release(o).unwrap();
                }
            }
        }
        ses.sync(SyncType::None, &[]).unwrap();
        ses.release_read_lock();
        let stats = a.compact_now(WHOLLY_FREED_BYTES as u32).unwrap();
        assert_eq!((stats.segments, stats.bytes_moved), (1, 0));
        assert_eq!(a.health().segments_free, 1);
        objects = f.by_segment.values().flatten().copied().collect();
        size = a.health().store_bytes;
        ses.finish().unwrap();
        close(a);
    }
    // Opened with the size it has as its limit: it cannot grow.
    let cfg = || RuntimeConfig {
        max_database_size: size as i64,
        ..config(4, 4)
    };
    // What the compactor can still be given: the free segments, and what the
    // store may grow by (a close cuts free segments off the end of the file).
    let spare = |a: &Allocator| a.health().segments_free as u64 + a.storage().room_segments;
    let mut had = 1;
    for round in 0..6 {
        let a = open(&dir, cfg(), OpenMode::OpenExisting);
        if round == 0 {
            assert_eq!(
                (a.health().segments_free, a.storage().room_segments),
                (1, 0)
            );
        }
        assert!(
            spare(&a) >= had,
            "round {round}: of {had} free segments {} are left: {:?}",
            spare(&a),
            a.health()
        );
        had = spare(&a);
        let mut ses = AllocatorSession::new(&a).unwrap();
        let before = where_now(&a, &mut ses, &objects);

        // In every other round the stop comes with the open; in the others
        // as soon as the compactor has copied its first object. (In round 0
        // it must: nine segments qualify. Later, had the stops come late
        // enough for everything to be compacted already, there is nothing
        // left to copy, and the round is one more of the other kind.)
        let mut bg = Allocator::start_background_threads(&a).unwrap();
        if round % 2 == 0 {
            let wait = Duration::from_secs(if round == 0 { 60 } else { 2 });
            let limit = Instant::now() + wait;
            while a.health().compactor_bytes_copied == 0 && Instant::now() < limit {
                std::hint::spin_loop();
            }
        }
        assert!(bg.stop());
        let copied = a.health().compactor_bytes_copied > 0;
        assert!(copied || round != 0, "{:?}", a.health());

        // What it had begun it has finished: a segment holds all it held at
        // the open, or nothing of it.
        let mut emptied = 0;
        for (&seg, held) in &before {
            let still = held
                .iter()
                .filter(|&&o| segment_of(&a, &ses, o) == seg)
                .count();
            assert!(
                still == 0 || still == held.len(),
                "round {round}: segment {seg} is left with {still} of its {} objects",
                held.len()
            );
            emptied += (still == 0) as u32;
        }
        ses.release_read_lock();
        assert_eq!(emptied > 0, copied, "round {round}");
        ses.finish().unwrap();
        close(a);
    }
    // And the compactor goes on from there: the store gains a segment.
    let a = open(&dir, cfg(), OpenMode::OpenExisting);
    assert!(spare(&a) >= had, "{:?}", a.health());
    let mut bg = Allocator::start_background_threads(&a).unwrap();
    assert!(eventually(|| spare(&a) >= 2), "{:?}", a.health());
    assert!(bg.stop());
    close(a);
}

// ── gofractally/psitri#68: what the compactor's own copies leave unused ─────

/// Large objects, three to a segment: 5 MiB at the end of each segment hold
/// nothing, because a fourth does not fit.
const LARGE_BYTES: usize = 9 << 20;
struct Large {
    /// The objects of the segments that are full, by segment.
    whole: BTreeMap<u32, Vec<PtrAddress>>,
    /// The writer's own segment, with one object in it.
    active: u32,
    /// What one object takes in a segment.
    one: u64,
}
/// Fills `whole` segments with objects of 9 MiB and starts one more.
fn fill_large(a: &Allocator, ses: &mut AllocatorSession<'_>, whole: usize) -> Large {
    let mut by_segment: BTreeMap<u32, Vec<PtrAddress>> = BTreeMap::new();
    let active = loop {
        let address = ses.alloc(TYPE, LARGE_BYTES, &[], |_, _| {}).unwrap();
        let seg = segment_of(a, ses, address);
        by_segment.entry(seg).or_default().push(address);
        if by_segment.len() == whole + 1 {
            break seg;
        }
    };
    let first = by_segment.values().next().unwrap();
    let one = (end_in_segment(a, ses, first[1]) - end_in_segment(a, ses, first[0])) as u64;
    ses.sync(SyncType::None, &[]).unwrap();
    ses.release_read_lock();
    by_segment.remove(&active);
    assert!(by_segment.values().all(|objects| objects.len() == 3));
    Large {
        whole: by_segment,
        active,
        one,
    }
}
/// The compactor has copied `bytes` in all, and half a second later it has
/// not copied one more.
fn copied_and_no_more(a: &Allocator, bytes: u64) {
    assert!(
        eventually(|| a.health().compactor_bytes_copied >= bytes),
        "copied {} of {bytes}",
        a.health().compactor_bytes_copied
    );
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        a.health().compactor_bytes_copied,
        bytes,
        "the compactor went on copying"
    );
}

/// A segment the compactor has filled holds freed space of the compactor's
/// own making: the header that ends each pass, and the end no object fitted
/// in. Moving the segment leaves the same in the next one. Counted as dead
/// space it sent the pass round again for as long as the store was open:
/// eight segments of three 9 MiB objects, with a threshold of 4 MiB, were
/// copied over and over, 12 GiB a second.
#[test]
fn what_its_own_copies_left_unused_does_not_send_the_compactor_round_again() {
    let dir = Scratch::new("left-by-copies");
    let a = open(&dir, config(4, 4), OpenMode::CreateNew);
    let mut ses = AllocatorSession::new(&a).unwrap();
    let f = fill_large(&a, &mut ses, 8);
    let one = f.one;
    let tail = (WHOLLY_FREED_BYTES - 3 * one) as u32;
    assert!(tail as u64 >= 4 * MIB && (tail as u64) < 6 * MIB);
    // What the writer left at the end of its segments counts, as it did: all
    // eight qualify, and they hold more than a segment between them.
    for &seg in f.whole.keys() {
        assert_eq!(a.segment_freed_space(seg), tail);
        assert_eq!(a.segment_freed_to_gain(seg), tail);
    }
    assert_eq!(through_reader(&a).segments_compactable, 8);
    let objects: Vec<PtrAddress> = f.whole.values().flatten().copied().collect();

    // The compactor moves them, once: 24 objects.
    let mut bg = Allocator::start_background_threads(&a).unwrap();
    copied_and_no_more(&a, 24 * one);
    let moved = where_now(&a, &mut ses, &objects);
    // The segments it filled and closed (some of them the very segments it
    // had emptied a moment before): their freed space is what it was when
    // the writer had filled them, to the byte, and none of it is to be
    // gained.
    let s = segments(&a);
    let closed: Vec<u32> = moved
        .keys()
        .copied()
        .filter(|&seg| s[seg as usize].flags & !PINNED == READ_ONLY)
        .collect();
    assert!(closed.len() >= 7, "{moved:?}");
    for &seg in &closed {
        assert_eq!(moved[&seg].len(), 3);
        assert_eq!(a.segment_freed_space(seg), tail, "segment {seg}");
        assert_eq!(a.segment_freed_to_gain(seg), 0, "segment {seg}");
    }
    let h = through_reader(&a);
    assert_eq!(h.segments_compactable, 0, "{h:?}");
    assert!(h.reclaimable_bytes >= closed.len() as u64 * tail as u64);

    // What dies in such a segment counts as it always did. One object of
    // each of four of them: 9 MiB each, a segment and more between them.
    let mut moved = moved;
    let free_before = a.health().segments_free;
    for (i, &seg) in closed[..4].iter().enumerate() {
        ses.release(moved.get_mut(&seg).unwrap().pop().unwrap())
            .unwrap();
        // (three hold less than a segment between them and wait. The fourth
        // sets the compactor going, and its count is the compactor's from
        // then on.)
        if i < 3 {
            assert_eq!(a.segment_freed_to_gain(seg) as u64, one);
        }
    }
    // The four are moved: the eight objects left in them, and no more.
    copied_and_no_more(&a, (24 + 8) * one);
    // (four segments emptied and three taken for the eight objects that were
    // in them, the one the compactor was filling being full: one more is
    // free. Not "the four are free": the compactor takes a segment it has
    // just emptied for its next copies.)
    assert!(
        eventually(|| a.health().segments_free == free_before + 1),
        "{:?} {:?}",
        segments(&a),
        a.health()
    );

    // And a segment of the compactor's in which everything has died comes
    // back whole, by itself, with nothing copied: its freed space is the
    // whole segment again, the end no object fitted in with it.
    let whole = closed[4];
    // (under this session's read lock: the compactor takes the segment at
    // once, but it is nobody's again, and its count 0, only when no reader
    // can still be in it)
    let _ = ses.reader();
    for o in moved.remove(&whole).unwrap() {
        ses.release(o).unwrap();
    }
    assert_eq!(a.segment_freed_space(whole) as u64, WHOLLY_FREED_BYTES);
    assert_eq!(a.segment_freed_to_gain(whole) as u64, WHOLLY_FREED_BYTES);
    ses.release_read_lock();
    assert!(
        eventually(|| segments(&a)[whole as usize].flags & FREE != 0),
        "{:?}",
        segments(&a)[whole as usize]
    );
    assert!(bg.stop());
    assert_eq!(a.health().compactor_bytes_copied, (24 + 8) * one);

    // A segment that comes back is nobody's: the next to fill it starts a new
    // count. The writer fills one the compactor had filled; what it leaves at
    // the end is the writer's, and counts.
    let was_the_compactors: Vec<u32> = closed[..5].to_vec();
    let mut again = None;
    let mut mine: BTreeMap<u32, u32> = BTreeMap::new();
    for _ in 0..80 {
        let o = ses.alloc(TYPE, LARGE_BYTES, &[], |_, _| {}).unwrap();
        let seg = segment_of(&a, &ses, o);
        *mine.entry(seg).or_default() += 1;
        // (closed by the object that did not fit in it)
        if let Some(&full) = was_the_compactors
            .iter()
            .find(|&&c| c != seg && mine.get(&c) == Some(&3))
        {
            again = Some(full);
            break;
        }
    }
    let again = again.expect("the writer was given none of the segments that came back");
    ses.sync(SyncType::None, &[]).unwrap();
    ses.release_read_lock();
    assert_eq!(segments(&a)[again as usize].flags & !PINNED, READ_ONLY);
    assert_eq!(a.segment_freed_space(again), tail);
    assert_eq!(a.segment_freed_to_gain(again), tail);
    let _ = f.active;
    ses.finish().unwrap();
    close(a);
}

/// The same on a store that cannot grow, where the thresholds do not apply
/// and a segment's worth of freed space between the 64 deadest segments is
/// enough: every segment the compactor had filled was among them at the next
/// pass, and the pass never ended (some 12 GiB a second on a store of 4 GiB).
#[test]
fn on_a_store_that_cannot_grow_the_pass_over_the_deadest_ends() {
    let dir = Scratch::new("left-by-copies-full");
    let size;
    let one;
    let objects: Vec<PtrAddress>;
    {
        // Ten whole segments and the writer's; two emptied and given back,
        // free segments inside the file for the compactor to copy into.
        let a = open(&dir, config(32, 32), OpenMode::CreateNew);
        let mut ses = AllocatorSession::new(&a).unwrap();
        let mut f = fill_large(&a, &mut ses, 10);
        one = f.one;
        let emptied: Vec<u32> = f.whole.keys().copied().take(2).collect();
        for seg in emptied {
            for o in f.whole.remove(&seg).unwrap() {
                ses.release(o).unwrap();
            }
        }
        ses.sync(SyncType::None, &[]).unwrap();
        ses.release_read_lock();
        let stats = a.compact_now(WHOLLY_FREED_BYTES as u32).unwrap();
        assert_eq!((stats.segments, stats.bytes_moved), (2, 0));
        assert_eq!(a.health().segments_free, 2);
        objects = f.whole.values().flatten().copied().collect();
        size = a.health().store_bytes;
        ses.finish().unwrap();
        close(a);
    }
    // Opened again with the size it has as its limit: it cannot grow. No
    // segment qualifies by the thresholds (32 MiB); eight hold the 5 MiB at
    // their end and the writer's last, closed with one object in it, the
    // rest of itself: nine among the deadest, with more than a segment
    // between them.
    let cfg = RuntimeConfig {
        max_database_size: size as i64,
        ..config(32, 32)
    };
    let a = open(&dir, cfg, OpenMode::OpenExisting);
    assert_eq!(a.storage().room_segments, 0);
    assert_eq!(objects.len(), 24);
    let tail = (WHOLLY_FREED_BYTES - 3 * one) as u32;
    assert_eq!(through_reader(&a).segments_compactable, 9);
    let mut ses = AllocatorSession::new(&a).unwrap();

    // The compactor moves the nine, once: 25 objects. Nothing is gained but
    // the room of the one that was closed early, and it stops.
    let mut bg = Allocator::start_background_threads(&a).unwrap();
    copied_and_no_more(&a, 25 * one);
    let h = through_reader(&a);
    assert_eq!(h.segments_compactable, 0, "{h:?}");
    assert_eq!(h.store_bytes, size);
    let mut moved = where_now(&a, &mut ses, &objects);
    let s = segments(&a);
    let closed: Vec<u32> = moved
        .keys()
        .copied()
        .filter(|&seg| s[seg as usize].flags & !PINNED == READ_ONLY && moved[&seg].len() == 3)
        .collect();
    assert!(closed.len() >= 4, "{moved:?}");
    for &seg in &closed {
        assert_eq!(a.segment_freed_space(seg), tail, "segment {seg}");
        assert_eq!(a.segment_freed_to_gain(seg), 0, "segment {seg}");
    }

    // A writer that frees something is served as before: one object of each
    // of four segments, a segment and more between them. The eight objects
    // left in those four are moved, and the four come back.
    let free_before = a.health().segments_free;
    for &seg in &closed[..4] {
        ses.release(moved.get_mut(&seg).unwrap().pop().unwrap())
            .unwrap();
    }
    ses.release_read_lock();
    copied_and_no_more(&a, (25 + 8) * one);
    assert!(
        eventually(|| a.health().segments_free >= free_before + 2),
        "{:?}",
        a.health()
    );
    assert!(bg.stop());
    assert_eq!(a.health().store_bytes, size);
    ses.finish().unwrap();
    close(a);
}

/// What is recorded as left by a copy is what a copy would leave again: the
/// end of a segment the next object did not fit in. The end of the segment a
/// compacting session was filling when it ended is not that: nothing was
/// refused there, and moving what it holds gives the rest back. (An end of
/// under half a segment here, 14 MiB: a larger one is not recorded in any
/// session.)
#[test]
fn the_end_of_the_segment_a_compacting_session_ended_in_is_to_be_gained() {
    let dir = Scratch::new("left-by-copies-ended");
    let a = open(&dir, config(32, 32), OpenMode::CreateNew);
    let mut ses = AllocatorSession::new(&a).unwrap();
    let mut f = fill_large(&a, &mut ses, 2);
    let one = f.one;
    // one object of the second segment dies: five are left in the two
    let second = *f.whole.keys().nth(1).unwrap();
    for o in f.whole.get_mut(&second).unwrap().split_off(2) {
        ses.release(o).unwrap();
    }
    ses.sync(SyncType::None, &[]).unwrap();
    ses.release_read_lock();
    let objects: Vec<PtrAddress> = f.whole.values().flatten().copied().collect();
    // a session that compacts both and ends: three objects fill a segment,
    // the other two are in the one the session ends in
    let stats = a.compact_now(MIB as u32).unwrap();
    assert_eq!((stats.segments, stats.bytes_moved), (2, 5 * one));
    let moved = where_now(&a, &mut ses, &objects);
    let filled = *moved.iter().find(|(_, o)| o.len() == 3).unwrap().0;
    let ended_in = *moved.iter().find(|(_, o)| o.len() == 2).unwrap().0;
    let s = segments(&a);
    assert_eq!(s[filled as usize].flags & !PINNED, READ_ONLY);
    assert_eq!(s[ended_in as usize].flags & !PINNED, READ_ONLY);
    assert_eq!(
        a.segment_freed_space(filled) as u64,
        WHOLLY_FREED_BYTES - 3 * one
    );
    assert_eq!(a.segment_freed_to_gain(filled), 0);
    // (but for the header that ended the session's pass: a grain, or with
    // page protection the rest of its page)
    let freed = a.segment_freed_space(ended_in);
    assert_eq!(freed as u64, WHOLLY_FREED_BYTES - 2 * one);
    assert!((freed as u64) < SEGMENT_SIZE / 2);
    let to_gain = a.segment_freed_to_gain(ended_in);
    assert!(
        to_gain < freed && freed - to_gain <= 64 * 1024,
        "{to_gain} of {freed}"
    );
    ses.finish().unwrap();
    close(a);
}

/// And what a copy would not leave again is not recorded. An end of half a
/// segment or more is of that kind: an object of more than half a segment
/// was refused there, and the little that lies before the end fits into the
/// room another segment has. Recorded, the end was kept for as long as
/// anything before it lived: 14 MiB of small objects, closed by one of
/// 20 MiB, held 18 MiB that a copy of 14 gives back.
#[test]
fn an_end_larger_than_what_lies_before_it_is_to_be_gained() {
    let dir = Scratch::new("left-by-copies-large-end");
    let a = open(&dir, config(4, 4), OpenMode::CreateNew);
    let mut ses = AllocatorSession::new(&a).unwrap();
    // Five segments of the writer's with 31 MiB in each: what is to stay,
    // and last a filler that dies when the segment is to be moved. A sixth
    // is open. (MiB)
    let sizes: [&[usize]; 6] = [&[12, 19], &[1, 30], &[1, 20, 10], &[1, 30], &[1, 30], &[1]];
    let mut written: Vec<Vec<PtrAddress>> = Vec::new();
    for segment in sizes {
        let objects = segment
            .iter()
            .map(|&mib| ses.alloc(TYPE, mib << 20, &[], |_, _| {}).unwrap())
            .collect();
        written.push(objects);
    }
    ses.sync(SyncType::None, &[]).unwrap();
    let mut at: Vec<u32> = Vec::new();
    for objects in &written {
        let seg = segment_of(&a, &ses, objects[0]);
        assert!(objects.iter().all(|&o| segment_of(&a, &ses, o) == seg));
        assert!(!at.contains(&seg), "{at:?} {seg}");
        at.push(seg);
    }
    let takes = |ses: &AllocatorSession<'_>, o: PtrAddress| -> u64 {
        ses.resolve(o).unwrap().bytes().len() as u64
    };
    let (small, filler_1) = (written[0][0], written[0][1]);
    let (tiny_2, filler_2) = (written[1][0], written[1][1]);
    let (tiny_3, large, filler_3) = (written[2][0], written[2][1], written[2][2]);
    let (tiny_4, filler_4) = (written[3][0], written[3][1]);
    let (tiny_5, filler_5) = (written[4][0], written[4][1]);
    let mut copied = 0;
    ses.release_read_lock();
    // (what the writer left at the end of each, 1 MiB, is under the
    // threshold)
    assert_eq!(through_reader(&a).segments_compactable, 0);
    let mut bg = Allocator::start_background_threads(&a).unwrap();

    // The first two are moved: the compactor's segment holds 13 MiB.
    copied += takes(&ses, small) + takes(&ses, tiny_2);
    ses.release(filler_1).unwrap();
    ses.release(filler_2).unwrap();
    ses.release_read_lock();
    copied_and_no_more(&a, copied);
    let filling = segment_of(&a, &ses, small);
    assert_eq!(segment_of(&a, &ses, tiny_2), filling);
    ses.release_read_lock();

    // The next two, in whichever order: the small object of the third still
    // fits, the large one behind it does not, and closes the segment on an
    // end of 17 MiB or more.
    copied += takes(&ses, tiny_3) + takes(&ses, large) + takes(&ses, tiny_4);
    ses.release(filler_3).unwrap();
    ses.release(filler_4).unwrap();
    ses.release_read_lock();
    copied_and_no_more(&a, copied);
    assert_eq!(segment_of(&a, &ses, small), filling);
    assert_eq!(segment_of(&a, &ses, tiny_3), filling);
    let large_in = segment_of(&a, &ses, large);
    assert_ne!(large_in, filling);
    let in_it: Vec<PtrAddress> = [small, tiny_2, tiny_3, tiny_4]
        .into_iter()
        .filter(|&o| segment_of(&a, &ses, o) == filling)
        .collect();
    let holds: u64 = in_it.iter().map(|&o| takes(&ses, o)).sum();
    ses.release_read_lock();
    assert!(eventually(|| segments(&a)[filling as usize].flags
        & !PINNED
        == READ_ONLY));
    // The end is freed space like any other: to be gained, all of it (the
    // segment's freed space but for the headers that ended the passes: a
    // grain each, or with page protection the rest of their page).
    let freed = a.segment_freed_space(filling);
    let to_gain = a.segment_freed_to_gain(filling);
    assert!(freed as u64 >= SEGMENT_SIZE / 2 && holds < SEGMENT_SIZE / 2);
    assert!(
        to_gain < freed && freed - to_gain <= 64 * 1024,
        "{to_gain} of {freed}"
    );
    // One such segment does not give a segment back, and waits.
    let h = through_reader(&a);
    assert_eq!(h.segments_compactable, 1, "{h:?}");

    // With a second that qualifies it is moved, and its end comes back: two
    // segments emptied, and one taken for what was in them (the large
    // object's segment has no room for the small one).
    let free_before = a.health().segments_free;
    copied += takes(&ses, tiny_5) + holds;
    ses.release(filler_5).unwrap();
    ses.release_read_lock();
    copied_and_no_more(&a, copied);
    assert_ne!(segment_of(&a, &ses, small), filling);
    // (the large object was not brought past a second time)
    assert_eq!(segment_of(&a, &ses, large), large_in);
    ses.release_read_lock();
    assert!(
        eventually(|| a.health().segments_free == free_before + 1),
        "{:?} {:?}",
        segments(&a),
        a.health()
    );
    assert!(bg.stop());
    ses.finish().unwrap();
    close(a);
}
