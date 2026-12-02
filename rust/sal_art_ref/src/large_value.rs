//! `sal_art_ref/large_value.hpp` and `value_read.hpp`: values in more than one
//! allocation.
//!
//! A chunked value is a `key_val_node` (the head: key, directory, first payload)
//! and one `value_chunk` per directory entry. Entry `i` says where in the value
//! chunk `i` begins; the first entry's start is the length of the head's payload,
//! and the last chunk ends at `value_len`.

use crate::key_val_node::KeyValNode;
use crate::radix_type_ids;
use core::mem::{offset_of, size_of};
use sal::{pod, AllocHeader, Allocator, Error, PtrAddress, Result};

/// `sal_art_ref::value_chunk`, the fixed part: `[ alloc_header | payload_size | data ]`.
#[derive(Clone, Copy)]
#[repr(C, packed)]
pub struct ValueChunkHeader {
    pub header: AllocHeader,
    pub payload_size: u32,
}
const _: () = assert!(size_of::<ValueChunkHeader>() == 20); // static_assert
const OFFSET_PAYLOAD_SIZE: usize = offset_of!(ValueChunkHeader, payload_size);

/// `large_value_detail::split_threshold`.
pub const SPLIT_THRESHOLD: u32 = 2 * 1024 * 1024;
/// `large_value_detail::minimum_tail`.
pub const MINIMUM_TAIL: u32 = 64 * 1024;
/// `large_value_detail::chunk_capacity`: payload bytes of a chunk that fills an
/// allocation of the largest size.
pub const CHUNK_CAPACITY: u64 = sal::config::MAX_OBJECT_SIZE - size_of::<ValueChunkHeader>() as u64;
/// `large_value_detail::max_value_size`.
pub const MAX_VALUE_SIZE: u64 = u32::MAX as u64;

fn bad(what: &'static str) -> Error {
    Error::corrupt(format!("invalid large value: {what}"))
}

/// `value_detail::read` for a whole chunked value: assembles it from the head at
/// `head_addr` and its continuations, with the checks the C++ makes (directory
/// order, contiguity, chunk type, chunk length) and one more: the directory cannot
/// promise more bytes than its chunks could hold, checked before anything is
/// allocated.
pub fn read_chunked(
    alloc: &Allocator,
    head: &KeyValNode<'_>,
    head_addr: PtrAddress,
) -> Result<Vec<u8>> {
    if !head.chunked() || head.is_subtree() {
        return Err(bad("head bounds"));
    }
    let total = head.value_size() as u64;
    let count = head.continuation_count();
    let first = head.first_bytes();
    if first.is_empty() || first.len() as u64 >= total {
        return Err(bad("first payload bounds"));
    }
    if total > first.len() as u64 + count as u64 * CHUNK_CAPACITY {
        return Err(bad("length exceeds what its chunks can hold"));
    }
    // Room is taken a chunk at a time, as each chunk is found to be what the
    // directory says: a damaged length cannot make the reader reserve what the
    // store does not hold.
    let no_room = |_| Error::corrupt("a large value does not fit in memory");
    let mut out = Vec::new();
    out.try_reserve_exact((total as usize).min(first.len() + CHUNK_CAPACITY as usize))
        .map_err(no_room)?;
    out.extend_from_slice(first);
    for i in 0..count {
        let entry = head.chunk(i).ok_or_else(|| bad("directory"))?;
        let start = entry.start as u64;
        let end = match head.chunk(i + 1) {
            Some(next) if i + 1 < count => next.start as u64,
            _ => total,
        };
        if start != out.len() as u64 {
            return Err(bad("noncontiguous directory"));
        }
        if end <= start || end > total {
            return Err(bad("child range"));
        }
        let child = entry.child;
        if child.is_reserved() || child == head_addr {
            return Err(bad("child address"));
        }
        let obj = alloc.resolve(child)?;
        if obj.header_type() != radix_type_ids::VALUE_CHUNK {
            return Err(bad("continuation type"));
        }
        let bytes = obj.bytes();
        let payload_size =
            pod::u32_at(bytes, OFFSET_PAYLOAD_SIZE).ok_or_else(|| bad("continuation size"))? as u64;
        let data_at = size_of::<ValueChunkHeader>();
        if payload_size != end - start {
            return Err(bad("chunk length"));
        }
        let data = bytes
            .get(data_at..data_at + payload_size as usize)
            .ok_or_else(|| bad("chunk length"))?;
        out.try_reserve(data.len()).map_err(no_room)?;
        out.extend_from_slice(data);
    }
    if out.len() as u64 != total {
        return Err(bad("incomplete"));
    }
    Ok(out)
}

const _: () = assert!(CHUNK_CAPACITY == 32 * 1024 * 1024 - 256 - 20);
