//! Deferred release: the C++ release thread and its queues
//! (`allocator::release_loop`, `allocator_session::release` /
//! `final_release`, `post_release`, `drain_releases_stopped`).
//!
//! # The rules, as in the C++
//!
//! 1. **A shared reference is one decrement** that never takes the count to
//!    zero ([`crate::ControlBlock::release_if_shared`]).
//! 2. **The count reaches zero only under the destroyer's read lock.** The
//!    compactor treats a count of zero as already freed and recycles the
//!    segment; a destroy that then read the object would read another tree's
//!    bytes as a node and release references that are not its own. So the
//!    holder of the only reference either hands it on untouched (a queue
//!    entry owns it, the count stays 1) or takes the read lock and only then
//!    decrements.
//! 3. **A releaser destroys at most [`INLINE_DESTROY_BUDGET`] objects** per
//!    top-level release; the root of each dead subtree left over is queued.
//!    A copy-on-write path is a handful of nodes, so the common release is
//!    finished at once while its pages are hot; only a large drop spills.
//! 4. **A session marked `defer_destroy` (a reader's) queues every
//!    last-reference release**: a reader that drops a snapshot never runs
//!    the dead lineage's teardown.
//! 5. **A full queue never blocks or fails the releaser**: it destroys.
//! 6. **The release thread takes its read lock per entry**, so the compactor
//!    can recycle segments between entries, and at most 1,024 entries of a
//!    queue per pass, the 64 queues in turn.
//! 7. **What is popped is finished**: the stop flag is looked at between
//!    passes only. A close applies everything still queued, on the closing
//!    thread, before the store's files are closed.
//! 8. **Nothing queued outlives the process**: an open zeroes the queues, and
//!    after an unclean stop recovery rebuilds the counts by reachability.
//!
//! # What is different from the C++
//!
//! * A cascade is a loop over a work list, not a recursion (it was so before
//!   this module): the budget counts the same thing, objects destroyed.
//! * Nothing is queued while no release thread runs (a store opened without
//!   its background threads): the releaser then destroys everything itself,
//!   as it did before.
//! * The release thread does not sleep between passes that found work; idle,
//!   it waits 100 µs, then twice as long each idle pass, up to 10 ms. Nobody
//!   wakes it: a releaser makes no system call.
//! * The two branches of `final_release` that the C++ takes silently (the
//!   count was above one; the location is null) are counted
//!   ([`ReleaseStats`]).
//! * The counters of this module are always on and are part of the health
//!   figures.

use crate::allocator::Allocator;
use crate::allocator_session::AllocatorSession;
use crate::numbers::PtrAddress;
use crate::segment_thread::ThreadControl;
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use core::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// `inline_destroy_budget`: objects a releaser destroys itself per top-level
/// release before it hands the rest to the release thread.
pub const INLINE_DESTROY_BUDGET: u32 = 256;
/// Entries taken from one queue per pass.
const BATCH: usize = 1024;
const IDLE_SLEEP_MIN: Duration = Duration::from_micros(100);
const IDLE_SLEEP_MAX: Duration = Duration::from_millis(10);

/// What the releasers and the release thread share, in process memory.
#[derive(Default)]
pub(crate) struct ReleaseState {
    /// A release thread is consuming the queues: releasers may queue.
    pub running: AtomicBool,
    /// `_post_release_q`: references given up by a thread with no session.
    posted: Mutex<Vec<PtrAddress>>,
    /// `_post_release_pending`: posted, not yet applied.
    posted_pending: AtomicU64,
    /// `_release_in_flight`: popped from a queue, not yet finished.
    in_flight: AtomicU64,
    /// `_release_steps`: bumped at each pop and each finished entry, so that a
    /// reader of the three figures above can tell that they belong together.
    steps: AtomicU64,
    // ── counters (since the store was opened) ──
    queued: AtomicU64,
    queue_full: AtomicU64,
    posted_total: AtomicU64,
    destroyed_inline: AtomicU64,
    destroyed_background: AtomicU64,
    entries_applied: AtomicU64,
    entries_still_shared: AtomicU64,
    entries_without_location: AtomicU64,
    errors: AtomicU64,
    passes: AtomicU64,
    idle_passes: AtomicU64,
    busy_nanos: AtomicU64,
}

