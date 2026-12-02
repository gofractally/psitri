//! `sal/segment_thread.hpp` and `src/segment_thread.cpp`: a named background
//! thread of the allocator with a stop flag, and its record in the mapped state
//! (`mapped_memory::segment_thread_state`: whether it runs, in which process,
//! and when it last reported being alive).
//!
//! The thread is joined by [`SegmentThread::stop`] and by `Drop`: an allocator's
//! thread does not outlive the value that started it.

use crate::mapping::MemRegion;
use core::sync::atomic::Ordering::{Relaxed, Release};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicI64};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// `segment_thread_state`: `{ atomic<bool> running; atomic<int> pid;
/// atomic<int64_t> start_time_ms; atomic<int64_t> last_alive_time_ms; }`.
#[derive(Clone, Copy)]
struct ThreadState {
    h: MemRegion,
    at: usize,
}
impl ThreadState {
    /// `running` (`std::atomic<bool>`): read and written as the byte it is, so
    /// that a header no owner wrote cannot be read as a `bool` that is neither.
    fn running(&self) -> &core::sync::atomic::AtomicU8 {
        self.h.atomic_u8(self.at)
    }
    fn pid(&self) -> &AtomicI32 {
        let word = self.h.atomic_u32(self.at + 4);
        // SAFETY: AtomicI32 and AtomicU32 have the same layout.
        unsafe { &*(word as *const core::sync::atomic::AtomicU32 as *const AtomicI32) }
    }
    fn time(&self, offset: usize) -> &AtomicI64 {
        let word = self.h.atomic_u64(self.at + offset);
        // SAFETY: AtomicI64 and AtomicU64 have the same layout.
        unsafe { &*(word as *const core::sync::atomic::AtomicU64 as *const AtomicI64) }
    }
}

fn wall_clock_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// What the thread's function gets: the stop flag and the heartbeat.
pub(crate) struct ThreadControl {
    stop: AtomicBool,
    wake: (Mutex<()>, Condvar),
    state: ThreadState,
}
impl ThreadControl {
    /// `get_stop_flag()`.
    pub(crate) fn stopping(&self) -> bool {
        self.stop.load(Relaxed)
    }
    /// `yield(time)`: reports being alive, sleeps for `time` (or until the thread
    /// is told to stop) and returns whether to go on.
    pub(crate) fn yield_for(&self, time: Duration) -> bool {
        self.state.time(16).store(wall_clock_ms(), Release);
        if self.stopping() {
            return false;
        }
        if !time.is_zero() {
            let guard = self.wake.0.lock().unwrap_or_else(|e| e.into_inner());
            if !self.stopping() {
                let _ = self.wake.1.wait_timeout(guard, time);
            }
        }
        !self.stopping()
    }
}

/// `sal::segment_thread`.
pub(crate) struct SegmentThread {
    control: Arc<ThreadControl>,
    handle: Option<JoinHandle<()>>,
}
impl SegmentThread {
    /// `start()`: runs `work` on a new thread named `name`, with its record at
    /// `state_offset` of the `header` file. The record of an earlier owner (one
    /// that died with `running` set) is taken over: the exclusive lock on the
    /// store's files says no other process runs the thread.
    pub(crate) fn start(
        name: &str,
        header: MemRegion,
        state_offset: usize,
        work: impl FnOnce(&ThreadControl) + Send + 'static,
    ) -> std::io::Result<SegmentThread> {
        let state = ThreadState {
            h: header,
            at: state_offset,
        };
        let now = wall_clock_ms();
        state.time(8).store(now, Release);
        state.time(16).store(now, Release);
        state.pid().store(std::process::id() as i32, Release);
        state.running().store(1, Release);
        let control = Arc::new(ThreadControl {
            stop: AtomicBool::new(false),
            wake: (Mutex::new(()), Condvar::new()),
            state,
        });
        let in_thread = Arc::clone(&control);
        let spawned = std::thread::Builder::new()
            .name(name.chars().take(15).collect())
            .spawn(move || {
                work(&in_thread);
                in_thread.state.running().store(0, Release);
                in_thread.state.pid().store(0, Release);
            });
        match spawned {
            Ok(handle) => Ok(SegmentThread {
                control,
                handle: Some(handle),
            }),
            Err(e) => {
                state.running().store(0, Release);
                state.pid().store(0, Release);
                Err(e)
            }
        }
    }
    /// `stop()`: tells the thread to stop and waits for it. Returns whether the
    /// thread's function returned (false: it panicked).
    pub(crate) fn stop(&mut self) -> bool {
        let Some(handle) = self.handle.take() else {
            return true;
        };
        self.control.stop.store(true, Release);
        {
            // (the lock orders this notify after a `yield_for` that has checked the
            // flag and not yet begun to wait)
            let _guard = self
                .control
                .wake
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.control.wake.1.notify_all();
        }
        let ok = handle.join().is_ok();
        self.control.state.running().store(0, Release);
        self.control.state.pid().store(0, Release);
        ok
    }
    /// Whether the thread has returned (or was stopped).
    pub(crate) fn finished(&self) -> bool {
        self.handle.as_ref().is_none_or(|h| h.is_finished())
    }
}
impl Drop for SegmentThread {
    fn drop(&mut self) {
        self.stop();
    }
}
