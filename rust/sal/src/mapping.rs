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

/// Whether a writer holds the store in `dir`: an exclusive lock on any of
/// its files (the store's files directly in `dir` and one directory down;
/// every mapped file is locked by its owner). False when there is no store
/// there.
pub fn store_lock_held(dir: &Path) -> bool {
    fn held(path: &Path) -> bool {
        let Ok(file) = File::open(path) else {
            return false;
        };
        // SAFETY: flock on a descriptor this function owns.
        let refused = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0;
        if refused {
            return std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK);
        }
        // (the shared lock this took, given back now and not with the close:
        // see `unlock`)
        unlock(&file);
        false
    }
    fn any_held(dir: &Path, deeper: bool) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        entries.flatten().any(|entry| {
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_file() => held(&path),
                Ok(kind) if kind.is_dir() && deeper => any_held(&path, false),
                _ => false,
            }
        })
    }
    any_held(dir, true)
}
/// Waits until no writer holds the store in `dir`, or `timeout` has passed;
/// true when none does.
///
/// For whoever opens a store right after its writer process was killed or
/// has exited: the operating system gives a dead process's file locks up
/// when the last reference to its open files is dropped, and that can be an
/// instant AFTER the process has been reaped (Linux finishes closing the
/// files of an exiting task from a work queue). An open made in that
/// instant is refused with [`Error::Locked`] although nobody holds the
/// store. A node that restarts itself after a crash should wait here first.
pub fn wait_store_unlocked(dir: &Path, timeout: std::time::Duration) -> bool {
    let end = std::time::Instant::now() + timeout;
    loop {
        if !store_lock_held(dir) {
            return true;
        }
        if std::time::Instant::now() >= end {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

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
    /// The mapping as a region for atomic loads (nothing is written through it:
    /// the pages are `PROT_READ`).
    pub(crate) fn region(&self) -> MemRegion {
        // SAFETY: the mapping lives as long as `self`; callers keep `self` beside
        // the region.
        unsafe { MemRegion::new(self.ptr as *mut u8, self.len) }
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
        unlock(&self._file);
    }
}

/// A span of mapped memory that is read and written through raw pointers: the
/// files a writer maps `PROT_READ | PROT_WRITE` and shares with whoever else maps
/// them (later: reader sessions, the compactor).
///
/// # The invariant every accessor relies on
///
/// Nothing ever holds a `&[u8]` or `&mut [u8]` over the bytes these accessors
/// touch: they are used for the bookkeeping words of the files (the `header`
/// file, the control blocks, the free maps, the root records, the segment
/// footers and sync headers), never for the bytes of an object. Objects are
/// handed out as slices by [`crate::Allocator::resolve`] and by the session's
/// allocation and modification closures, under the borrow rules described there.
#[derive(Clone, Copy)]
pub(crate) struct MemRegion {
    ptr: *mut u8,
    len: usize,
}
// SAFETY: a pointer and a length; what is done through them is governed by the
// invariant above, which does not depend on the thread.
unsafe impl Send for MemRegion {}
unsafe impl Sync for MemRegion {}

macro_rules! atomic_accessor {
    ($name:ident, $ty:ty) => {
        /// The atomic at `offset`. Panics if it does not lie inside the region or
        /// is misaligned (both are constants of the layout, not data).
        #[inline(always)]
        pub(crate) fn $name(&self, offset: usize) -> &$ty {
            assert!(
                offset % core::mem::align_of::<$ty>() == 0
                    && offset + core::mem::size_of::<$ty>() <= self.len
            );
            // SAFETY: in bounds and aligned (just checked, the mapping is page
            // aligned); the memory is mapped for as long as the owner of this
            // region lives, which outlives every borrow of `self`; an atomic may
            // be shared and written through a shared reference; no `&mut` to
            // these bytes exists (the invariant of MemRegion).
            unsafe { &*(self.ptr.add(offset) as *const $ty) }
        }
    };
}

impl MemRegion {
    pub(crate) const EMPTY: MemRegion = MemRegion {
        ptr: core::ptr::null_mut(),
        len: 0,
    };
    /// # Safety
    /// `[ptr, ptr + len)` must stay mapped readable (and writable, if anything is
    /// written through the region) for as long as the region or anything borrowed
    /// from it is used.
    pub(crate) unsafe fn new(ptr: *mut u8, len: usize) -> Self {
        MemRegion { ptr, len }
    }
    pub(crate) fn len(&self) -> usize {
        self.len
    }
    pub(crate) fn ptr(&self) -> *mut u8 {
        self.ptr
    }
    atomic_accessor!(atomic_u64, core::sync::atomic::AtomicU64);
    atomic_accessor!(atomic_u32, core::sync::atomic::AtomicU32);
    atomic_accessor!(atomic_u16, core::sync::atomic::AtomicU16);
    atomic_accessor!(atomic_u8, core::sync::atomic::AtomicU8);

    /// An unaligned load of plain data.
    #[inline(always)]
    pub(crate) fn read<T: crate::pod::Pod>(&self, offset: usize) -> T {
        assert!(offset + core::mem::size_of::<T>() <= self.len);
        // SAFETY: in bounds (just checked), `T: Pod`, unaligned read; the bytes are
        // bookkeeping words no reference covers (the invariant of MemRegion).
        unsafe { core::ptr::read_unaligned(self.ptr.add(offset) as *const T) }
    }
    /// An unaligned store of plain data.
    #[inline(always)]
    pub(crate) fn write<T: crate::pod::Pod>(&self, offset: usize, value: T) {
        assert!(offset + core::mem::size_of::<T>() <= self.len);
        // SAFETY: as `read`; the mapping is writable (only writers store).
        unsafe { core::ptr::write_unaligned(self.ptr.add(offset) as *mut T, value) }
    }
    pub(crate) fn fill(&self, offset: usize, len: usize, byte: u8) {
        assert!(offset.checked_add(len).is_some_and(|end| end <= self.len));
        // SAFETY: in bounds; bookkeeping bytes no reference covers.
        unsafe { core::ptr::write_bytes(self.ptr.add(offset), byte, len) }
    }
    pub(crate) fn copy_in(&self, offset: usize, bytes: &[u8]) {
        assert!(offset
            .checked_add(bytes.len())
            .is_some_and(|end| end <= self.len));
        // SAFETY: in bounds; `bytes` is not part of this region's bookkeeping words.
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr.add(offset), bytes.len()) }
    }
    /// # Safety
    /// No `&mut [u8]` overlapping `[offset, offset + len)` may exist while the
    /// returned slice is alive, and nothing may write those bytes through this
    /// region meanwhile.
    #[inline(always)]
    pub(crate) unsafe fn slice<'a>(&self, offset: usize, len: usize) -> &'a [u8] {
        debug_assert!(offset + len <= self.len);
        core::slice::from_raw_parts(self.ptr.add(offset), len)
    }
    /// # Safety
    /// No other reference overlapping `[offset, offset + len)` may exist while the
    /// returned slice is alive.
    #[inline(always)]
    pub(crate) unsafe fn slice_mut<'a>(&self, offset: usize, len: usize) -> &'a mut [u8] {
        debug_assert!(offset + len <= self.len);
        core::slice::from_raw_parts_mut(self.ptr.add(offset), len)
    }
}

