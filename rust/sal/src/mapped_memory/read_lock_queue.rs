//! `sal/mapped_memory/read_lock_queue.hpp`: the read lock of a session and the
//! queue of segments the compactor has emptied.
//!
//! A segment the compactor has moved every live object out of cannot be reused
//! while a session may still be reading the old copies: a session that loaded a
//! control block before the object was redirected holds a pointer into the old
//! segment. So the compactor pushes the emptied segment onto a queue, and a
//! session, before it dereferences anything, records the queue's end position as
//! it knows it (`lock`); when it is done it records "infinity" (`unlock`). The
//! provider may reuse the queued segments below the smallest recorded position:
//! every session that could have seen them has unlocked since.
//!
//! ```text
//!  |-------A----R1--R2---E-------------|
//!   A = read position (next segment the provider takes)
//!   E = push position (where the compactor pushes)
//!   R = positions sessions hold;  reusable = [A, min R)
//! ```
//!
//! The lock of session `i` is one 64-bit atomic on a cache line of its own
//! (`session_rlock`): the high half is the queue's end as the compactor last
//! broadcast it, the low half the position the session holds (all ones: none).
//! Each half is written by one party, and both write with a 64-bit `fetch_add`
//! of the difference (`ucc::set_low_bits`, `ucc::set_high_bits`), never with a
//! 32-bit store into half of the word: the carry out of the low half cannot
//! happen (the difference is added as a sign-extended 64-bit number whose
//! effect on the low half is exact and on the high half zero, because the low
//! half goes from one 32-bit value to another).

use super::allocator_state::read_lock_queue as rlq;
use crate::mapping::MemRegion;
use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};

/// `ucc::set_low_bits`: makes the low half of `word` equal `value` by adding the
/// difference to the whole word. Only the owner of the low half calls it.
#[inline]
pub(crate) fn set_low_bits(word: &AtomicU64, value: u32) {
    let cur = word.load(Acquire);
    let diff = (value as i64).wrapping_sub((cur as u32) as i64);
    // SeqCst where the C++ has release: see `ControlBlock::load` for the four
    // operations that must be in one order. Same instruction class (an atomic add).
    word.fetch_add(diff as u64, SeqCst);
}
/// `ucc::set_high_bits`: the same for the high half (the compactor's side).
#[inline]
pub(crate) fn set_high_bits(word: &AtomicU64, value: u32) {
    let cur = word.load(Acquire);
    let diff = value.wrapping_sub((cur >> 32) as u32) as u64;
    word.fetch_add(diff << 32, Release);
}

/// `session_rlock::lock()`: the low half takes the end position last broadcast.
#[inline]
pub(crate) fn lock(word: &AtomicU64) {
    let high = (word.load(Relaxed) >> 32) as u32;
    set_low_bits(word, high);
}
/// `session_rlock::unlock()`.
#[inline]
pub(crate) fn unlock(word: &AtomicU64) {
    set_low_bits(word, u32::MAX);
}

