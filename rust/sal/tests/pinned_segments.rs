//! Pinned segments: what the segment provider hands a session while a pinned
//! cache is configured is marked pinned (new and hot objects lie together),
//! at most the cache's budget of segments is, the one with the oldest data
//! gives way, and the set is in the store's header: it is there after a
//! close and an open, in the form a C++ owner reads (`mlock_segments` and each
//! segment's `pinned` flag). Locking pinned segments into memory is a
//! separate switch, off unless asked for.
use sal::{
    Allocator, AllocatorSession, DestroyContext, HeaderType, Object, ObjectTypeOps, OpenMode,
    RecoveryContext, Result, RuntimeConfig, SegmentHealth, SyncType,
};
use std::path::PathBuf;

const PINNED: u32 = 2;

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
        let dir = std::env::temp_dir().join(format!("sal-pinned-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Scratch(dir)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn config(pinned_segments: u64) -> RuntimeConfig {
    RuntimeConfig {
        max_pinned_cache_size_mb: pinned_segments * 32,
        enable_read_cache: 0,
        ..RuntimeConfig::default()
    }
}
fn open(dir: &Scratch, cfg: RuntimeConfig, mode: OpenMode) -> Allocator {
    Allocator::open_read_write(&dir.0, cfg, mode, Box::new(Plain)).unwrap()
}
/// One session that writes one object and ends: one more segment in use.
/// The segment it was given (known by its having become pinned; `u32::MAX`
/// when nothing is pinned).
fn one_segment(alloc: &Allocator) -> u32 {
    let before = alloc.pinned_segments();
    let mut ses = AllocatorSession::new(alloc).unwrap();
    ses.alloc(HeaderType(5), 128, &[], |bytes, _| {
        bytes[sal::AllocHeader::SIZE..].fill(1)
    })
    .unwrap();
    let seg = alloc
        .pinned_segments()
        .into_iter()
        .find(|s| !before.contains(s));
    ses.sync(SyncType::None, &[]).unwrap();
    ses.finish().unwrap();
    // (segments are told apart by age, in milliseconds)
    std::thread::sleep(std::time::Duration::from_millis(3));
    seg.unwrap_or(u32::MAX)
}
fn flagged(alloc: &Allocator) -> Vec<u32> {
    let mut map = vec![SegmentHealth::default(); alloc.health().segment_count as usize];
    let n = alloc.health_segments(&mut map);
    (0..n as u32)
        .filter(|&s| map[s as usize].flags & PINNED != 0)
        .collect()
}

#[test]
fn the_newest_segments_are_pinned_up_to_the_budget_and_stay_so_across_opens() {
    let dir = Scratch::new("budget");
    let alloc = open(&dir, config(3), OpenMode::CreateNew);
    let segs: Vec<u32> = (0..5).map(|_| one_segment(&alloc)).collect();
    let mut newest = segs[2..].to_vec();
    newest.sort_unstable();
    assert_eq!(
        alloc.pinned_segments(),
        newest,
        "three, and the oldest two gave way"
    );
    assert_eq!(flagged(&alloc), newest, "each segment's flag says the same");
    let health = alloc.health();
    assert_eq!(health.segments_pinned, 3);
    assert_eq!(
        health.mlock_failures, 0,
        "nothing was locked: nothing was asked"
    );
    assert!(!alloc.mlock_pinned());
    alloc.close().unwrap();

    // the same set after a close and an open
    let alloc = open(&dir, config(3), OpenMode::OpenExisting);
    assert_eq!(alloc.pinned_segments(), newest);
    assert_eq!(flagged(&alloc), newest);
    // and one more segment in use moves it on by one
    let next = one_segment(&alloc);
    let pinned = alloc.pinned_segments();
    assert_eq!(pinned.len(), 3);
    assert!(pinned.contains(&next) && !pinned.contains(&segs[2]));
    alloc.close().unwrap();

    // a smaller budget at the next open: the oldest give way then
    let alloc = open(&dir, config(1), OpenMode::OpenExisting);
    assert_eq!(alloc.pinned_segments(), vec![next]);
    assert_eq!(flagged(&alloc), vec![next]);
    alloc.close().unwrap();

    // no pinned cache: nothing is pinned, and nothing becomes pinned
    let alloc = open(&dir, config(0), OpenMode::OpenExisting);
    assert_eq!(alloc.pinned_segments(), Vec::<u32>::new());
    assert_eq!(flagged(&alloc), Vec::<u32>::new());
    one_segment(&alloc);
    assert_eq!(alloc.health().segments_pinned, 0);
    alloc.close().unwrap();
}

#[test]
fn locking_pinned_segments_into_memory_is_a_switch() {
    let dir = Scratch::new("mlock");
    let alloc = open(&dir, config(2), OpenMode::CreateNew);
    one_segment(&alloc);
    one_segment(&alloc);
    assert_eq!(alloc.pinned_segments().len(), 2);
    alloc.set_mlock_pinned(true);
    assert!(alloc.mlock_pinned());
    // What the process may lock decides how many stay pinned (a segment that
    // cannot be locked is not pinned, and is counted); never more than the budget.
    let after_on = alloc.pinned_segments().len();
    assert!(after_on <= 2);
    one_segment(&alloc);
    assert!(alloc.pinned_segments().len() <= 2);
    assert_eq!(flagged(&alloc), alloc.pinned_segments());
    if alloc.health().mlock_failures == 0 && after_on == 2 {
        assert_eq!(
            alloc.pinned_segments().len(),
            2,
            "locked, and still the budget's two"
        );
    }
    alloc.set_mlock_pinned(false);
    assert!(!alloc.mlock_pinned());
    assert_eq!(
        flagged(&alloc),
        alloc.pinned_segments(),
        "unlocked segments stay pinned"
    );
    alloc.close().unwrap();
}