/// Gives the advisory lock held through `file` up now, ahead of the close
/// that follows. Called when a locked file of a store is given up, after it
/// has been unmapped.
///
/// A lock taken with `flock` belongs to the open file, not to the descriptor,
/// and closing the descriptor releases it only when no copy of the descriptor
/// is left (on Linux: and no mapping made through it). A child process has a
/// copy of every descriptor of its parent from its fork until its exec,
/// close-on-exec or not: a store closed while any thread of the process is
/// starting a child would stay locked until that exec, and an open of it made
/// in that time would be refused ([`Error::Locked`]) although the close has
/// returned. `LOCK_UN` releases the lock whatever copies exist. (C++:
/// `sal::mapping::~mapping`, `sal::block_allocator::~block_allocator`.)
///
/// What follows from "whatever copies exist": a forked child that does not
/// leave by exec or `_exit` but drops a store it inherited open now unlocks
/// that store for its parent too, where before it only closed its own copy of
/// the descriptors. A child must not run this code on what it inherited.
pub(crate) fn unlock(file: &File) {
    // SAFETY: flock on a descriptor the caller owns.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
}

pub(crate) fn flock_exclusive(file: &File, path: &Path) -> Result<()> {
    // SAFETY: flock on a descriptor the caller owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            Error::Locked {
                path: path.to_path_buf(),
            }
        } else {
            Error::io(path, err)
        });
    }
    Ok(())
}

