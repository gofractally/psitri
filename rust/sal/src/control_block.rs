//! `sal/control_block.hpp`: the 64-bit word behind every `ptr_address`.

use crate::location::Location;
use core::mem::size_of;
use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::{Relaxed, Release, SeqCst};

/// `sal::control_block`: one atomic word per object, in `ptrs/zone.bin`, indexed by
/// `ptr_address`. The read-only view never writes it and reads it as a plain word
/// (the store is closed; see the crate documentation).
#[repr(transparent)]
pub struct ControlBlock {
    pub data: AtomicU64,
}
const _: () = assert!(size_of::<ControlBlock>() == 8); // SAL_PIN_LAYOUT(sizeof(control_block), 8)

/// What [`ControlBlock::retain`] and [`ControlBlock::release`] found wrong. The
/// C++ aborts on the two "dead" cases (a reference taken to, or released from, an
/// object whose count is zero): here they are errors, since they mean a damaged
/// store or a bug, and the store's owner decides.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RefError {
    /// `reference_limit_error`.
    Limit,
    /// `sal_retain_of_dead_abort`.
    RetainOfDead,
    /// `sal_release_underflow_abort`.
    ReleaseOfDead,
}

impl ControlBlock {
    /// `load()`.
    ///
    /// SeqCst where the C++ loads with acquire (the same instruction on arm64 and
    /// x86-64). A reader takes its read lock (a SeqCst `fetch_add`) and then loads
    /// the control block; the compactor moves the object ([`ControlBlock::cas_move`],
    /// SeqCst) and later the provider loads the read locks (SeqCst). With all four
    /// in one total order, a reader that still saw the old location is a reader
    /// whose lock the provider sees: the old bytes are not recycled under it.
    #[inline(always)]
    pub fn load(&self) -> ControlBlockData {
        ControlBlockData(self.data.load(SeqCst))
    }
    /// `store()`: used when a control block is first given its object.
    #[inline]
    pub fn store(&self, value: ControlBlockData) {
        self.data.store(value.0, Release);
    }
    /// `retain()`: one more reference. Returns the word before.
    #[inline]
    pub fn retain(&self) -> Result<ControlBlockData, RefError> {
        let prior = ControlBlockData(self.data.fetch_add(1, Relaxed));
        if prior.ref_count() as u64 >= ControlBlockData::MAX_REF_COUNT {
            self.data.fetch_sub(1, Relaxed);
            return Err(RefError::Limit);
        }
        if prior.ref_count() == 0 {
            self.data.fetch_sub(1, Relaxed);
            return Err(RefError::RetainOfDead);
        }
        Ok(prior)
    }
    /// `release_if_shared()`: drops a reference unless it is the last. `Ok(true)`
    /// when it dropped one.
    #[inline]
    pub fn release_if_shared(&self) -> Result<bool, RefError> {
        let mut expected = self.data.load(Relaxed);
        loop {
            let prior = ControlBlockData(expected);
            match prior.ref_count() {
                0 => return Err(RefError::ReleaseOfDead),
                1 => return Ok(false),
                _ => {}
            }
            match self
                .data
                .compare_exchange_weak(expected, expected - 1, Relaxed, Relaxed)
            {
                Ok(_) => return Ok(true),
                Err(now) => expected = now,
            }
        }
    }
    /// `release()`: drops a reference. Returns whether it was the last, and the
    /// word: the one before, or for the last reference the one after (count zero,
    /// `active` and `pending_cache` cleared), which carries the object's location.
    #[inline]
    pub fn release(&self) -> Result<(bool, ControlBlockData), RefError> {
        let prior = ControlBlockData(self.data.fetch_sub(1, Relaxed));
        if prior.ref_count() == 0 {
            self.data.fetch_add(1, Relaxed);
            return Err(RefError::ReleaseOfDead);
        }
        if prior.ref_count() == 1 {
            if prior.pending_cache() || prior.active() {
                self.clear_pending_cache();
            }
            return Ok((true, ControlBlockData(self.data.load(SeqCst))));
        }
        Ok((false, prior))
    }
    /// `clear_pending_cache()`: clears `active` and `pending_cache`, unless the
    /// word is a custom control block's marker.
    pub fn clear_pending_cache(&self) {
        let mut expected = self.data.load(Relaxed);
        loop {
            let cur = ControlBlockData(expected);
            if !cur.active() && cur.pending_cache() {
                return;
            }
            // Nothing to clear: no store. The decay sweep calls this for every
            // control block once per window, and a compare-exchange that
            // succeeds is a store even of the same value: it would dirty every
            // control block page, to be written back, for nothing.
            if !cur.active() && !cur.pending_cache() {
                return;
            }
            let updated = expected & !(3u64 << 62);
            match self
                .data
                .compare_exchange_weak(expected, updated, Release, Relaxed)
            {
                Ok(_) => return,
                Err(now) => expected = now,
            }
        }
    }
    /// `try_mark_read_cache_pending()`: what a sampled read does to the word.
    /// The first sets `active`; a second, before the decay has cleared it,
    /// sets `pending_cache` and returns true: the address is then to go onto
    /// the session's read-cache queue. One attempt each, as in the C++: a word
    /// another thread changed meanwhile is left for the next read.
    pub fn try_mark_read_cache_pending(&self) -> bool {
        let expected = self.data.load(Relaxed);
        let cur = ControlBlockData(expected);
        if cur.pending_cache() {
            return false;
        }
        if cur.active() {
            return self
                .data
                .compare_exchange_weak(expected, expected | (1u64 << 63), Relaxed, Relaxed)
                .is_ok();
        }
        let _ =
            self.data
                .compare_exchange_weak(expected, expected | (1u64 << 62), Relaxed, Relaxed);
        false
    }
    /// `try_end_pending_cache()`: clears `pending_cache` and leaves `active`.
    /// False if it was not set (the object was freed, or the decay got there
    /// first): the promoter then leaves the address alone.
    pub fn try_end_pending_cache(&self) -> bool {
        let mut expected = self.data.load(Relaxed);
        loop {
            if !ControlBlockData(expected).pending_cache() {
                return false;
            }
            match self.data.compare_exchange_weak(
                expected,
                expected & !(1u64 << 63),
                Relaxed,
                Relaxed,
            ) {
                Ok(_) => return true,
                Err(now) => expected = now,
            }
        }
    }
    /// `cas_move(expected_loc, desired_loc)`: the compactor's redirect. Points the
    /// control block at `desired` if it still points at `expected` and the object
    /// is still referenced; other fields may change meanwhile (references taken
    /// and given back by other threads).
    pub fn cas_move(&self, expected: Location, desired: Location) -> bool {
        let mut cur = self.data.load(Relaxed);
        loop {
            let prior = ControlBlockData(cur);
            if prior.cacheline_offset() != expected.cacheline() || prior.ref_count() == 0 {
                return false;
            }
            let updated = (cur
                & !(ControlBlockData::MAX_CACHELINE_OFFSET << ControlBlockData::LOCATION_OFFSET))
                | (desired.cacheline() << ControlBlockData::LOCATION_OFFSET);
            match self
                .data
                .compare_exchange_weak(cur, updated, SeqCst, Relaxed)
            {
                Ok(_) => return true,
                Err(now) => cur = now,
            }
        }
    }
    /// `set_type(t)`: sets the 6 bits SAL does not interpret (the engine's
    /// dispatch hint) without disturbing the other fields.
    pub fn set_type(&self, t: u8) {
        let mut cur = self.data.load(Relaxed);
        loop {
            let updated = (cur & !(0x3Fu64 << ControlBlockData::REF_BITS))
                | ((t as u64 & 0x3F) << ControlBlockData::REF_BITS);
            if updated == cur {
                return;
            }
            match self
                .data
                .compare_exchange_weak(cur, updated, Relaxed, Relaxed)
            {
                Ok(_) => return,
                Err(now) => cur = now,
            }
        }
    }
    /// `move(loc)`: the object's bytes are now at `loc`. Returns the word before.
    pub fn move_to(&self, loc: Location) -> ControlBlockData {
        let mut expected = self.data.load(Relaxed);
        loop {
            let updated = (expected
                & !(ControlBlockData::MAX_CACHELINE_OFFSET << ControlBlockData::LOCATION_OFFSET))
                | (loc.cacheline() << ControlBlockData::LOCATION_OFFSET);
            match self
                .data
                .compare_exchange_weak(expected, updated, SeqCst, Relaxed)
            {
                Ok(_) => return ControlBlockData(expected),
                Err(now) => expected = now,
            }
        }
    }
}