/// The release counters, since the store was opened by this process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReleaseStats {
    /// Whether a release thread is running (nothing is queued without one).
    pub thread_running: bool,
    /// References waiting: queued, posted, or popped and not yet finished.
    pub pending: u64,
    /// Last references handed to a session's queue (a reader's every one; a
    /// writer's past its inline budget).
    pub queued: u64,
    /// Times a queue was full and the releaser destroyed the object itself.
    pub queue_full: u64,
    /// Last references given up without a session (a shared tree dropped).
    pub posted: u64,
    /// Objects destroyed by the thread that released them.
    pub destroyed_inline: u64,
    /// Objects destroyed by the release thread (or by a close, for what was
    /// still queued).
    pub destroyed_background: u64,
    /// Queue entries the release thread has finished.
    pub entries_applied: u64,
    /// Entries whose object turned out to be shared when its turn came (the
    /// C++ returns silently; it is not expected: a queued reference was the
    /// only one).
    pub entries_still_shared: u64,
    /// Entries whose control block had no location (the C++ skips the destroy
    /// silently; not expected).
    pub entries_without_location: u64,
    /// Releases that failed where there was no caller to tell: on the release
    /// thread, or of a reference that was dropped. A reference released twice
    /// shows here (the count was already zero); the C++ stops the process.
    /// Never expected: a test asserts it is 0.
    pub release_errors: u64,
    /// Passes of the release thread over the queues, and how many of them
    /// found nothing.
    pub passes: u64,
    pub idle_passes: u64,
    /// Time the release thread spent in passes that found work, nanoseconds
    /// (wall time: what it waits for the operating system to page in is in
    /// it).
    pub busy_nanos: u64,
}

impl ReleaseState {
    pub(crate) fn note_queued(&self) {
        self.queued.fetch_add(1, Relaxed);
    }
    pub(crate) fn note_queue_full(&self) {
        self.queue_full.fetch_add(1, Relaxed);
    }
    pub(crate) fn note_destroyed(&self, count: u64, background: bool) {
        if count != 0 {
            if background {
                &self.destroyed_background
            } else {
                &self.destroyed_inline
            }
            .fetch_add(count, Relaxed);
        }
    }
    pub(crate) fn note_still_shared(&self) {
        self.entries_still_shared.fetch_add(1, Relaxed);
    }
    pub(crate) fn note_without_location(&self) {
        self.entries_without_location.fetch_add(1, Relaxed);
    }
    pub(crate) fn note_error(&self) {
        self.errors.fetch_add(1, Relaxed);
    }
    /// `post_release(adr)`.
    pub(crate) fn post(&self, address: PtrAddress) {
        let mut posted = self.posted.lock().unwrap_or_else(|e| e.into_inner());
        posted.push(address);
        self.posted_pending.fetch_add(1, Release);
        self.posted_total.fetch_add(1, Relaxed);
    }
    /// The counters; `queued_now` is the sum of the queues' usage.
    pub(crate) fn stats(&self, queued_now: impl Fn() -> u64) -> ReleaseStats {
        ReleaseStats {
            thread_running: self.running.load(Relaxed),
            pending: self.pending(queued_now),
            queued: self.queued.load(Relaxed),
            queue_full: self.queue_full.load(Relaxed),
            posted: self.posted_total.load(Relaxed),
            destroyed_inline: self.destroyed_inline.load(Relaxed),
            destroyed_background: self.destroyed_background.load(Relaxed),
            entries_applied: self.entries_applied.load(Relaxed),
            entries_still_shared: self.entries_still_shared.load(Relaxed),
            entries_without_location: self.entries_without_location.load(Relaxed),
            release_errors: self.errors.load(Relaxed),
            passes: self.passes.load(Relaxed),
            idle_passes: self.idle_passes.load(Relaxed),
            busy_nanos: self.busy_nanos.load(Relaxed),
        }
    }
    /// `total_pending_releases()`: 0 means nothing deferred is queued or being
    /// destroyed. The in-flight figure is published before the pop it stands
    /// for and the step counter says whether the sum was read while the
    /// release thread moved an entry from one figure to another.
    pub(crate) fn pending(&self, queued_now: impl Fn() -> u64) -> u64 {
        loop {
            let step = self.steps.load(Acquire);
            let total =
                self.in_flight.load(Acquire) + self.posted_pending.load(Acquire) + queued_now();
            if total != 0 || self.steps.load(Acquire) == step {
                return total;
            }
        }
    }
}

