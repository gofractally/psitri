//! `segment_provider::mlock_segments`: the set of pinned segments, as the C++
//! keeps it in the mapped header (a `ucc::hierarchical_bitmap<max_segment_count>`).
//!
//! Layout, in bytes from the map's start (every level aligned to 64):
//!
//! | level | words | meaning of a bit |
//! |---|---|---|
//! | 0 | `MAX_SEGMENT_COUNT / 64` | the segment is in the set |
//! | 1 | level 0's / 64 | the level 0 word is not zero |
//! | 2 | level 1's / 64 | the level 1 word is not zero |
//! | 3 | 1 | the level 2 word is not zero |
//!
//! and a `u32` count of set bits after level 3. The words are plain memory:
//! one thread changes the set at a time (here: under the provider's lock, as
//! the C++ does under `_mlock_segments_mx`). A C++ owner that opens the store
//! reads the set through all four levels and the count, so all are kept.

use crate::mapped_memory::allocator_state::provider as p;
use crate::mapping::MemRegion;
use core::sync::atomic::Ordering::Relaxed;

const L0_WORDS: usize = p::BITMAP_L0_WORDS;
const L1_WORDS: usize = L0_WORDS / 64;
const L2_WORDS: usize = L1_WORDS / 64;
const L1: usize = L0_WORDS * 8;
const L2: usize = L1 + L1_WORDS * 8;
const L3: usize = L2 + (L2_WORDS * 8).next_multiple_of(64);
const COUNT: usize = L3 + 8;
const _: () = assert!(L1 % 64 == 0 && L2 % 64 == 0 && L3 % 64 == 0);
const _: () = assert!(L2_WORDS <= 64 && L2_WORDS >= 1);
const _: () = assert!((COUNT + 4).next_multiple_of(64) == p::BITMAP_SIZE);

/// A view of the set in a store's header.
#[derive(Clone, Copy)]
pub(crate) struct PinnedMap {
    region: MemRegion,
    at: usize,
}