/// `sal::control_block::control_block_data`, the bitfields of the word:
///
/// ```text
/// uint64_t ref : 18;               bits  0..17
/// uint64_t type : 6;               bits 18..23   opaque to SAL (the engine's dispatch hint)
/// uint64_t cacheline_offset : 38;  bits 24..61
/// uint64_t active : 1;             bit  62
/// uint64_t pending_cache : 1;      bit  63
/// ```
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct ControlBlockData(pub u64);

impl ControlBlockData {
    pub const REF_BITS: u32 = 18;
    pub const TYPE_BITS: u32 = 6;
    pub const CACHELINE_OFFSET_BITS: u32 = 38;
    /// `control_block::location_offset`.
    pub const LOCATION_OFFSET: u32 = 24;
    /// `control_block::max_cacheline_offset`.
    pub const MAX_CACHELINE_OFFSET: u64 = (1 << 38) - 1;
    /// `control_block::max_ref_count`.
    pub const MAX_REF_COUNT: u64 = (1 << 18) - crate::config::MAX_THREADS as u64;

    #[inline]
    pub const fn ref_count(self) -> u32 {
        (self.0 & ((1 << Self::REF_BITS) - 1)) as u32
    }
    /// The 6-bit field SAL does not interpret. The Large Engine keeps the dispatch
    /// shape in its low 2 bits and the segment-presence map in its high 4, as hints;
    /// the node is the truth and this reader does not use the hints.
    #[inline]
    pub const fn user_type(self) -> u8 {
        ((self.0 >> Self::REF_BITS) & ((1 << Self::TYPE_BITS) - 1)) as u8
    }
    #[inline]
    pub const fn cacheline_offset(self) -> u64 {
        (self.0 >> Self::LOCATION_OFFSET) & Self::MAX_CACHELINE_OFFSET
    }
    #[inline]
    pub const fn loc(self) -> Location {
        Location::from_cacheline(self.cacheline_offset())
    }
    #[inline]
    pub const fn active(self) -> bool {
        (self.0 >> 62) & 1 != 0
    }
    #[inline]
    pub const fn pending_cache(self) -> bool {
        (self.0 >> 63) != 0
    }
    /// `allocator_session::is_custom_cb`: a control block with no object behind it
    /// (`active` clear, `pending_cache` set); its location field is a user value.
    #[inline]
    pub const fn is_custom(self) -> bool {
        !self.active() && self.pending_cache()
    }
    /// Builds a word from its fields (tests and, later, the writer).
    pub const fn from_fields(
        ref_count: u32,
        user_type: u8,
        cacheline_offset: u64,
        active: bool,
        pending_cache: bool,
    ) -> Self {
        ControlBlockData(
            (ref_count as u64 & ((1 << Self::REF_BITS) - 1))
                | ((user_type as u64 & 0x3F) << Self::REF_BITS)
                | ((cacheline_offset & Self::MAX_CACHELINE_OFFSET) << Self::LOCATION_OFFSET)
                | ((active as u64) << 62)
                | ((pending_cache as u64) << 63),
        )
    }
}

