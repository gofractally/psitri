//! A session's release queue: `ucc::circular_buffer<ptr_address, 1024 * 32>`
//! in `mapped_memory::session_data`, one for each of the 64 session slots.
//!
//! The session that holds the only reference to an object and does not
//! destroy it itself (a reader always; a writer past its inline budget)
//! pushes the object's address, **with the count still 1**: the queue entry
//! owns the reference. The release thread pops addresses and destroys the
//! objects under its own read lock. One producer (the thread that owns the
//! session) and one consumer (the release thread; after it has stopped, the
//! closing thread), so each position has one writer:
//!
//! ```text
//!  [ buf: 32,768 addresses | push_pos (a cache line) | read_pos (a cache line) ]
//! ```
//!
//! The positions are zeroed when a store is opened: what was queued does not
//! outlive the process. A clean close applies every entry first; after an
//! unclean one, recovery rebuilds the counts from what the roots reach.

use super::allocator_state::session_data as sd;
use crate::mapping::MemRegion;
use crate::numbers::PtrAddress;
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};

/// Addresses a queue holds.
pub(crate) const CAPACITY: u64 = 1024 * 32;
const _: () =
    assert!(sd::RELEASE_QUEUE_SIZE == (CAPACITY as usize * 4) + 2 * super::allocator_state::LINE);

/// The queue of one session slot.
#[derive(Clone, Copy)]
pub(crate) struct ReleaseQueue<'a> {
    region: &'a MemRegion,
    at: usize,
}

impl<'a> ReleaseQueue<'a> {
    pub fn of_session(header: &'a MemRegion, session: u32) -> Self {
        debug_assert!((session as usize) < sd::SESSION_CAP);
        ReleaseQueue {
            region: header,
            at: sd::RELEASE_QUEUE + session as usize * sd::RELEASE_QUEUE_SIZE,
        }
    }
    #[inline]
    fn push_pos(&self) -> &core::sync::atomic::AtomicU64 {
        self.region
            .atomic_u64(self.at + sd::positions(CAPACITY as usize * 4).0)
    }
    #[inline]
    fn read_pos(&self) -> &core::sync::atomic::AtomicU64 {
        self.region
            .atomic_u64(self.at + sd::positions(CAPACITY as usize * 4).1)
    }
    #[inline]
    fn slot(&self, pos: u64) -> &core::sync::atomic::AtomicU32 {
        self.region
            .atomic_u32(self.at + ((pos & (CAPACITY - 1)) as usize) * 4)
    }
    /// `try_push`: the producer's. False if the queue is full (the caller
    /// then destroys the object itself: it never waits and never fails).
    #[inline]
    pub fn try_push(&self, address: PtrAddress) -> bool {
        let push = self.push_pos().load(Relaxed);
        let read = self.read_pos().load(Acquire);
        if push.wrapping_sub(read) >= CAPACITY {
            return false;
        }
        self.slot(push).store(address.0, Relaxed);
        self.push_pos().store(push.wrapping_add(1), Release);
        true
    }
    /// `pop(out, max)`: the consumer's. Up to `out.len()` addresses, the
    /// oldest first; returns how many.
    pub fn pop(&self, out: &mut [PtrAddress]) -> usize {
        let read = self.read_pos().load(Relaxed);
        let push = self.push_pos().load(Acquire);
        let n = (push.wrapping_sub(read)).min(out.len() as u64) as usize;
        for (i, slot) in out.iter_mut().take(n).enumerate() {
            *slot = PtrAddress(self.slot(read.wrapping_add(i as u64)).load(Relaxed));
        }
        self.read_pos().store(read.wrapping_add(n as u64), Relaxed);
        n
    }
    /// `usage()`: addresses waiting.
    pub fn usage(&self) -> u64 {
        let read = self.read_pos().load(Acquire);
        let push = self.push_pos().load(Acquire);
        push.wrapping_sub(read)
    }
}
