//! `sal/mapping.hpp` and the mapping half of `sal/block_allocator.hpp`, read-only:
//! a whole file mapped `PROT_READ`.
//!
//! The C++ read-only open maps the segment file `PROT_READ` and the control files
//! copy-on-write (its readers still bump reference counts and reader-lock slots in
//! private pages). This reader changes nothing, so every file is mapped read-only
//! and opened `O_RDONLY`: the files cannot be modified through it.

use crate::error::{Error, Result};
use std::fs::File;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

/// A file mapped read-only for the life of this value, with a shared advisory lock
/// held on it (`flock(LOCK_SH | LOCK_NB)`, as `sal::mapping` and
/// `sal::block_allocator` take in their read-only modes).
pub struct Mapping {
    ptr: *const u8,
    len: usize,
    path: PathBuf,
    // Keeps the descriptor, and with it the lock, for as long as the mapping.
    _file: File,
}

// SAFETY: the mapping is read-only memory that is never written through this type;
// sharing or sending a pointer to it between threads is as safe as sharing `&[u8]`.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Mapping {
    /// Opens `path` read-only, takes the shared lock, maps the whole file.
    pub fn open_read_only(path: &Path) -> Result<Mapping> {
        let file = File::open(path).map_err(|e| Error::io(path, e))?;
        // SAFETY: flock on a descriptor this function owns.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
            let err = std::io::Error::last_os_error();
            return Err(if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                Error::Locked {
                    path: path.to_path_buf(),
                }
            } else {
                Error::io(path, err)
            });
        }
        let len = file.metadata().map_err(|e| Error::io(path, e))?.len();
        let len = usize::try_from(len)
            .map_err(|_| Error::corrupt("file larger than the address space"))?;
        if len == 0 {
            return Ok(Mapping {
                ptr: core::ptr::NonNull::<u8>::dangling().as_ptr(),
                len: 0,
                path: path.to_path_buf(),
                _file: file,
            });
        }
        // SAFETY: a fresh read-only mapping of `len` bytes of a file this function
        // holds open; the kernel chooses the address. MAP_SHARED as the C++ maps
        // its segment file read-only; with PROT_READ on an O_RDONLY descriptor
        // nothing can be written through it.
        let ptr = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(Error::io(path, std::io::Error::last_os_error()));
        }
        Ok(Mapping {
            ptr: ptr as *const u8,
            len,
            path: path.to_path_buf(),
            _file: file,
        })
    }

    /// The mapped bytes.
    #[inline(always)]
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: `ptr` is the start of a live PROT_READ mapping of `len` bytes (or
        // dangling with len 0), valid until `self` is dropped. Invariant relied on:
        // no process truncates the file below `len` while it is mapped (a store's
        // files only shrink under the exclusive lock this mapping's shared lock
        // excludes).
        unsafe { core::slice::from_raw_parts(self.ptr, self.len) }
    }
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// `madvise(MADV_RANDOM)` over the mapping, as the C++ sets for unpinned
    /// segments. Advice only; failure is ignored.
    pub fn advise_random(&self) {
        if self.len != 0 {
            // SAFETY: advice on this value's own mapping.
            unsafe { libc::madvise(self.ptr as *mut libc::c_void, self.len, libc::MADV_RANDOM) };
        }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        if self.len != 0 {
            // SAFETY: unmaps exactly the mapping made in `open_read_only`; no borrow
            // of `bytes()` can outlive `self`.
            unsafe { libc::munmap(self.ptr as *mut libc::c_void, self.len) };
        }
    }
}