/// `apply_posted_releases`: the references given up without a session, through
/// `ses`. True when there were any.
fn apply_posted(alloc: &Allocator, ses: &mut AllocatorSession<'_>) -> bool {
    let state = alloc.release_state();
    let posted = std::mem::take(&mut *state.posted.lock().unwrap_or_else(|e| e.into_inner()));
    for &address in &posted {
        // a shared one is a decrement; a last one is destroyed up to the
        // budget and the rest goes to this session's own queue
        if ses.release(address).is_err() {
            state.note_error();
        }
        ses.release_read_lock();
        state.steps.fetch_add(1, Release);
        state.posted_pending.fetch_sub(1, Release);
    }
    !posted.is_empty()
}

/// One pass over the posted list and the 64 queues, a batch of each. True
/// when anything was found.
fn pass(alloc: &Allocator, ses: &mut AllocatorSession<'_>, ids: &mut [PtrAddress; BATCH]) -> bool {
    let state = alloc.release_state();
    let mut worked = apply_posted(alloc, ses);
    for session in 0..crate::mapped_memory::allocator_state::session_data::SESSION_CAP as u32 {
        let queue = alloc.release_queue(session);
        if queue.usage() == 0 {
            continue; // (nothing to claim: the figures are not touched)
        }
        // claimed BEFORE the pop: a reader of `pending` never sees the entries
        // in neither place
        state.in_flight.store(1, Release);
        state.steps.fetch_add(1, Release);
        let n = queue.pop(ids);
        state.in_flight.store(n as u64, Release);
        for (i, &address) in ids[..n].iter().enumerate() {
            // the read lock for one entry: the compactor recycles between them
            ses.final_release(address);
            ses.release_read_lock();
            state.entries_applied.fetch_add(1, Relaxed);
            // the step first: who sees the lower count sees the step too
            state.steps.fetch_add(1, Release);
            state.in_flight.store((n - i - 1) as u64, Release);
        }
        worked |= n != 0;
    }
    worked
}

/// `allocator::release_loop`.
pub(crate) fn release_loop(alloc: &Allocator, thread: &ThreadControl) {
    let Ok(mut ses) = AllocatorSession::new_of_kind(alloc, crate::SessionKind::Background) else {
        return; // every session number is taken: releasers destroy for themselves
    };
    ses.set_background();
    let state = alloc.release_state();
    state.running.store(true, Release);
    let mut ids = [PtrAddress(0); BATCH];
    let mut sleep = Duration::ZERO;
    while thread.yield_for(sleep) {
        // (a monotonic clock read, not a system call)
        let started = Instant::now();
        let worked = pass(alloc, &mut ses, &mut ids);
        state.passes.fetch_add(1, Relaxed);
        if worked {
            state
                .busy_nanos
                .fetch_add(started.elapsed().as_nanos() as u64, Relaxed);
            sleep = Duration::ZERO;
        } else {
            state.idle_passes.fetch_add(1, Relaxed);
            sleep = if sleep.is_zero() {
                IDLE_SLEEP_MIN
            } else {
                (sleep * 2).min(IDLE_SLEEP_MAX)
            };
        }
    }
    // From here releasers destroy for themselves. What is still queued is
    // applied by the next release thread, or by the close.
    state.running.store(false, Release);
    let _ = ses.finish();
}

