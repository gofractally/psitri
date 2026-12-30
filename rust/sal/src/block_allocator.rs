//! `sal/block_allocator.hpp`, read-write: a file of equal blocks mapped at one
//! address that never moves while the file grows.
//!
//! The C++ reserves address space for the largest size the file may reach
//! (`PROT_NONE`, anonymous) and maps the file over the start of the reservation
//! with `MAP_FIXED`; growing maps the new blocks behind the old ones. The same is
//! done here, so that a pointer into a block stays valid for the life of the open.
//! The exclusive `flock` is the writer's lock on the store.

use crate::error::{Error, Result};
use crate::mapping::{flock_exclusive, flush_call, fsync_file, FlushCall, MemRegion};
use core::sync::atomic::AtomicUsize;
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::fs::File;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

pub(crate) struct BlockAllocator {
    file: File,
    path: PathBuf,
    base: *mut u8,
    reserved: usize,
    /// What `open` first asked the system for (`reserved` is what it got).
    asked: usize,
    block_size: usize,
    /// Bytes of the file that are mapped. Grows while other threads read (they load
    /// it to bound what they touch); shrinks only while the allocator holds its
    /// compaction lock and no reader can reach the cut blocks (see `truncate`).
    file_size: AtomicUsize,
    /// `_reservation_unsupported`: a reservation was answered "not supported".
    reservation_unsupported: core::sync::atomic::AtomicBool,
    /// errno of the last growth the filesystem refused for lack of room.
    last_refusal: core::sync::atomic::AtomicI32,
}
// SAFETY: the raw pointer is the start of a mapping this value owns; see MemRegion
// for what governs access through it. `grow` takes `&self` and must be serialized
// by its caller (the allocator's provider mutex, the zone files' growth mutex):
// it only maps pages behind the ones in use and then publishes the new size.
unsafe impl Send for BlockAllocator {}
unsafe impl Sync for BlockAllocator {}

/// `ENOSPC`, `EDQUOT`, `EFBIG`: the filesystem has no room (C++
/// `zone_growth_gate::is_full`).
pub(crate) fn is_full_errno(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::ENOSPC) | Some(libc::EDQUOT) | Some(libc::EFBIG)
    )
}

thread_local! {
    static TESTING_REFUSE_ABOVE: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}
/// [testing] On the calling thread, a segment file opened from now on treats a
/// request for more than `bytes` of address space as refused by the system (0:
/// no such limit), so that the fallback to half is taken on a machine that
/// would grant everything. C++ `block_allocator::testing_refuse_address_space_above`.
#[doc(hidden)]
pub fn testing_refuse_address_space_above(bytes: u64) {
    TESTING_REFUSE_ABOVE.with(|v| v.set(bytes as usize));
}

