//! A session's read-cache queue: `ucc::circular_buffer<ptr_address, 1024 * 256>`
//! in `mapped_memory::session_data`, one for each of the 64 session slots.
//!
//! The session whose read made an object a candidate for the cache pushes the
//! object's address; the compactor pops addresses and moves the objects. One
//! producer (the thread that owns the session) and one consumer (the
//! compactor), so each position has one writer:
//!
//! ```text
//!  [ buf: 262,144 addresses | push_pos (a cache line) | read_pos (a cache line) ]
//! ```
//!
//! The positions count pushes and pops since the store was opened and are
//! masked only when the buffer is indexed. Both are zeroed when a store is
//! opened ([`crate::Allocator`]'s `reset_process_state`): what was queued does
//! not outlive the process, and an object left with its `pending_cache` bit
//! set is a candidate again once the decay has cleared it.
//!
//! A queue belongs to its slot, not to the session that has the slot now: the
//! compactor drains every slot, and an address pushed by a session that has
//! since ended is as good as any.

use super::allocator_state::session_data as sd;
use crate::mapping::MemRegion;
use crate::numbers::PtrAddress;
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};

/// Addresses a queue holds.
pub(crate) const CAPACITY: u64 = 1024 * 256;
const _: () = assert!(CAPACITY as usize * 4 == 1 << 20);
const _: () =
    assert!(sd::RCACHE_QUEUE_SIZE == (CAPACITY as usize * 4) + 2 * super::allocator_state::LINE);

/// The queue of one session slot.
#[derive(Clone, Copy)]
pub(crate) struct RcacheQueue<'a> {
    region: &'a MemRegion,
    /// Where the queue starts in `region`.
    at: usize,
}

impl<'a> RcacheQueue<'a> {
    /// The queue of session slot `session` in the allocator state.
    pub fn of_session(header: &'a MemRegion, session: u32) -> Self {
        debug_assert!((session as usize) < sd::SESSION_CAP);
        RcacheQueue {
            region: header,
            at: sd::RCACHE_QUEUE + session as usize * sd::RCACHE_QUEUE_SIZE,
        }
    }
    /// A queue at `at` of `region` (tests).
    #[cfg(test)]
    pub fn at(region: &'a MemRegion, at: usize) -> Self {
        RcacheQueue { region, at }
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

    /// `try_push`: the producer's. False if the queue is full; the address is
    /// then not queued, and nothing else is done about it.
    #[inline]
    pub fn try_push(&self, address: PtrAddress) -> bool {
        let push = self.push_pos().load(Relaxed);
        let read = self.read_pos().load(Acquire);
        if push.wrapping_sub(read) >= CAPACITY {
            return false;
        }
        // (An atomic store of what the C++ writes as a plain word: the
        // consumer reads it only after the position below is published.)
        self.slot(push).store(address.0, Relaxed);
        self.push_pos().store(push.wrapping_add(1), Release);
        true
    }

    /// `pop(out, max)`: the consumer's. Takes up to `out.len()` addresses, the
    /// oldest first, and returns how many.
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

    /// `reset()`: both positions to zero. At open, before any session exists.
    pub fn reset(&self) {
        self.push_pos().store(0, Relaxed);
        self.read_pos().store(0, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Buffer {
        _words: Vec<u64>,
        region: MemRegion,
    }
    fn buffer() -> Buffer {
        let mut words = vec![0u64; sd::RCACHE_QUEUE_SIZE / 8];
        // SAFETY: the vector is owned by the struct that holds the region and
        // is not resized.
        let region = unsafe { MemRegion::new(words.as_mut_ptr().cast(), sd::RCACHE_QUEUE_SIZE) };
        Buffer {
            _words: words,
            region,
        }
    }

    #[test]
    fn addresses_come_out_in_the_order_they_went_in() {
        let b = buffer();
        let q = RcacheQueue::at(&b.region, 0);
        assert_eq!(q.usage(), 0);
        for n in 1..=5u32 {
            assert!(q.try_push(PtrAddress(n * 10)));
        }
        assert_eq!(q.usage(), 5);
        let mut out = [PtrAddress(0); 3];
        assert_eq!(q.pop(&mut out), 3);
        assert_eq!(out.map(|a| a.0), [10, 20, 30]);
        assert_eq!(q.usage(), 2);
        assert_eq!(q.pop(&mut out), 2);
        assert_eq!(out.map(|a| a.0)[..2], [40, 50]);
        assert_eq!(q.pop(&mut out), 0);
    }

    #[test]
    fn a_full_queue_refuses_and_wraps_once_drained() {
        let b = buffer();
        let q = RcacheQueue::at(&b.region, 0);
        for n in 0..CAPACITY as u32 {
            assert!(q.try_push(PtrAddress(n)));
        }
        assert!(!q.try_push(PtrAddress(7)), "full");
        assert_eq!(q.usage(), CAPACITY);
        let mut out = vec![PtrAddress(0); 1000];
        assert_eq!(q.pop(&mut out), 1000);
        assert_eq!(out[999].0, 999);
        // the next pushes land at the start of the buffer again
        for n in 0..1000u32 {
            assert!(q.try_push(PtrAddress(1_000_000 + n)));
        }
        assert!(!q.try_push(PtrAddress(7)));
        // drain all: the old tail, then what wrapped
        let mut all = vec![PtrAddress(0); CAPACITY as usize];
        assert_eq!(q.pop(&mut all), CAPACITY as usize);
        assert_eq!(all[0].0, 1000);
        assert_eq!(all[CAPACITY as usize - 1001].0, CAPACITY as u32 - 1);
        assert_eq!(all[CAPACITY as usize - 1000].0, 1_000_000);
        assert_eq!(all[CAPACITY as usize - 1].0, 1_000_999);
        q.reset();
        assert_eq!(q.usage(), 0);
    }

    #[test]
    fn one_thread_pushes_while_another_pops() {
        let b = buffer();
        let q = RcacheQueue::at(&b.region, 0);
        const N: u32 = 2_000_000;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut next = 0u32;
                while next < N {
                    if q.try_push(PtrAddress(next)) {
                        next += 1;
                    } else {
                        std::thread::yield_now();
                    }
                }
            });
            let mut expected = 0u32;
            let mut out = vec![PtrAddress(0); 1024];
            while expected < N {
                let n = q.pop(&mut out);
                for a in &out[..n] {
                    assert_eq!(a.0, expected);
                    expected += 1;
                }
                if n == 0 {
                    std::thread::yield_now();
                }
            }
        });
        assert_eq!(q.usage(), 0);
    }
}
