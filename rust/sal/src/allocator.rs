//! `sal/allocator.hpp`, read-only: a store's files, its roots, and the resolution of
//! a `ptr_address` to an object.
//!
//! Files of a store directory (C++ `allocator::allocator`):
//!
//! | file | what |
//! |---|---|
//! | `header` | `mapped_memory::allocator_state`: the layout stamp and the allocator's process-shared state |
//! | `roots` | 1,024 [`RootObjectRecord`]s |
//! | `segs` | the segments, 32 MiB each; an object is at `location.absolute_address()` |
//! | `ptrs/` | the control blocks ([`crate::control_block_alloc`]) |
//! | `iref/` | the Large Engine's per-range share counters (not read) |
//! | `shutdown` | the shutdown record ([`crate::shutdown_record`]) |
//! | `types.bin` | the object types the store was written with |
//! | `session_ops.bin` | statistics (not read) |

use crate::alloc_header::{AllocHeader, HeaderType};
use crate::config::SEGMENT_SIZE;
use crate::control_block::ControlBlockData;
use crate::control_block_alloc::ControlBlockAlloc;
use crate::error::{Error, Result};
use crate::mapped_memory::allocator_state as state;
use crate::mapped_memory::segment::SEGMENT_END_POS;
use crate::mapping::Mapping;
use crate::numbers::{PtrAddress, TreeId};
use crate::pod;
use crate::shutdown_record::{self, ShutdownState};
use core::mem::{offset_of, size_of};
use std::path::{Path, PathBuf};

/// `allocator::root_object_record`: one slot of the `roots` file. Atomics in C++.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct RootObjectRecord {
    /// `tree_id::pack()`: the root's address in the low 32 bits.
    pub tree: u64,
    /// The number of the last commit of this root.
    pub version: u64,
    /// `root_object_check(tree, version)`.
    pub check: u64,
}
// SAFETY: three u64, no padding.
unsafe impl pod::Pod for RootObjectRecord {}
const _: () = assert!(size_of::<RootObjectRecord>() == 24); // static_assert in allocator.hpp
const _: () = assert!(offset_of!(RootObjectRecord, version) == 8);

/// Number of roots: `root_object_array = std::array<root_object_record, 1024>`.
pub const ROOT_COUNT: u32 = 1024;
const ROOTS_BYTES: usize = ROOT_COUNT as usize * size_of::<RootObjectRecord>();

/// `allocator::root_object_check`.
pub const fn root_object_check(packed_tree: u64, root_version: u64) -> u64 {
    let mut x = packed_tree
        ^ (root_version
            .wrapping_add(0x9e37_79b9_7f4a_7c15)
            .wrapping_add(packed_tree << 6)
            .wrapping_add(packed_tree >> 2));
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    if x != 0 {
        x
    } else {
        1
    }
}

/// `types.bin`: "sal-type", then a 128-bit set of the header types the store's
/// writer had registered.
const TYPES_FILE_MAGIC: u64 = 0x7361_6c2d_7479_7065;

/// An object of the store: the bytes of one allocation, `alloc_header` first.
/// Its length is the header's `size()`, checked to lie inside one segment.
#[derive(Clone, Copy)]
pub struct Object<'a> {
    bytes: &'a [u8],
    header_type: HeaderType,
}
impl<'a> Object<'a> {
    /// All bytes of the allocation, header included.
    #[inline(always)]
    pub fn bytes(&self) -> &'a [u8] {
        self.bytes
    }
    #[inline(always)]
    pub fn header_type(&self) -> HeaderType {
        self.header_type
    }
    /// `alloc_header::size()`.
    #[inline(always)]
    pub fn size(&self) -> usize {
        self.bytes.len()
    }
    pub fn header(&self) -> AllocHeader {
        // An Object is only made from bytes that held a header.
        AllocHeader::read(self.bytes).expect("object shorter than its header")
    }
}

/// A store opened read-only: `sal::allocator` without sessions, allocation or
/// background threads.
pub struct Allocator {
    dir: PathBuf,
    segs: Mapping,
    roots: Mapping,
    ptrs: ControlBlockAlloc,
    layout_stamp: u64,
    registered_types: Option<u128>,
    // Held for the shared lock and for `config()`.
    header: Mapping,
}