impl BlockAllocator {
    /// Opens (creating it if absent) `path`, a file of blocks of `block_size`
    /// bytes that may grow to `max_blocks`, and maps what it holds. A partial last
    /// block (an owner that died while growing) is trimmed, as in C++.
    pub(crate) fn open(path: &Path, block_size: usize, max_blocks: u32) -> Result<BlockAllocator> {
        assert!(block_size.is_power_of_two());
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|e| Error::io(path, e))?;
        flock_exclusive(&file, path)?;
        let mut file_size = file.metadata().map_err(|e| Error::io(path, e))?.len() as usize;
        if file_size % block_size != 0 {
            file_size -= file_size % block_size;
            file.set_len(file_size as u64)
                .map_err(|e| Error::io(path, e))?;
        }
        // reserve: the whole range if the system gives it, else half, and so on
        let mut want = (max_blocks as usize).max(1) * block_size;
        let asked = want;
        let refuse_above = TESTING_REFUSE_ABOVE.with(|v| v.get());
        let base = loop {
            let p = if refuse_above != 0 && want > refuse_above {
                // [testing] as if the system had refused
                libc::MAP_FAILED
            } else {
                // SAFETY: an anonymous PROT_NONE reservation; nothing is at the
                // address the kernel chooses.
                unsafe {
                    libc::mmap(
                        core::ptr::null_mut(),
                        want,
                        libc::PROT_NONE,
                        libc::MAP_PRIVATE | libc::MAP_ANON,
                        -1,
                        0,
                    )
                }
            };
            if p != libc::MAP_FAILED {
                break p as *mut u8;
            }
            if want / 2 < file_size.max(block_size) {
                return Err(Error::io(path, std::io::Error::last_os_error()));
            }
            want = (want / 2 / block_size) * block_size;
        };
        let this = BlockAllocator {
            file,
            path: path.to_path_buf(),
            base,
            reserved: want,
            asked,
            block_size,
            file_size: AtomicUsize::new(0),
            reservation_unsupported: core::sync::atomic::AtomicBool::new(false),
            last_refusal: core::sync::atomic::AtomicI32::new(0),
        };
        if file_size > this.reserved {
            return Err(Error::corrupt(format!(
                "{} is {file_size} bytes, more than the address space reserved for it",
                path.display()
            )));
        }
        if file_size != 0 {
            this.map_range(0, file_size)?;
            this.file_size.store(file_size, Release);
        }
        Ok(this)
    }

    /// Maps `[offset, offset + len)` of the file at the same offset of the reservation.
    fn map_range(&self, offset: usize, len: usize) -> Result<()> {
        assert!(offset + len <= self.reserved);
        // SAFETY: MAP_FIXED inside this value's own reservation, replacing
        // PROT_NONE pages nothing refers to.
        let p = unsafe {
            libc::mmap(
                self.base.add(offset) as *mut _,
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_FIXED,
                self.file.as_raw_fd(),
                offset as libc::off_t,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(Error::io(&self.path, std::io::Error::last_os_error()));
        }
        Ok(())
    }

    pub(crate) fn num_blocks(&self) -> u32 {
        (self.file_size() / self.block_size) as u32
    }
    /// The address space `open` asked the system for, and what it was granted
    /// (the same, or a half, a quarter, ... of it), bytes.
    pub(crate) fn address_space_asked(&self) -> u64 {
        self.asked as u64
    }
    pub(crate) fn address_space_granted(&self) -> u64 {
        self.reserved as u64
    }
    pub(crate) fn max_blocks(&self) -> u32 {
        (self.reserved / self.block_size) as u32
    }
    pub(crate) fn file_size(&self) -> usize {
        self.file_size.load(Acquire)
    }
    /// The whole reservation as a region: its start never moves. Only
    /// `[0, file_size())` of it is mapped to the file (the rest is `PROT_NONE`):
    /// whoever reads through the region bounds what it touches by `file_size()`
    /// (or by a count that is published after the file has grown: the control
    /// blocks' `capacity`).
    pub(crate) fn region(&self) -> MemRegion {
        // SAFETY: `[base, base + reserved)` is this value's reservation until it is
        // dropped; the part beyond the file faults instead of reading foreign memory.
        unsafe { MemRegion::new(self.base, self.reserved) }
    }

    /// `reserve` + `resize`: grows the file to `blocks` blocks. The blocks are asked
    /// of the filesystem now (`reserve_blocks_on_growth`), so that "no space" is
    /// reported here and not at the first write to a page. Returns false when the
    /// filesystem has no room (and leaves the file as it was).
    ///
    /// Takes `&self`: readers on other threads go on using the blocks there are.
    /// Two calls must not run at once (the caller holds the mutex that serializes
    /// growth of this file).
    pub(crate) fn grow(&self, blocks: u32) -> Result<bool> {
        let new_size = blocks as usize * self.block_size;
        let old = self.file_size();
        if new_size <= old {
            return Ok(true);
        }
        if new_size > self.reserved {
            return Ok(false);
        }
        if let Err(e) = self.extend_file(old, new_size) {
            let _ = self.file.set_len(old as u64);
            return if is_full_errno(&e) {
                self.last_refusal
                    .store(e.raw_os_error().unwrap_or(0), Relaxed);
                Ok(false)
            } else {
                Err(Error::io(&self.path, e))
            };
        }
        self.map_range(old, new_size - old)?;
        self.file_size.store(new_size, Release);
        Ok(true)
    }

    /// C++ `reserves_blocks()`: false once a reservation was answered "not
    /// supported": growth then only extends the file.
    pub(crate) fn reserves_blocks(&self) -> bool {
        !self.reservation_unsupported.load(Relaxed)
    }
    /// errno of the last growth refused for lack of room (0: none).
    pub(crate) fn last_refusal(&self) -> i32 {
        self.last_refusal.load(Relaxed)
    }

    fn extend_file(&self, old: usize, new_size: usize) -> std::io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: fallocate on a descriptor this value owns.
            let r = unsafe {
                libc::fallocate(
                    self.file.as_raw_fd(),
                    0,
                    old as libc::off_t,
                    (new_size - old) as libc::off_t,
                )
            };
            if r == 0 {
                return Ok(());
            }
            let e = std::io::Error::last_os_error();
            if !matches!(
                e.raw_os_error(),
                Some(libc::EOPNOTSUPP) | Some(libc::ENOSYS) | Some(libc::EINVAL)
            ) {
                return Err(e);
            }
            self.reservation_unsupported.store(true, Relaxed);
        }
        #[cfg(target_os = "macos")]
        {
            let mut store = libc::fstore_t {
                fst_flags: libc::F_ALLOCATEALL,
                fst_posmode: libc::F_PEOFPOSMODE,
                fst_offset: 0,
                fst_length: (new_size - old) as libc::off_t,
                fst_bytesalloc: 0,
            };
            // SAFETY: fcntl(F_PREALLOCATE) with a valid fstore_t on a descriptor this
            // value owns.
            let r = unsafe { libc::fcntl(self.file.as_raw_fd(), libc::F_PREALLOCATE, &mut store) };
            if r != 0 {
                let e = std::io::Error::last_os_error();
                if is_full_errno(&e) {
                    return Err(e);
                }
                // not supported by this filesystem: the plain extension below
                self.reservation_unsupported.store(true, Relaxed);
            }
        }
        let _ = old;
        self.file.set_len(new_size as u64)
    }

    /// `truncate`: shrinks the file to `blocks` blocks; the address range goes back
    /// to the reservation.
    ///
    /// # Safety
    ///
    /// The caller must serialize this with `grow` (the allocator holds its
    /// provider lock across the cut), and must guarantee no session or reader
    /// can reach the blocks being cut (the allocator's compaction lock with
    /// quiescent sessions in `force_defrag`, or `close` with no session alive).
    pub(crate) unsafe fn truncate(&self, blocks: u32) -> Result<()> {
        let new_size = blocks as usize * self.block_size;
        let file_size = self.file_size();
        if new_size >= file_size {
            return Ok(());
        }
        // SAFETY: MAP_FIXED over the tail of this value's own mapping; the caller
        // (the allocator, at close) holds no reference into the blocks it gives up.
        let p = unsafe {
            libc::mmap(
                self.base.add(new_size) as *mut _,
                file_size - new_size,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(Error::io(&self.path, std::io::Error::last_os_error()));
        }
        self.file
            .set_len(new_size as u64)
            .map_err(|e| Error::io(&self.path, e))?;
        self.file_size.store(new_size, Release);
        Ok(())
    }

    /// `mprotect` over `[offset, offset + len)` of the mapping.
    pub(crate) fn protect(&self, offset: usize, len: usize, writable: bool) -> Result<()> {
        assert!(offset + len <= self.file_size());
        let prot = if writable {
            libc::PROT_READ | libc::PROT_WRITE
        } else {
            libc::PROT_READ
        };
        // SAFETY: mprotect inside this value's own mapping; the pages made
        // read-only hold synced objects, which are never written again (a session
        // modifies only what lies at or after the segment's `_first_write_pos`).
        let ask = || unsafe { libc::mprotect(self.base.add(offset) as *mut _, len, prot) };
        if writable {
            // (a segment handed out again: not part of a flush)
            if ask() != 0 {
                return Err(Error::io(&self.path, std::io::Error::last_os_error()));
            }
            return Ok(());
        }
        flush_call(&self.path, FlushCall::Mprotect, ask)
    }
    /// `msync(MS_SYNC)` over `[offset, offset + len)`, asked again while it is
    /// interrupted (C++ `durable_msync`).
    pub(crate) fn msync(&self, offset: usize, len: usize) -> Result<()> {
        assert!(offset + len <= self.file_size());
        flush_call(&self.path, FlushCall::Msync, || {
            // SAFETY: msync inside this value's own mapping.
            unsafe { libc::msync(self.base.add(offset) as *mut _, len, libc::MS_SYNC) }
        })
    }
    /// `fsync` (`F_FULLFSYNC` when `full`).
    pub(crate) fn fsync(&self, full: bool) -> Result<()> {
        fsync_file(&self.file, &self.path, full)
    }
    /// `block_allocator::sync`: the whole mapping, then the file.
    pub(crate) fn sync(&self, full: bool) -> Result<()> {
        let size = self.file_size();
        if size != 0 {
            self.msync(0, size)?;
        }
        self.fsync(full)
    }
    /// `MADV_RANDOM` over the mapping (advice; failure ignored).
    pub(crate) fn advise_random(&self) {
        let size = self.file_size();
        if size != 0 {
            // SAFETY: advice on this value's own mapping.
            unsafe { libc::madvise(self.base as *mut _, size, libc::MADV_RANDOM) };
        }
    }
}

impl Drop for BlockAllocator {
    fn drop(&mut self) {
        // SAFETY: unmaps the whole reservation, which contains the file mapping.
        unsafe { libc::munmap(self.base as *mut _, self.reserved) };
        crate::mapping::unlock(&self.file);
    }
}