impl PinnedMap {
    pub(crate) fn new(header: MemRegion) -> PinnedMap {
        PinnedMap {
            region: header,
            at: p::MLOCK_SEGMENTS,
        }
    }
    fn word(&self, level_at: usize, index: usize) -> u64 {
        self.region
            .atomic_u64(self.at + level_at + index * 8)
            .load(Relaxed)
    }
    fn set_word(&self, level_at: usize, index: usize, value: u64) {
        self.region
            .atomic_u64(self.at + level_at + index * 8)
            .store(value, Relaxed)
    }
    /// `count()`.
    pub(crate) fn count(&self) -> u32 {
        self.region.atomic_u32(self.at + COUNT).load(Relaxed)
    }
    /// `test(seg)`.
    pub(crate) fn test(&self, seg: u32) -> bool {
        (seg as usize) < L0_WORDS * 64 && self.word(0, seg as usize / 64) >> (seg % 64) & 1 != 0
    }
    /// `set(seg)`. True when the segment was not in the set.
    pub(crate) fn set(&self, seg: u32) -> bool {
        let (i0, bit) = (seg as usize / 64, 1u64 << (seg % 64));
        let old0 = self.word(0, i0);
        if old0 & bit != 0 {
            return false;
        }
        self.set_word(0, i0, old0 | bit);
        self.region
            .atomic_u32(self.at + COUNT)
            .store(self.count() + 1, Relaxed);
        if old0 == 0 {
            let i1 = i0 / 64;
            let old1 = self.word(L1, i1);
            self.set_word(L1, i1, old1 | 1 << (i0 % 64));
            if old1 == 0 {
                let i2 = i1 / 64;
                let old2 = self.word(L2, i2);
                self.set_word(L2, i2, old2 | 1 << (i1 % 64));
                if old2 == 0 {
                    self.set_word(L3, 0, self.word(L3, 0) | 1 << (i2 % 64));
                }
            }
        }
        true
    }
    /// `reset(seg)`. True when the segment was in the set.
    pub(crate) fn reset(&self, seg: u32) -> bool {
        let (i0, bit) = (seg as usize / 64, 1u64 << (seg % 64));
        let old0 = self.word(0, i0);
        if old0 & bit == 0 {
            return false;
        }
        self.set_word(0, i0, old0 & !bit);
        self.region
            .atomic_u32(self.at + COUNT)
            .store(self.count().saturating_sub(1), Relaxed);
        if old0 == bit {
            let i1 = i0 / 64;
            let new1 = self.word(L1, i1) & !(1 << (i0 % 64));
            self.set_word(L1, i1, new1);
            if new1 == 0 {
                let i2 = i1 / 64;
                let new2 = self.word(L2, i2) & !(1 << (i1 % 64));
                self.set_word(L2, i2, new2);
                if new2 == 0 {
                    self.set_word(L3, 0, self.word(L3, 0) & !(1 << (i2 % 64)));
                }
            }
        }
        true
    }
    /// `reset()`: the empty set.
    pub(crate) fn clear(&self) {
        self.region.fill(self.at, p::BITMAP_SIZE, 0);
    }
    /// The members below `limit`, ascending, by level 0 alone (what a store
    /// written by anything holds; the upper levels are rebuilt by
    /// [`PinnedMap::replace`]).
    pub(crate) fn members_below(&self, limit: u32) -> Vec<u32> {
        let mut out = Vec::new();
        for i0 in 0..(limit as usize).div_ceil(64).min(L0_WORDS) {
            let mut w = self.word(0, i0);
            while w != 0 {
                let seg = (i0 * 64) as u32 + w.trailing_zeros();
                if seg < limit {
                    out.push(seg);
                }
                w &= w - 1;
            }
        }
        out
    }
    /// Makes the set exactly `members`, every level and the count consistent.
    pub(crate) fn replace(&self, members: impl IntoIterator<Item = u32>) {
        self.clear();
        for seg in members {
            self.set(seg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map() -> (Vec<u64>, PinnedMap) {
        // a header-sized buffer is not needed: the view only touches its map
        let mut backing = vec![0u64; (p::MLOCK_SEGMENTS + p::BITMAP_SIZE) / 8 + 1];
        // SAFETY: `backing` outlives the view (both are returned together).
        let region = unsafe { MemRegion::new(backing.as_mut_ptr() as *mut u8, backing.len() * 8) };
        (backing, PinnedMap::new(region))
    }

    #[test]
    fn set_and_reset_keep_every_level_and_the_count() {
        let (_b, m) = map();
        assert_eq!(m.count(), 0);
        assert!(m.set(5));
        assert!(!m.set(5));
        assert!(m.set(64 * 64 * 64 + 3)); // another level 2 word
        assert!(m.set(70));
        assert_eq!(m.count(), 3);
        assert!(m.test(5) && m.test(70) && m.test(64 * 64 * 64 + 3) && !m.test(6));
        assert_eq!(m.word(L1, 0), 0b11);
        assert_eq!(m.word(L1, 64), 1);
        assert_eq!(m.word(L2, 0), 1); // level 1 word 0
        assert_eq!(m.word(L2, 1), 1); // level 1 word 64
        assert_eq!(m.word(L3, 0), 0b11);
        assert_eq!(m.members_below(100), vec![5, 70]);
        assert_eq!(m.members_below(u32::MAX), vec![5, 70, 64 * 64 * 64 + 3]);

        assert!(m.reset(70));
        assert!(!m.reset(70));
        assert_eq!(m.word(L1, 0), 0b01);
        assert!(m.reset(64 * 64 * 64 + 3));
        assert_eq!(m.word(L1, 64), 0);
        assert_eq!(m.word(L2, 1), 0);
        assert_eq!(m.word(L3, 0), 0b01);
        assert!(m.reset(5));
        assert_eq!(m.count(), 0);
        assert_eq!(m.word(L3, 0), 0);
    }

    #[test]
    fn replace_rebuilds_from_level_zero_alone() {
        let (_b, m) = map();
        // level 0 written by something that kept nothing else
        m.set_word(0, 2, 0b101);
        let members = m.members_below(1000);
        assert_eq!(members, vec![128, 130]);
        m.replace(members);
        assert_eq!(m.count(), 2);
        assert_eq!(m.word(L1, 0), 1 << 2);
        assert_eq!(m.word(L3, 0), 1);
    }
}