impl Allocator {
    /// Opens the store in `dir` for reading. Fails, without having read anything
    /// else, when the `header` file's stamp is not the one the C++ built for this
    /// target writes ([`Error::IncompatibleStore`]); and when the store was not closed cleanly
    /// ([`Error::NotCleanlyClosed`]). Opens every file `O_RDONLY`, maps it
    /// `PROT_READ` and holds a shared lock on it.
    pub fn open_read_only(dir: impl AsRef<Path>) -> Result<Allocator> {
        let dir = dir.as_ref();
        // C++ database::open: "database does not exist" unless `roots` is there.
        if !dir.join("roots").is_file() {
            return Err(Error::io(
                &dir.join("roots"),
                std::io::Error::new(std::io::ErrorKind::NotFound, "database does not exist"),
            ));
        }
        // check_store_format, before any other file is looked at
        let header = Mapping::open_read_only(&dir.join("header"))?;
        let stamp = check_store_format(dir, header.bytes())?;
        // radix_tree::recover_before_use: a read-only open of a store that was not
        // closed cleanly is refused.
        if shutdown_record::read(dir) != ShutdownState::Clean {
            return Err(Error::NotCleanlyClosed {
                path: dir.to_path_buf(),
            });
        }
        let roots = Mapping::open_read_only(&dir.join("roots"))?;
        if roots.len() < ROOTS_BYTES {
            return Err(Error::corrupt(format!(
                "the roots file is {} bytes, smaller than the root table ({ROOTS_BYTES})",
                roots.len()
            )));
        }
        let ptrs = ControlBlockAlloc::open_read_only(&dir.join("ptrs"))?;
        let segs = Mapping::open_read_only(&dir.join("segs"))?;
        segs.advise_random();
        let registered_types = read_types(&dir.join("types.bin"));
        Ok(Allocator {
            dir: dir.to_path_buf(),
            segs,
            roots,
            ptrs,
            layout_stamp: stamp,
            registered_types,
            header,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
    /// The layout stamp found in the `header` file.
    pub fn layout_stamp(&self) -> u64 {
        self.layout_stamp
    }
    /// The header types the store's writers registered (`types.bin`), bit `t` for
    /// type `t`; `None` if the file is absent or not a types file.
    pub fn registered_types(&self) -> Option<u128> {
        self.registered_types
    }
    /// `allocator_state::_config` as the last writer left it.
    pub fn config(&self) -> crate::config::RuntimeConfig {
        use crate::config::RuntimeConfig as C;
        let b = self.header.bytes();
        let at = state::OFFSET_CONFIG;
        let u8_at = |o: usize| b.get(at + o).copied().unwrap_or(0);
        C {
            read_only: u8_at(offset_of!(C, read_only)),
            max_pinned_cache_size_mb: pod::u64_at(b, at + offset_of!(C, max_pinned_cache_size_mb))
                .unwrap_or(0),
            read_cache_window_sec: pod::u64_at(b, at + offset_of!(C, read_cache_window_sec))
                .unwrap_or(0),
            enable_read_cache: u8_at(offset_of!(C, enable_read_cache)),
            sync_mode: pod::u32_at(b, at + offset_of!(C, sync_mode)).unwrap_or(0) as i32,
            write_protect_on_commit: u8_at(offset_of!(C, write_protect_on_commit)),
            checksum_on_commit: u8_at(offset_of!(C, checksum_on_commit)),
            checksum_on_compact: u8_at(offset_of!(C, checksum_on_compact)),
            update_checksum_on_upsert: u8_at(offset_of!(C, update_checksum_on_upsert)),
            validate_checksum_on_compact: u8_at(offset_of!(C, validate_checksum_on_compact)),
            update_checksum_on_compact: u8_at(offset_of!(C, update_checksum_on_compact)),
            update_checksum_on_modify: u8_at(offset_of!(C, update_checksum_on_modify)),
            compact_pinned_unused_threshold_mb: u8_at(offset_of!(
                C,
                compact_pinned_unused_threshold_mb
            )),
            compact_unpinned_unused_threshold_mb: u8_at(offset_of!(
                C,
                compact_unpinned_unused_threshold_mb
            )),
            max_database_size: pod::read::<i64>(b, at + offset_of!(C, max_database_size))
                .unwrap_or(0),
            min_free_disk_space: pod::read::<i64>(b, at + offset_of!(C, min_free_disk_space))
                .unwrap_or(0),
        }
    }

    /// Number of segments in the `segs` file.
    pub fn segment_count(&self) -> u64 {
        self.segs.len() as u64 / SEGMENT_SIZE
    }
    /// The control blocks.
    pub fn control_blocks(&self) -> &ControlBlockAlloc {
        &self.ptrs
    }

    /// The record of root `index`.
    pub fn root_record(&self, index: u32) -> Result<RootObjectRecord> {
        if index >= ROOT_COUNT {
            return Err(Error::InvalidArgument(format!(
                "root index {index} out of range"
            )));
        }
        pod::read::<RootObjectRecord>(
            self.roots.bytes(),
            index as usize * size_of::<RootObjectRecord>(),
        )
        .ok_or_else(|| Error::corrupt("roots file shorter than the root table"))
    }
    /// `allocator_session::get_root`: the address of root `index`'s tree, null for
    /// an empty root.
    pub fn get_root(&self, index: u32) -> Result<PtrAddress> {
        Ok(TreeId::unpack(self.root_record(index)?.tree).root)
    }
    /// `root_object_record::version_for`: the commit number of root `index`, or
    /// `None` when the record's check word does not match its tree and version.
    pub fn root_version(&self, index: u32) -> Result<Option<u64>> {
        let r = self.root_record(index)?;
        Ok((root_object_check(r.tree, r.version) == r.check).then_some(r.version))
    }

    /// The control block word of `address`.
    #[inline(always)]
    pub fn control_block(&self, address: PtrAddress) -> Option<ControlBlockData> {
        self.ptrs.get(address)
    }

    /// `allocator_session::get_ref`: the object `address` names.
    ///
    /// Checked on every call, so that a damaged file gives an error and not a read
    /// out of bounds: the address has a control block; the block's reference count
    /// is not zero; the object's header lies inside the segment file; its `size()`
    /// is a multiple of 128, not zero, and ends inside the object area of its
    /// segment; and
    /// the header carries `address` (every object records the address it was
    /// allocated for). Not checked: the object's checksum.
    #[inline(always)]
    pub fn resolve(&self, address: PtrAddress) -> Result<Object<'_>> {
        let Some(cb) = self.ptrs.get(address) else {
            return Err(self.bad_address(address, "has no control block"));
        };
        if cb.ref_count() == 0 {
            return Err(self.bad_address(address, "names a freed object (reference count 0)"));
        }
        let offset = cb.loc().absolute_address();
        let segs = self.segs.bytes();
        let Some(tail) = usize::try_from(offset).ok().and_then(|o| segs.get(o..)) else {
            return Err(self.bad_address(address, "is located beyond the segment file"));
        };
        let Some(header) = AllocHeader::read(tail) else {
            return Err(self.bad_address(address, "is located beyond the segment file"));
        };
        let size = header.size() as u64;
        if size < AllocHeader::SIZE as u64
            || size % crate::config::CACHELINE_SIZE as u64 != 0
            || offset % SEGMENT_SIZE + size > SEGMENT_END_POS
            || size as usize > tail.len()
        {
            return Err(self.bad_address(address, "has a size that does not fit its segment"));
        }
        if header.address() != address {
            return Err(self.bad_address(address, "is located at another object"));
        }
        Ok(Object {
            bytes: &tail[..size as usize],
            header_type: header.header_type(),
        })
    }

    #[cold]
    #[inline(never)]
    fn bad_address(&self, address: PtrAddress, why: &str) -> Error {
        Error::corrupt(format!("address {} {why}", address.0))
    }
}

/// C++ `check_store_format`, for a reader: the stamp must be a known one and the
/// header complete. (A header that was never stamped is a store still being
/// created; the C++ writer goes on to create it, a reader has nothing to read.)
fn check_store_format(dir: &Path, header: &[u8]) -> Result<u64> {
    let magic = pod::u64_at(header, state::OFFSET_MAGIC);
    let layout = pod::u64_at(header, state::OFFSET_LAYOUT);
    let (Some(magic), Some(layout)) = (magic, layout) else {
        // empty, or too short to be a header of any format
        return if header.is_empty() {
            Err(Error::NotCleanlyClosed {
                path: dir.to_path_buf(),
            })
        } else {
            Err(Error::IncompatibleStore {
                path: dir.to_path_buf(),
                found_magic: magic.unwrap_or(0),
                found_layout: 0,
            })
        };
    };
    // Only the stamp of this target's layout is accepted, as in C++: a store written
    // where the cache line is 64 bytes is refused where it is 128 and the reverse
    // (see mapped_memory::allocator_state).
    if magic == state::HEADER_MAGIC && layout == state::NATIVE_LAYOUT_STAMP {
        if let Some(struct_size) = state::layout_of_stamp(layout) {
            if header.len() >= struct_size {
                return Ok(layout);
            }
        }
    }
    if magic == 0 && (layout == 0 || layout == state::NATIVE_LAYOUT_STAMP) {
        // never stamped, or being created when its owner died: nothing to read yet.
        // (An all-zero stamp over a non-zero configuration is a header of an older
        // format in C++; for a reader both are "cannot be read".)
        let head = &header[16..header.len().min(256)];
        if layout != 0 || head.iter().all(|&b| b == 0) {
            return Err(Error::NotCleanlyClosed {
                path: dir.to_path_buf(),
            });
        }
    }
    Err(Error::IncompatibleStore {
        path: dir.to_path_buf(),
        found_magic: magic,
        found_layout: layout,
    })
}

fn read_types(path: &Path) -> Option<u128> {
    let bytes = std::fs::read(path).ok()?;
    if pod::u64_at(&bytes, 0)? != TYPES_FILE_MAGIC {
        return None;
    }
    let lo = pod::u64_at(&bytes, 8)?;
    let hi = pod::u64_at(&bytes, 16)?;
    Some(lo as u128 | (hi as u128) << 64)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn empty_root_record_checks() {
        // a fresh record is store(null_tree_id, 0)
        let null = TreeId {
            root: crate::numbers::NULL_PTR_ADDRESS,
        }
        .pack();
        assert_eq!(null, 0xFFFF_FFFF);
        assert_ne!(root_object_check(null, 0), 0);
        assert_ne!(root_object_check(null, 0), root_object_check(null, 1));
    }
    #[test]
    fn stamps() {
        assert_eq!(
            state::AllocatorState64::LAYOUT_STAMP,
            (1 << 48) | 93_616_640
        );
        assert_eq!(
            state::AllocatorState128::LAYOUT_STAMP,
            (1 << 48) | 93_637_376
        );
        let mut h = vec![0u8; 64];
        // unknown layout version
        h[0..8].copy_from_slice(&state::HEADER_MAGIC.to_le_bytes());
        h[8..16].copy_from_slice(&((2u64 << 48) | 93_637_376).to_le_bytes());
        assert!(matches!(
            check_store_format(Path::new("x"), &h),
            Err(Error::IncompatibleStore { .. })
        ));
        // the other line size's layout
        let other = if state::HARDWARE_CACHELINE_SIZE == 128 {
            state::AllocatorState64::LAYOUT_STAMP
        } else {
            state::AllocatorState128::LAYOUT_STAMP
        };
        let mut big = vec![0u8; 93_637_376];
        big[0..8].copy_from_slice(&state::HEADER_MAGIC.to_le_bytes());
        big[8..16].copy_from_slice(&other.to_le_bytes());
        assert!(matches!(
            check_store_format(Path::new("x"), &big),
            Err(Error::IncompatibleStore { .. })
        ));
        big[8..16].copy_from_slice(&state::NATIVE_LAYOUT_STAMP.to_le_bytes());
        assert_eq!(
            check_store_format(Path::new("x"), &big).unwrap(),
            state::NATIVE_LAYOUT_STAMP
        );
        // this target's stamp but a truncated header
        h[8..16].copy_from_slice(&state::NATIVE_LAYOUT_STAMP.to_le_bytes());
        assert!(matches!(
            check_store_format(Path::new("x"), &h),
            Err(Error::IncompatibleStore { .. })
        ));
        // never stamped
        let z = vec![0u8; 4096];
        assert!(matches!(
            check_store_format(Path::new("x"), &z),
            Err(Error::NotCleanlyClosed { .. })
        ));
    }
}
