//! `sal/implicit_ref_pool.hpp`: the share counters of dense router nodes, one
//! byte each, in the directory `iref/` (`colo_alloc<std::atomic<uint8_t>>`).
//!
//! A C++ writer gives each of the 16 branch ranges of a dense node a counter that
//! says how many versions of the node share that range's branches, instead of a
//! reference per branch per version. This port reads a counter and gives a share
//! back; it never takes one (see the Large Engine's notes: a node it copies owns
//! its branches directly).

use crate::control_block_alloc::ZoneFiles;
use crate::error::{Error, Result};
use crate::numbers::PtrAddress;
use core::sync::atomic::Ordering::{AcqRel, Relaxed};
use std::path::Path;

pub(crate) struct ImplicitRefPool {
    files: ZoneFiles,
}
impl ImplicitRefPool {
    pub(crate) fn open(dir: &Path) -> Result<ImplicitRefPool> {
        Ok(ImplicitRefPool {
            files: ZoneFiles::open(dir, 1, 0)?,
        })
    }
    fn slot(&self, counter: PtrAddress) -> Result<&core::sync::atomic::AtomicU8> {
        if counter.0 >= self.files.capacity() || self.files.is_free(counter) {
            return Err(Error::corrupt(format!(
                "share counter {} is not allocated",
                counter.0
            )));
        }
        Ok(self.files.slot_u8(counter))
    }
    /// `count()`: how many node versions share the range this counter stands for.
    pub(crate) fn count(&self, counter: PtrAddress) -> Result<u8> {
        Ok(self.slot(counter)?.load(Relaxed))
    }
    /// `release()`: gives one share back. True when it was the last; the counter's
    /// slot is then free again.
    pub(crate) fn release(&self, counter: PtrAddress) -> Result<bool> {
        let slot = self.slot(counter)?;
        let prev = slot.fetch_sub(1, AcqRel);
        if prev == 0 {
            slot.fetch_add(1, AcqRel);
            return Err(Error::corrupt(format!(
                "share counter {} released at zero",
                counter.0
            )));
        }
        if prev == 1 {
            self.files.free(counter)?;
            return Ok(true);
        }
        Ok(false)
    }
    /// `recovery_retain()`: the recovery walk reached one more owner of the
    /// branch set this counter stands for (the pool was cleared before the
    /// walk). True for the first owner, which then retains the set's branches.
    pub(crate) fn recovery_retain(&self, counter: PtrAddress) -> Result<bool> {
        self.files.recovery_retain(counter)
    }
    /// `clear_all()`: every counter free and zero (before a recovery walk).
    pub(crate) fn clear_all(&self) {
        self.files.clear_all();
    }
    /// `used()`: counters in use.
    pub(crate) fn used(&self) -> u64 {
        self.files.used()
    }
    pub(crate) fn sync(&self, full: bool) -> Result<()> {
        self.files.sync(full)
    }
}