/// `sal::mapping` opened `access_mode::read_write`: a file of a fixed size mapped
/// shared and writable, with the exclusive lock the C++ takes (`LOCK_EX`).
pub(crate) struct MappingRw {
    region: MemRegion,
    path: PathBuf,
    file: File,
    /// The file had no bytes when it was opened.
    created: bool,
}
impl MappingRw {
    /// Opens (creating it if absent) `path`, takes the exclusive lock, makes the
    /// file at least `min_size` bytes and maps all of it.
    pub(crate) fn open(path: &Path, min_size: usize) -> Result<MappingRw> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|e| Error::io(path, e))?;
        flock_exclusive(&file, path)?;
        let mut len = file.metadata().map_err(|e| Error::io(path, e))?.len() as usize;
        let created = len == 0;
        if len < min_size {
            file.set_len(min_size as u64)
                .map_err(|e| Error::io(path, e))?;
            len = min_size;
        }
        // SAFETY: a fresh shared mapping of `len` bytes of a file this value keeps
        // open; the kernel chooses the address.
        let ptr = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(Error::io(path, std::io::Error::last_os_error()));
        }
        Ok(MappingRw {
            // SAFETY: the mapping lives until Drop.
            region: unsafe { MemRegion::new(ptr as *mut u8, len) },
            path: path.to_path_buf(),
            file,
            created,
        })
    }
    pub(crate) fn region(&self) -> MemRegion {
        self.region
    }
    pub(crate) fn created(&self) -> bool {
        self.created
    }
    /// `mapping::sync`: `msync(MS_SYNC)` and `fsync` (`F_FULLFSYNC` when `full`).
    pub(crate) fn sync(&self, full: bool) -> Result<()> {
        flush_call(&self.path, FlushCall::Msync, || {
            // SAFETY: msync over this value's own mapping.
            unsafe {
                libc::msync(
                    self.region.ptr() as *mut _,
                    self.region.len(),
                    libc::MS_SYNC,
                )
            }
        })?;
        fsync_file(&self.file, &self.path, full)
    }
}
impl Drop for MappingRw {
    fn drop(&mut self) {
        // SAFETY: unmaps exactly the mapping made in `open`.
        unsafe { libc::munmap(self.region.ptr() as *mut _, self.region.len()) };
        unlock(&self.file);
    }
}

/// The calls a flush is made of: what a test can make fail
/// ([`testing_fail_flush`]). `F_FULLFSYNC` counts as an `fsync`; `Mprotect`
/// is the protection a sync puts on what it closes.
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FlushCall {
    Msync,
    Fsync,
    Mprotect,
}