/// `drain_releases_stopped`: with no release thread running, applies
/// everything posted or queued, on the calling thread, until a whole pass
/// finds nothing (a teardown can queue more). A clean close must leave
/// nothing behind: the queues are process state and a clean close runs no
/// recovery.
pub(crate) fn drain_stopped(alloc: &Allocator) -> crate::Result<()> {
    let state = alloc.release_state();
    let queued_now = || alloc.release_queued_now();
    if state.pending(queued_now) == 0 {
        return Ok(());
    }
    let mut ses = AllocatorSession::new_of_kind(alloc, crate::SessionKind::Background)?;
    ses.set_background();
    let mut ids = [PtrAddress(0); BATCH];
    while pass(alloc, &mut ses, &mut ids) {}
    ses.finish()
}

/// One reference to an object, owned: the Rust counterpart of the C++
/// `smart_ptr`, so that a reference cannot be kept or lost by accident.
///
/// It is given up one of three ways, and only these:
///
/// * [`OwnedRef::release`], through a session: the fast path (a shared
///   reference is a decrement; the last is destroyed up to the session's
///   inline budget, as [`AllocatorSession::release`] does);
/// * [`OwnedRef::into_raw`]: the reference is handed to something else that
///   owns it from then on (a record of a tree, a root, a queue);
/// * being dropped: the reference is posted to the release thread
///   ([`Allocator::post_release`]). A destructor has no session to release
///   through; posting needs none, so a reference that code forgot, or that
///   an early return or a panic left behind, is still given up. (With no
///   release thread running it waits until one starts or the store is
///   closed, which applies everything posted.)
///
/// Null is the empty tree: it owns nothing and all three do nothing.
#[must_use]
pub struct OwnedRef<'a> {
    alloc: &'a Allocator,
    address: PtrAddress,
}

impl<'a> OwnedRef<'a> {
    /// Takes over a reference to `address` that the caller holds.
    pub fn adopt(alloc: &'a Allocator, address: PtrAddress) -> Self {
        OwnedRef { alloc, address }
    }
    /// The empty tree.
    pub fn null(alloc: &'a Allocator) -> Self {
        OwnedRef {
            alloc,
            address: crate::NULL_PTR_ADDRESS,
        }
    }
    /// The object's address. Reading it gives no ownership: whoever keeps the
    /// address beyond this value's life takes a reference of its own
    /// ([`OwnedRef::retained`]).
    #[inline]
    pub fn address(&self) -> PtrAddress {
        self.address
    }
    pub fn is_null(&self) -> bool {
        self.address.is_null()
    }
    /// One more reference to the same object (C++: a copy of a `smart_ptr`).
    pub fn retained(&self, ses: &AllocatorSession<'a>) -> crate::Result<OwnedRef<'a>> {
        if !self.address.is_null() {
            ses.retain(self.address)?;
        }
        Ok(OwnedRef {
            alloc: self.alloc,
            address: self.address,
        })
    }
    /// Gives the reference up through `ses`, now.
    pub fn release(self, ses: &mut AllocatorSession<'a>) -> crate::Result<()> {
        let address = self.into_raw();
        if address.is_null() {
            Ok(())
        } else {
            ses.release(address)
        }
    }
    /// Hands the reference over: the caller (or what it stores the address
    /// in) owns it from here.
    pub fn into_raw(self) -> PtrAddress {
        let address = self.address;
        std::mem::forget(self);
        address
    }
}
impl Drop for OwnedRef<'_> {
    fn drop(&mut self) {
        // (post_release ignores null and a store opened read-only)
        self.alloc.post_release(self.address);
    }
}
impl core::fmt::Debug for OwnedRef<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "OwnedRef({})", self.address.0)
    }
}