const _: () = assert!(
    ControlBlockData::REF_BITS + ControlBlockData::TYPE_BITS == ControlBlockData::LOCATION_OFFSET
);
const _: () =
    assert!(ControlBlockData::LOCATION_OFFSET + ControlBlockData::CACHELINE_OFFSET_BITS == 62);
// 38 bits of 128-byte cachelines address exactly max_database_size
const _: () = assert!(
    (ControlBlockData::MAX_CACHELINE_OFFSET + 1) << crate::config::CACHELINE_SHIFT
        == crate::config::MAX_DATABASE_SIZE
);
const _: () = assert!(ControlBlockData::MAX_REF_COUNT == 262_080);

impl core::fmt::Debug for ControlBlockData {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{{ref:{} type:{} loc:{} active:{} pending_cache:{}}}",
            self.ref_count(),
            self.user_type(),
            self.loc().absolute_address(),
            self.active() as u8,
            self.pending_cache() as u8
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The decay sweep visits every control block once per window: one whose
    /// bits are clear (nearly all of them) must not be stored to, or every
    /// page of control blocks is dirtied and written back for nothing. The
    /// word is on a page that is then made read-only: a store would fault.
    #[test]
    #[cfg(unix)]
    fn clearing_bits_that_are_clear_does_not_write() {
        // SAFETY: a private anonymous page of our own, unmapped at the end.
        unsafe {
            let size = libc::sysconf(libc::_SC_PAGESIZE) as usize;
            let page = libc::mmap(
                core::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            );
            assert_ne!(page, libc::MAP_FAILED);
            let cb = &*(page as *const ControlBlock);
            cb.data.store(
                ControlBlockData::from_fields(3, 9, 4242, false, false).0,
                Relaxed,
            );
            let custom = &*((page as *const ControlBlock).add(1));
            custom.data.store(
                ControlBlockData::from_fields(1, 0, 7, false, true).0,
                Relaxed,
            );
            assert_eq!(libc::mprotect(page, size, libc::PROT_READ), 0);
            cb.clear_pending_cache();
            custom.clear_pending_cache();
            assert_eq!(
                cb.data.load(Relaxed),
                ControlBlockData::from_fields(3, 9, 4242, false, false).0
            );
            assert_eq!(libc::munmap(page, size), 0);
        }
    }

