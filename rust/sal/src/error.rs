//! Errors of the store. The C++ throws `std::runtime_error`,
//! `sal::incompatible_store` and `std::system_error` in the same places.

use std::fmt;
use std::io;
use std::path::PathBuf;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    /// A file of the store could not be opened, locked or mapped.
    Io { path: PathBuf, source: io::Error },
    /// A writer holds the store (its exclusive `flock`): C++ `block_allocator` and
    /// `mapping` refuse a read-only open in the same case.
    Locked { path: PathBuf },
    /// `sal::incompatible_store`: the `header` file does not carry a layout stamp
    /// this reader knows. Nothing else of the store was read.
    IncompatibleStore {
        path: PathBuf,
        found_magic: u64,
        found_layout: u64,
    },
    /// The store was not closed by its last read-write owner (`shutdown` record), or
    /// was never completely created. Recovery writes, so a read-only open refuses
    /// (C++ `radix_tree::recover_before_use`).
    NotCleanlyClosed { path: PathBuf },
    /// The bytes do not have the form the format requires. The reader stops instead
    /// of reading out of bounds.
    Corrupt(String),
    /// The store holds something this reader does not read.
    Unsupported(String),
    /// A typed value was read as plain bytes (C++ `sal_art_ref::invalid_type`).
    InvalidType { stored: u16 },
    /// `sal::storage_full`: the store cannot give the room a write asked for
    /// (`max_database_size`, the disk, or the control-block files). It is returned
    /// before the write has changed anything: the tree is as it was, reads go on,
    /// and removes may still succeed (they may use the reserve).
    /// C++ `sal::storage_full`: the store has no room for a write. Returned
    /// before the write has changed anything.
    StorageFull(Box<StorageFull>),
    /// `sal::recovery_error`: recovery found that the store cannot be trusted (a
    /// reference reachable from a root has no object behind it, or a reachable
    /// object does not match its checksum). Nothing was freed or reclaimed.
    Recovery(String),
    /// `sal::reference_limit_error`: an object cannot have more than 262,080 references.
    ReferenceLimit,
    /// An argument outside the contract (a key longer than 1,024 bytes, a root index
    /// beyond 1,023).
    InvalidArgument(String),
    /// A flush of the store failed: `operation` (an `msync`, an `fsync`, the
    /// `mprotect` of a sync) on `path` with `os_error`. What the device holds
    /// is unknown from then on, and asking again proves nothing (after a
    /// failed write-back the system may answer the next flush with success
    /// and write nothing). The C++ engine ends the process there
    /// (`sal::fail_durable_io`, exit code 74). This one does not end a
    /// process it is a library of: the failure becomes the store's
    /// ([`crate::Allocator::flush_failure`]). Every sync, commit and close of
    /// the store after it returns this same error without flushing anything,
    /// nothing more is reported durable, and the store is not marked closed,
    /// so its next read-write open recovers it. Whoever owns the process
    /// should end it ([`FLUSH_FAILURE_EXIT_CODE`]).
    FlushFailed {
        operation: &'static str,
        path: PathBuf,
        os_error: i32,
    },
}

/// C++ `sal::durable_io_failure_exit_code`: what a process ends with when a
/// flush of its store failed ([`Error::FlushFailed`]).
pub const FLUSH_FAILURE_EXIT_CODE: i32 = 74;

/// C++ `storage_full::bound`: which limit refused a write, or is the one in
/// force ([`crate::StorageUsage::bound`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum StorageBound {
    /// The store reached the size its configuration allows
    /// (`max_database_size`).
    #[default]
    ConfiguredSize,
    /// The filesystem cannot give the store another segment: free space less
    /// the configured margin (`min_free_disk_space`) is below one segment, or
    /// the operating system refused to reserve the blocks (`os_error`).
    DiskSpace,
}

/// C++ `sal::storage_full` (`psitri::storage_full`): the fields of a refused
/// write, with the C++ names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StorageFull {
    /// The message.
    pub what: String,
    /// Which limit refused the write.
    pub which: StorageBound,
    /// The size the store may not exceed just now (0: not known).
    pub limit_bytes: u64,
    /// The store's size when the write was refused (0: not known).
    pub size_bytes: u64,
    /// Free space the filesystem reported.
    pub disk_free_bytes: u64,
    /// The margin kept free (`min_free_disk_space`).
    pub disk_margin_bytes: u64,
    /// errno of a refused block reservation, else 0.
    pub os_error: i32,
}

impl Error {
    /// The fields of a `storage_full` (C++ `catch (const storage_full& e)`);
    /// `None` for every other error.
    pub fn storage_full(&self) -> Option<&StorageFull> {
        match self {
            Error::StorageFull(full) => Some(full),
            _ => None,
        }
    }
    /// A `storage_full` of which only the message is known (a file of control
    /// blocks that cannot grow): the numbers are 0, "not known", as in C++.
    pub(crate) fn full(what: impl Into<String>) -> Self {
        Error::StorageFull(Box::new(StorageFull {
            what: what.into(),
            which: StorageBound::DiskSpace,
            ..StorageFull::default()
        }))
    }
    pub fn corrupt(what: impl Into<String>) -> Self {
        Error::Corrupt(what.into())
    }
    pub(crate) fn io(path: &std::path::Path, source: io::Error) -> Self {
        Error::Io {
            path: path.to_path_buf(),
            source,
        }
    }
    /// Whether this is the store's flush failure ([`Error::FlushFailed`]):
    /// the one error after which the process should end.
    pub fn is_flush_failure(&self) -> bool {
        matches!(self, Error::FlushFailed { .. })
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io { path, source } => write!(f, "sal: {}: {}", path.display(), source),
            Error::Locked { path } => write!(
                f,
                "sal: {} is held by a writer (exclusive lock); a read-only open needs the store closed",
                path.display()
            ),
            Error::IncompatibleStore { path, found_magic, found_layout } => write!(
                f,
                "sal: the store at {} was written by an incompatible version of the storage format \
                 (its `header` file carries magic {:#x} and layout stamp {}); nothing in it was read",
                path.display(),
                found_magic,
                found_layout
            ),
            Error::NotCleanlyClosed { path } => write!(
                f,
                "sal: the store at {} was not shut down cleanly (or was never completely created); \
                 recovery requires a read-write open",
                path.display()
            ),
            Error::Corrupt(what) => write!(f, "sal: corrupt store: {what}"),
            Error::Unsupported(what) => write!(f, "sal: unsupported: {what}"),
            Error::InvalidType { stored } => {
                write!(f, "sal_art_ref: value is type {stored}, read as type 0")
            }
            Error::StorageFull(full) => write!(f, "sal: store full: {}", full.what),
            Error::Recovery(what) => write!(f, "sal: recovery: {what}"),
            Error::ReferenceLimit => {
                write!(f, "sal: an object cannot have more than 262,080 references")
            }
            Error::InvalidArgument(what) => write!(f, "sal: invalid argument: {what}"),
            Error::FlushFailed { operation, path, os_error } => write!(
                f,
                "sal: durability failure: {operation} of {} failed ({}); what the device holds \
                 is unknown, nothing more of this store is flushed or reported durable, and its \
                 next read-write open recovers it",
                path.display(),
                io::Error::from_raw_os_error(*os_error)
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}