thread_local! {
    /// The call to fail, how many of its kind go through first, and the errno.
    static TESTING_FLUSH_FAULT: core::cell::Cell<Option<(FlushCall, u32, i32)>> =
        const { core::cell::Cell::new(None) };
    /// Calls of each kind this thread has made, a failed one included.
    static TESTING_FLUSH_CALLS: core::cell::Cell<[u64; 3]> =
        const { core::cell::Cell::new([0; 3]) };
    /// What to run in front of a call, and how many of its kind go first.
    static TESTING_FLUSH_PAUSE: core::cell::RefCell<Option<TestingPause>> =
        const { core::cell::RefCell::new(None) };
}
type TestingPause = (FlushCall, u32, Box<dyn FnOnce()>);
/// [testing] On the calling thread: once `skip` more calls of `call` have gone
/// through, the next one fails with `errno`, once, without the system being
/// asked. (The C++ tests put their own `msync` and `fsync` in front of the
/// system's: `tests/durability/fault_driver.cpp`.)
#[doc(hidden)]
pub fn testing_fail_flush(call: FlushCall, skip: u32, errno: i32) {
    TESTING_FLUSH_FAULT.with(|fault| fault.set(Some((call, skip, errno))));
}
/// [testing] On the calling thread: once `skip` more calls of `call` have gone
/// through, `run` is called in front of the next one, once: with this thread
/// inside a sync or a commit, at a point a test chooses (another thread's
/// flush fails meanwhile).
#[doc(hidden)]
pub fn testing_before_flush(call: FlushCall, skip: u32, run: Box<dyn FnOnce()>) {
    TESTING_FLUSH_PAUSE.with(|pause| *pause.borrow_mut() = Some((call, skip, run)));
}
/// [testing] How many calls of `call` the calling thread has made so far.
#[doc(hidden)]
pub fn testing_flush_calls(call: FlushCall) -> u64 {
    TESTING_FLUSH_CALLS.with(|calls| calls.get()[call as usize])
}
/// Counts the call, and answers with the errno a test asked for it.
fn testing_fault(call: FlushCall) -> Option<i32> {
    // (`try_with`: this one has a destructor, and a store dropped by a
    // thread that is ending may flush after it has run. Nothing is armed then.)
    let run = TESTING_FLUSH_PAUSE.try_with(|pause| {
        let mut pause = pause.borrow_mut();
        match pause.as_mut() {
            Some((wanted, 0, _)) if *wanted == call => pause.take().map(|(_, _, run)| run),
            Some((wanted, skip, _)) if *wanted == call => {
                *skip -= 1;
                None
            }
            _ => None,
        }
    });
    if let Ok(Some(run)) = run {
        run();
    }
    TESTING_FLUSH_CALLS.with(|calls| {
        let mut made = calls.get();
        made[call as usize] += 1;
        calls.set(made);
    });
    TESTING_FLUSH_FAULT.with(|fault| match fault.get() {
        Some((wanted, 0, errno)) if wanted == call => {
            fault.set(None);
            Some(errno)
        }
        Some((wanted, skip, errno)) if wanted == call => {
            fault.set(Some((wanted, skip - 1, errno)));
            None
        }
        _ => None,
    })
}

/// One call of a flush (`ask` returns what the system call returned), asked
/// again while it is interrupted: C++ `checked_durable_io`. Any other failure
/// is returned; whoever flushes for a sync or a commit makes it the store's
/// ([`crate::Allocator::flush_failure`]).
pub(crate) fn flush_call(
    path: &Path,
    call: FlushCall,
    mut ask: impl FnMut() -> libc::c_int,
) -> Result<()> {
    loop {
        let err = match testing_fault(call) {
            Some(errno) => std::io::Error::from_raw_os_error(errno),
            None => {
                if ask() == 0 {
                    return Ok(());
                }
                std::io::Error::last_os_error()
            }
        };
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(Error::io(path, err));
        }
    }
}

/// `durable_fsync`.
pub(crate) fn fsync_file(file: &File, path: &Path, full: bool) -> Result<()> {
    #[cfg(target_os = "macos")]
    if full {
        return flush_call(path, FlushCall::Fsync, || {
            // SAFETY: fcntl on a descriptor the caller owns.
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) }
        });
    }
    let _ = full;
    // `fsync(2)`, as the C++ `durable_fsync` calls it: not `File::sync_all`, which
    // on macOS is `F_FULLFSYNC` (a flush of the drive's cache, an order of
    // magnitude slower, and what `sync_type::full` is for).
    flush_call(path, FlushCall::Fsync, || {
        // SAFETY: fsync on a descriptor the caller owns.
        unsafe { libc::fsync(file.as_raw_fd()) }
    })
}
