//! The read cache's controller holds the promotion rate at the budget.
//!
//! A store of small objects spread over several segments is read by two
//! sessions at a fixed pace (a clock, not the machine's speed, sets the read
//! rate), nine reads in ten from a hot set of one object in a hundred, with
//! the background threads running: the compactor promotes what the readers
//! queue and ticks the controller, the sweep clears the marks once per window.
//! The controller is started far from where it belongs, once with every draw
//! winning (difficulty 0) and once with next to none winning, and the test
//! watches the rate of `policy_satisfied_bytes` (what the controller steers)
//! once a second.
//!
//! # What is asserted, and why those numbers
//!
//! The target is budget / window = 64 MiB / 16 s = 4 MiB a second. The update
//! interval is window / 64 held to 1..5 s: one second here.
//!
//! * **It settles within 24 seconds.** An update moves the gap (the width of
//!   the winning range, of 2^64) by no more than a factor of four down or
//!   eight up. From any gap to any other is therefore at most 64 / 3 = 22
//!   updates going up, a second each, and at most 32 going down, which come
//!   as fast as the interval's bytes arrive (an update is due early once they
//!   have). 22 seconds, and two for the sampling's own grain. "Settled" is
//!   the first of three consecutive seconds within a factor of two of the
//!   target.
//! * **It stays: over the next window (16 s) the mean rate is within 20 % of
//!   the target and no second is outside a factor of two.** The controller
//!   scales the gap by expected / actual once a second, which on a load whose
//!   yield is proportional to the gap corrects the whole error in one update;
//!   what is left is the noise of one second's measurement and the lag of the
//!   marks set under the previous gap. A controller that hunts shows as
//!   seconds at the clamps (a quarter of the target, or eight times it): a
//!   factor of two is well inside those and well outside one second's noise
//!   (some 32,000 objects a second at the target).
//!
//! The figures of every second are printed (run with `--nocapture`).
use sal::{
    Allocator, AllocatorSession, DestroyContext, HeaderType, Object, ObjectTypeOps, OpenMode,
    PtrAddress, RecoveryContext, Result, RuntimeConfig, SyncType,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MIB: u64 = 1 << 20;
/// Two pinned segments.
const BUDGET_MB: u64 = 64;
const WINDOW_SEC: u64 = 16;
/// 4 MiB a second.
const TARGET_BPS: f64 = (BUDGET_MB * MIB / WINDOW_SEC) as f64;
/// Nearly four segments of one-line objects.
const OBJECTS: u32 = 1_000_000;
const OBJECT_SIZE: usize = 128;
/// One object in `HOT_EVERY` is hot: scattered over every segment.
const HOT_EVERY: u32 = 100;
const READERS: u64 = 2;
/// Each reader: this many reads every millisecond (half a million a second).
const READS_PER_TICK: u64 = 500;
const SETTLE_LIMIT_SEC: usize = 24;
const MEASURED_SEC: usize = WINDOW_SEC as usize;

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

/// The store, its threads and its directory: stopped, closed and removed
/// when dropped, whatever the test's outcome.
struct Store {
    dir: PathBuf,
    alloc: Option<Arc<Allocator>>,
    threads: Option<sal::BackgroundThreads>,
    stop: Arc<AtomicBool>,
    readers: Vec<std::thread::JoinHandle<()>>,
}
impl Store {
    fn new(name: &str) -> Store {
        let dir =
            std::env::temp_dir().join(format!("sal-rc-converge-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = RuntimeConfig {
            enable_read_cache: 1,
            read_cache_window_sec: WINDOW_SEC,
            max_pinned_cache_size_mb: BUDGET_MB,
            ..RuntimeConfig::default()
        };
        let alloc =
            Allocator::open_read_write(&dir, cfg, OpenMode::CreateNew, Box::new(Plain)).unwrap();
        Store {
            dir,
            alloc: Some(Arc::new(alloc)),
            threads: None,
            stop: Arc::new(AtomicBool::new(false)),
            readers: Vec::new(),
        }
    }
    fn alloc(&self) -> &Arc<Allocator> {
        self.alloc.as_ref().unwrap()
    }
    /// Stops the readers and the background threads. False when a thread had
    /// panicked.
    fn stop(&mut self) -> bool {
        self.stop.store(true, Relaxed);
        let mut ok = true;
        for reader in self.readers.drain(..) {
            ok &= reader.join().is_ok();
        }
        if let Some(mut threads) = self.threads.take() {
            ok &= threads.stop();
        }
        ok
    }
}
impl Drop for Store {
    fn drop(&mut self) {
        self.stop();
        if let Some(alloc) = self.alloc.take() {
            if let Ok(alloc) = Arc::try_unwrap(alloc) {
                let _ = alloc.close();
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn rng(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// One second of the run.
#[derive(Clone, Copy, Debug)]
struct Second {
    /// `policy_satisfied_bytes` a second: what the controller steers.
    satisfied_bps: f64,
    /// Of those, bytes moved (the rest was found hot and young, and counted).
    moved_bps: f64,
    reads_per_sec: f64,
    /// The chance that a read of a one-line object wins the draw.
    win_probability: f64,
    backlog: u64,
}

struct Outcome {
    seconds: Vec<Second>,
    /// The first of three consecutive seconds within a factor of two.
    settled_at: Option<usize>,
    threads_ok: bool,
}
impl Outcome {
    fn measured(&self) -> &[Second] {
        let from = self.settled_at.unwrap_or(self.seconds.len());
        &self.seconds[from..self.seconds.len().min(from + MEASURED_SEC)]
    }
    fn mean_bps(&self) -> f64 {
        let m = self.measured();
        m.iter().map(|s| s.satisfied_bps).sum::<f64>() / m.len().max(1) as f64
    }
}

fn in_band(bps: f64) -> bool {
    (TARGET_BPS / 2.0..=TARGET_BPS * 2.0).contains(&bps)
}

/// Runs the load from `start_difficulty` until it has settled and been
/// measured for a window, or until the settle limit has passed.
fn run(name: &str, start_difficulty: u64) -> Outcome {
    let mut store = Store::new(name);
    let addresses: Arc<Vec<PtrAddress>> = {
        let alloc = store.alloc();
        let mut ses = AllocatorSession::new(alloc).unwrap();
        let all = (0..OBJECTS)
            .map(|i| {
                ses.alloc(HeaderType(5), OBJECT_SIZE, &[], |bytes, _| {
                    bytes[sal::AllocHeader::SIZE..].fill(i as u8)
                })
                .unwrap()
            })
            .collect();
        ses.sync(SyncType::None, &[]).unwrap();
        ses.finish().unwrap();
        Arc::new(all)
    };
    store.threads = Some(Allocator::start_background_threads(store.alloc()).unwrap());
    store.alloc().set_read_cache_difficulty(start_difficulty);

    let reads = Arc::new(AtomicU64::new(0));
    for n in 0..READERS {
        let (alloc, stop, reads, addresses) = (
            store.alloc().clone(),
            store.stop.clone(),
            reads.clone(),
            addresses.clone(),
        );
        store.readers.push(std::thread::spawn(move || {
            let mut ses = AllocatorSession::new(&alloc).unwrap();
            let mut s = 0x5EED_0000 + n;
            let tick = Duration::from_millis(1);
            let mut due = Instant::now();
            while !stop.load(Relaxed) {
                for _ in 0..READS_PER_TICK {
                    let r = rng(&mut s);
                    let i = if r % 10 != 0 {
                        ((r >> 8) % (OBJECTS / HOT_EVERY) as u64) as u32 * HOT_EVERY
                    } else {
                        ((r >> 8) % OBJECTS as u64) as u32
                    };
                    let object = ses.resolve(addresses[i as usize]).unwrap();
                    assert_eq!(object.bytes()[sal::AllocHeader::SIZE], i as u8);
                }
                ses.release_read_lock();
                reads.fetch_add(READS_PER_TICK, Relaxed);
                // the clock sets the pace; a reader that fell behind (a busy
                // machine) does not make up more than a tenth of a second
                due += tick;
                let now = Instant::now();
                if due > now {
                    std::thread::sleep(due - now);
                } else if now - due > Duration::from_millis(100) {
                    due = now;
                }
            }
            ses.finish().unwrap();
        }));
    }

    let alloc = store.alloc().clone();
    let mut seconds: Vec<Second> = Vec::new();
    let mut settled_at = None;
    let (mut last_time, mut last_totals, mut last_reads) = (
        Instant::now(),
        alloc.read_cache_totals(),
        reads.load(Relaxed),
    );
    println!(
        "{name}: target {:.3} MiB/s; sec  satisfied MiB/s  moved MiB/s  reads/s  P(win)  backlog",
        TARGET_BPS / MIB as f64
    );
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let (now, totals, read) = (
            Instant::now(),
            alloc.read_cache_totals(),
            reads.load(Relaxed),
        );
        let dt = (now - last_time).as_secs_f64();
        let second = Second {
            satisfied_bps: (totals.policy_satisfied_bytes - last_totals.policy_satisfied_bytes)
                as f64
                / dt,
            moved_bps: (totals.promoted_bytes - last_totals.promoted_bytes) as f64 / dt,
            reads_per_sec: (read - last_reads) as f64 / dt,
            win_probability: (u64::MAX - alloc.read_cache_difficulty()) as f64 / u64::MAX as f64,
            backlog: alloc.read_cache_backlog(),
        };
        (last_time, last_totals, last_reads) = (now, totals, read);
        println!(
            "{name}: {:>3} {:>9.3} {:>9.3} {:>9.0} {:>10.3e} {:>7}",
            seconds.len(),
            second.satisfied_bps / MIB as f64,
            second.moved_bps / MIB as f64,
            second.reads_per_sec,
            second.win_probability,
            second.backlog
        );
        seconds.push(second);
        let n = seconds.len();
        if settled_at.is_none()
            && n >= 3
            && seconds[n - 3..].iter().all(|s| in_band(s.satisfied_bps))
        {
            settled_at = Some(n - 3);
        }
        match settled_at {
            Some(at) if n >= at + MEASURED_SEC => break,
            None if n >= SETTLE_LIMIT_SEC + 3 => break,
            _ => {}
        }
    }
    drop(alloc);
    let threads_ok = store.stop();
    let outcome = Outcome {
        seconds,
        settled_at,
        threads_ok,
    };
    match outcome.settled_at {
        Some(at) => println!(
            "{name}: settled at second {at}; over the next {} s: mean {:.3} MiB/s ({:+.1} % of the target), least {:.3}, most {:.3}",
            outcome.measured().len(),
            outcome.mean_bps() / MIB as f64,
            (outcome.mean_bps() / TARGET_BPS - 1.0) * 100.0,
            outcome.measured().iter().map(|s| s.satisfied_bps).fold(f64::MAX, f64::min) / MIB as f64,
            outcome.measured().iter().map(|s| s.satisfied_bps).fold(0.0, f64::max) / MIB as f64,
        ),
        None => println!("{name}: did not settle in {} s", outcome.seconds.len()),
    }
    outcome
}

fn assert_converged(name: &str, outcome: &Outcome) {
    assert!(outcome.threads_ok, "{name}: a thread panicked");
    let Some(at) = outcome.settled_at else {
        panic!("{name}: the rate did not settle within {SETTLE_LIMIT_SEC} s of the target");
    };
    assert!(
        at <= SETTLE_LIMIT_SEC,
        "{name}: settled only at second {at}"
    );
    let mean = outcome.mean_bps();
    assert!(
        (mean / TARGET_BPS - 1.0).abs() <= 0.20,
        "{name}: mean {:.3} MiB/s over the window against a target of {:.3}",
        mean / MIB as f64,
        TARGET_BPS / MIB as f64
    );
    for (i, s) in outcome.measured().iter().enumerate() {
        assert!(
            in_band(s.satisfied_bps),
            "{name}: second {} at {:.3} MiB/s is outside a factor of two of the target",
            at + i,
            s.satisfied_bps / MIB as f64
        );
    }
}

#[test]
fn from_every_draw_winning_the_rate_settles_at_the_budget() {
    let name = "from-too-low";
    let outcome = run(name, 0);
    assert_converged(name, &outcome);
}

#[test]
fn from_next_to_no_draw_winning_the_rate_settles_at_the_budget() {
    // a gap of 2^40 of 2^64: one read in sixteen million wins
    let name = "from-too-high";
    let outcome = run(name, u64::MAX - (1 << 40));
    assert_converged(name, &outcome);
}