/// `mapped_memory::read_lock_queue`, as it lies in the `header` file.
#[derive(Clone, Copy)]
pub(crate) struct ReadLockQueue {
    h: MemRegion,
}
impl ReadLockQueue {
    pub(crate) fn new(header: MemRegion) -> Self {
        ReadLockQueue { h: header }
    }
    /// `get_session_lock(session)`.
    #[inline(always)]
    pub(crate) fn session_lock(&self, session: u32) -> &AtomicU64 {
        debug_assert!(session < 64);
        self.h
            .atomic_u64(rlq::SESSION_LOCKS + session as usize * rlq::SESSION_LOCK_STRIDE)
    }
    fn push_pos(&self) -> &AtomicU64 {
        self.h.atomic_u64(rlq::RECYCLED_PUSH_POS)
    }
    fn read_pos(&self) -> &AtomicU64 {
        self.h.atomic_u64(rlq::RECYCLED_READ_POS)
    }
    /// `broadcast_end_ptr`.
    fn broadcast_end_ptr(&self, end: u32) {
        for i in 0..64 {
            set_high_bits(self.session_lock(i), end);
        }
    }
    /// `push_recycled_segment(seg)`: one pusher (the compactor). False when the
    /// queue is full (the C++ throws; its compactor checks `available_to_push`
    /// nowhere either, and 1,024 emptied segments waiting for readers has not
    /// been seen).
    pub(crate) fn push_recycled_segment(&self, seg: u32) -> bool {
        let push = self.push_pos().load(Relaxed);
        let read = self.read_pos().load(Acquire);
        if push.wrapping_sub(read) >= rlq::RECYCLED_CAPACITY as u64 {
            return false;
        }
        self.h
            .atomic_u32(rlq::RECYCLED_BUF + 4 * (push as usize % rlq::RECYCLED_CAPACITY))
            .store(seg, Relaxed);
        self.push_pos().store(push + 1, Release);
        self.broadcast_end_ptr((push + 1) as u32);
        true
    }
    /// `available_to_pop()`: how many queued segments no session can still be
    /// reading: those between the read position and the smallest position a
    /// session holds.
    pub(crate) fn available_to_pop(&self) -> u32 {
        let mut min_read_pos = self.push_pos().load(Acquire) as u32;
        let pop_pos = self.read_pos().load(Acquire) as u32;
        if min_read_pos == pop_pos {
            return 0;
        }
        for i in 0..64 {
            // SeqCst: see `ControlBlock::load`.
            let cur = self.session_lock(i).load(SeqCst) as u32;
            min_read_pos = min_read_pos.min(cur);
        }
        // A session can hold a position behind the pop position (it copied an end
        // it was told and the queue moved on before it stored it): it needs
        // nothing of what was popped, but its position must not be subtracted as
        // if it were ahead. Signed, the difference is negative: until that session
        // unlocks, nothing more is handed out.
        let available = min_read_pos.wrapping_sub(pop_pos) as i32;
        if available > 0 {
            available as u32
        } else {
            0
        }
    }
    /// Whether any pushed segment is still in the queue (not yet popped by the
    /// provider). 0 after a successful recycle.
    pub(crate) fn has_queued_segments(&self) -> bool {
        self.push_pos().load(Acquire) != self.read_pos().load(Acquire)
    }
    /// `pop_recycled_segments`: takes up to `out.len()` segments off the queue;
    /// one popper at a time (the allocator's provider mutex).
    pub(crate) fn pop_recycled_segments(&self, out: &mut [u32]) -> usize {
        let read = self.read_pos().load(Relaxed);
        let push = self.push_pos().load(Acquire);
        let n = (push.wrapping_sub(read) as usize).min(out.len());
        for (i, slot) in out.iter_mut().enumerate().take(n) {
            *slot = self
                .h
                .atomic_u32(rlq::RECYCLED_BUF + 4 * ((read as usize + i) % rlq::RECYCLED_CAPACITY))
                .load(Relaxed);
        }
        self.read_pos().store(read + n as u64, Release);
        n
    }
    /// `reset_all_session_locks()`: no session of an earlier owner is alive.
    pub(crate) fn reset_all_session_locks(&self) {
        let end = self.push_pos().load(Relaxed) as u32;
        for i in 0..64 {
            unlock(self.session_lock(i));
        }
        self.broadcast_end_ptr(end);
    }
    /// `reset_recycled_segments()`: forgets what is queued (recovery recomputes
    /// the segments' states from the segments). The positions stay where they are.
    pub(crate) fn reset_recycled_segments(&self) {
        let mut discard = [0u32; 64];
        while self.pop_recycled_segments(&mut discard) != 0 {}
        self.broadcast_end_ptr(self.push_pos().load(Relaxed) as u32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halves_are_written_by_adding_the_difference() {
        let w = AtomicU64::new(u32::MAX as u64); // a new lock: end 0, unlocked
        lock(&w);
        assert_eq!(w.load(Relaxed), 0); // locked at 0
        set_high_bits(&w, 7);
        assert_eq!(w.load(Relaxed), 7 << 32);
        unlock(&w);
        assert_eq!(w.load(Relaxed), (7 << 32) | u32::MAX as u64);
        lock(&w);
        assert_eq!(w.load(Relaxed), (7 << 32) | 7);
        // the end wraps at 2^32 without touching the low half
        set_high_bits(&w, u32::MAX);
        set_high_bits(&w, 0);
        assert_eq!(w.load(Relaxed), 7);
        unlock(&w);
        assert_eq!(w.load(Relaxed), u32::MAX as u64);
        // from a high position down to a low one (a negative difference)
        set_high_bits(&w, 3);
        lock(&w);
        assert_eq!(w.load(Relaxed), (3 << 32) | 3);
    }

    #[test]
    fn both_halves_from_two_threads() {
        // One thread owns the low half and locks/unlocks, another moves the end.
        // Whatever the interleaving, neither half is disturbed by the other's adds:
        // the end is exact at the end, and the low half is always either all ones
        // or an end that was broadcast.
        let w = AtomicU64::new(u32::MAX as u64);
        const N: u32 = if cfg!(miri) { 300 } else { 200_000 };
        std::thread::scope(|s| {
            s.spawn(|| {
                for end in 1..=N {
                    set_high_bits(&w, end);
                }
            });
            s.spawn(|| {
                for _ in 0..N {
                    lock(&w);
                    let low = w.load(Relaxed) as u32;
                    assert!(low <= N);
                    unlock(&w);
                    assert_eq!(w.load(Relaxed) as u32, u32::MAX);
                }
            });
        });
        assert_eq!(w.load(Relaxed), ((N as u64) << 32) | u32::MAX as u64);
    }

    fn queue() -> (Vec<u64>, ReadLockQueue) {
        // a zeroed header large enough for the queue, 8-aligned
        let words = (crate::mapped_memory::allocator_state::OFFSET_SESSION_DATA + 8) / 8;
        let mut mem = vec![0u64; words];
        // SAFETY: the vector outlives the region in each test.
        let h = unsafe { MemRegion::new(mem.as_mut_ptr() as *mut u8, mem.len() * 8) };
        let q = ReadLockQueue::new(h);
        for i in 0..64 {
            q.session_lock(i).store(u32::MAX as u64, Relaxed);
        }
        (mem, q)
    }

    #[test]
    fn a_locked_session_holds_back_what_was_pushed_after_it_locked() {
        let (_mem, q) = queue();
        assert_eq!(q.available_to_pop(), 0);
        assert!(q.push_recycled_segment(10));
        assert_eq!(q.available_to_pop(), 1); // nobody is reading
        lock(q.session_lock(3)); // at end 1: after segment 10 was emptied
        assert!(q.push_recycled_segment(11));
        assert!(q.push_recycled_segment(12));
        // 10 was pushed before the lock: it may go. 11 and 12 may not.
        assert_eq!(q.available_to_pop(), 1);
        let mut out = [0u32; 8];
        assert_eq!(q.pop_recycled_segments(&mut out[..1]), 1);
        assert_eq!(out[0], 10);
        assert_eq!(q.available_to_pop(), 0);
        lock(q.session_lock(5)); // at end 3
        unlock(q.session_lock(3));
        assert_eq!(q.available_to_pop(), 2);
        assert_eq!(q.pop_recycled_segments(&mut out), 2);
        assert_eq!(&out[..2], &[11, 12]);
        unlock(q.session_lock(5));
        assert_eq!(q.available_to_pop(), 0);
    }

    #[test]
    fn a_position_behind_the_queue_hands_out_nothing() {
        let (_mem, q) = queue();
        lock(q.session_lock(0)); // at 0
        assert!(q.push_recycled_segment(1));
        unlock(q.session_lock(0));
        let mut out = [0u32; 4];
        assert_eq!(q.pop_recycled_segments(&mut out), 1);
        // a session whose stored position (0) is now behind the read position (1)
        q.session_lock(9).store(1u64 << 32, Relaxed);
        assert!(q.push_recycled_segment(2));
        assert_eq!(q.available_to_pop(), 0);
        unlock(q.session_lock(9));
        assert_eq!(q.available_to_pop(), 1);
    }

    #[test]
    fn the_queue_wraps_and_fills() {
        let (_mem, q) = queue();
        let mut out = [0u32; 1024];
        for round in 0..3u32 {
            for i in 0..1024u32 {
                assert!(q.push_recycled_segment(round * 2000 + i));
            }
            assert!(!q.push_recycled_segment(99)); // full
            assert_eq!(q.available_to_pop(), 1024);
            // in two parts, so that the read position is not a multiple of the size
            assert_eq!(q.pop_recycled_segments(&mut out[..1000]), 1000);
            assert_eq!(q.pop_recycled_segments(&mut out[1000..]), 24);
            for i in 0..1024u32 {
                assert_eq!(out[i as usize], round * 2000 + i);
            }
        }
        q.reset_recycled_segments();
        assert_eq!(q.available_to_pop(), 0);
    }
}
