//! `sal/location.hpp`.

use crate::config::{CACHELINE_SHIFT, SEGMENT_SIZE};

/// `sal::location`: where an object's bytes are in the segment file, in units of
/// [`crate::CACHELINE_SIZE`] (128 bytes).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Location {
    cacheline_offset: u64,
}
impl Location {
    pub const LOCATION_SHIFT: u32 = CACHELINE_SHIFT;
    #[inline]
    pub const fn from_cacheline(cacheline: u64) -> Self {
        Location {
            cacheline_offset: cacheline,
        }
    }
    #[inline]
    pub const fn from_absolute_address(address: u64) -> Self {
        Location {
            cacheline_offset: address >> Self::LOCATION_SHIFT,
        }
    }
    /// Byte offset into the `segs` file.
    #[inline]
    pub const fn absolute_address(self) -> u64 {
        self.cacheline_offset << Self::LOCATION_SHIFT
    }
    #[inline]
    pub const fn cacheline(self) -> u64 {
        self.cacheline_offset
    }
    #[inline]
    pub const fn segment(self) -> u32 {
        (self.absolute_address() / SEGMENT_SIZE) as u32
    }
    #[inline]
    pub const fn segment_offset(self) -> u64 {
        self.absolute_address() % SEGMENT_SIZE
    }
}
