//! `sal_art_ref/bitset.hpp`: a fixed-width set of bits stored as 64-bit words.

/// `sal_art_ref::bitset<N>` with `N = 64 * W`, copied out of a node.
#[derive(Clone, Copy, Debug)]
pub struct Bitset<const W: usize> {
    pub words: [u64; W],
}

impl<const W: usize> Bitset<W> {
    pub const BITS: i32 = (W * 64) as i32;

    /// Reads the words at `offset` of `bytes`; `None` if they do not lie within.
    #[inline(always)]
    pub fn read(bytes: &[u8], offset: usize) -> Option<Self> {
        let mut words = [0u64; W];
        for (i, w) in words.iter_mut().enumerate() {
            *w = sal::pod::u64_at(bytes, offset + i * 8)?;
        }
        Some(Bitset { words })
    }
    #[inline(always)]
    pub fn test(&self, bit: i32) -> bool {
        bit >= 0 && bit < Self::BITS && (self.words[(bit >> 6) as usize] >> (bit & 63)) & 1 != 0
    }
    pub fn count(&self) -> u32 {
        self.words.iter().map(|w| w.count_ones()).sum()
    }
    /// `bitset::rank`: set bits strictly below `bit` (`bit` may be `BITS`).
    #[inline(always)]
    pub fn rank(&self, bit: i32) -> u32 {
        let bit = bit.clamp(0, Self::BITS);
        let w = (bit >> 6) as usize;
        let mut r: u32 = self.words[..w].iter().map(|x| x.count_ones()).sum();
        let rem = bit & 63;
        if rem != 0 {
            r += (self.words[w] & ((1u64 << rem) - 1)).count_ones();
        }
        r
    }
    /// `bitset::next_set`: lowest set bit `>= from`, or -1.
    pub fn next_set(&self, from: i32) -> i32 {
        let from = from.max(0);
        if from >= Self::BITS {
            return -1;
        }
        let mut w = (from >> 6) as usize;
        let mut m = self.words[w] & (!0u64 << (from & 63));
        loop {
            if m != 0 {
                return ((w as i32) << 6) + m.trailing_zeros() as i32;
            }
            w += 1;
            if w == W {
                return -1;
            }
            m = self.words[w];
        }
    }
    /// `bitset::prev_set`: highest set bit `<= from`, or -1.
    pub fn prev_set(&self, from: i32) -> i32 {
        if from < 0 {
            return -1;
        }
        let from = from.min(Self::BITS - 1);
        let mut w = (from >> 6) as usize;
        let r = from & 63;
        let mut m = self.words[w]
            & if r == 63 {
                !0u64
            } else {
                (1u64 << (r + 1)) - 1
            };
        loop {
            if m != 0 {
                return ((w as i32) << 6) + 63 - m.leading_zeros() as i32;
            }
            if w == 0 {
                return -1;
            }
            w -= 1;
            m = self.words[w];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rank_next_prev() {
        let mut b = Bitset::<2> { words: [0; 2] };
        for bit in [0, 5, 63, 64, 100, 127] {
            b.words[bit >> 6] |= 1 << (bit & 63);
        }
        assert_eq!(b.count(), 6);
        assert_eq!(b.rank(0), 0);
        assert_eq!(b.rank(6), 2);
        assert_eq!(b.rank(64), 3);
        assert_eq!(b.rank(128), 6);
        assert_eq!(b.next_set(1), 5);
        assert_eq!(b.next_set(64), 64);
        assert_eq!(b.next_set(101), 127);
        assert_eq!(b.next_set(128), -1);
        assert_eq!(b.prev_set(126), 100);
        assert_eq!(b.prev_set(63), 63);
        assert_eq!(b.prev_set(4), 0);
        assert_eq!(b.prev_set(-1), -1);
        assert_eq!(b.prev_set(1000), 127);
        assert!(b.test(100) && !b.test(101) && !b.test(-1) && !b.test(128));
        let e = Bitset::<1> { words: [0] };
        assert_eq!(e.next_set(0), -1);
        assert_eq!(e.prev_set(63), -1);
    }
}