    /// The read cache's two bits: the first sampled read sets `active`, the
    /// second sets `pending_cache` and is the one that queues the address;
    /// the promoter takes `pending_cache` off and leaves `active`; the decay
    /// (and the last release) take both off; a custom control block's marker
    /// is not touched by a read or by the decay.
    #[test]
    fn a_second_sampled_read_makes_an_object_pending() {
        let word = |cb: &ControlBlock| ControlBlockData(cb.data.load(Relaxed));
        let cb = ControlBlock {
            data: AtomicU64::new(ControlBlockData::from_fields(2, 5, 1000, false, false).0),
        };
        assert!(!cb.try_end_pending_cache(), "nothing pending");
        assert!(!cb.try_mark_read_cache_pending(), "the first read");
        assert!(word(&cb).active() && !word(&cb).pending_cache());
        assert!(cb.try_mark_read_cache_pending(), "the second read queues");
        assert!(word(&cb).active() && word(&cb).pending_cache());
        assert!(
            !cb.try_mark_read_cache_pending(),
            "once pending, not queued again"
        );
        // the promoter
        assert!(cb.try_end_pending_cache());
        assert!(word(&cb).active() && !word(&cb).pending_cache());
        assert!(!cb.try_end_pending_cache());
        // one more read and it is pending again
        assert!(cb.try_mark_read_cache_pending());
        // the decay
        cb.clear_pending_cache();
        assert!(!word(&cb).active() && !word(&cb).pending_cache());
        // nothing else moved
        assert_eq!(
            (word(&cb).ref_count(), word(&cb).cacheline_offset()),
            (2, 1000)
        );

        // a custom control block: active clear, pending set
        let custom = ControlBlock {
            data: AtomicU64::new(ControlBlockData::from_fields(1, 0, 77, false, true).0),
        };
        assert!(word(&custom).is_custom());
        assert!(!custom.try_mark_read_cache_pending());
        custom.clear_pending_cache();
        assert!(word(&custom).is_custom(), "the marker stays");
    }

    /// References are taken and given back by several threads while another
    /// moves the object (the compactor's `cas_move`) and stamps its type: no
    /// update of one field is lost to an update of another.
    #[test]
    fn counts_moves_and_stamps_from_several_threads() {
        const THREADS: u64 = 6;
        const ROUNDS: u64 = if cfg!(miri) { 200 } else { 100_000 };
        let cb = ControlBlock {
            data: AtomicU64::new(ControlBlockData::from_fields(1, 0, 1000, false, false).0),
        };
        let moves = std::thread::scope(|s| {
            for _ in 0..THREADS {
                s.spawn(|| {
                    for i in 0..ROUNDS {
                        cb.retain().unwrap();
                        if i % 3 == 0 {
                            // (never the last: the owner's reference stays)
                            assert!(cb.release_if_shared().unwrap());
                        } else {
                            assert!(!cb.release().unwrap().0);
                        }
                    }
                });
            }
            s.spawn(|| {
                for i in 0..ROUNDS {
                    cb.set_type((i % 4) as u8);
                }
                cb.set_type(3);
            });
            let mover = s.spawn(|| {
                let mut at = 1000u64;
                for _ in 0..ROUNDS {
                    // the location it expects is the one it left: always succeeds
                    assert!(cb.cas_move(
                        Location::from_cacheline(at),
                        Location::from_cacheline(at + 1)
                    ));
                    at += 1;
                    // a stale expectation never does
                    assert!(!cb.cas_move(
                        Location::from_cacheline(at - 1),
                        Location::from_cacheline(7)
                    ));
                }
                at
            });
            mover.join().unwrap()
        });
        let end = cb.load();
        assert_eq!(end.ref_count(), 1);
        assert_eq!(end.cacheline_offset(), moves);
        assert_eq!(end.user_type(), 3);
        assert!(!end.active() && !end.pending_cache());
        // the last reference: the word that comes back carries the location
        let (last, word) = cb.release().unwrap();
        assert!(last);
        assert_eq!((word.ref_count(), word.cacheline_offset()), (0, moves));
        // a dead object is not moved, retained or released
        assert!(!cb.cas_move(Location::from_cacheline(moves), Location::from_cacheline(1)));
        assert_eq!(cb.retain().unwrap_err(), RefError::RetainOfDead);
        assert_eq!(cb.release().unwrap_err(), RefError::ReleaseOfDead);
        assert_eq!(cb.release_if_shared().unwrap_err(), RefError::ReleaseOfDead);
        assert_eq!(cb.load().ref_count(), 0);
    }
    #[test]
    fn bitfields_round_trip() {
        let d = ControlBlockData::from_fields(0x2_ABCD, 0x2A, 0x12_3456_789A, true, false);
        assert_eq!(d.ref_count(), 0x2_ABCD);
        assert_eq!(d.user_type(), 0x2A);
        assert_eq!(d.cacheline_offset(), 0x12_3456_789A);
        assert!(d.active());
        assert!(!d.pending_cache());
        // ref in the low bits: a fetch_add(1) of the C++ is +1 on the word
        assert_eq!(ControlBlockData(d.0 + 1).ref_count(), 0x2_ABCE);
        assert_eq!(ControlBlockData(1).ref_count(), 1);
        assert_eq!(ControlBlockData(1 << 18).user_type(), 1);
        assert_eq!(ControlBlockData(1 << 24).cacheline_offset(), 1);
        assert!(ControlBlockData(1 << 63).pending_cache());
    }
}
