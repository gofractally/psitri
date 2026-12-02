//! Byte-range reads of a value (`docs/api/range-reads.md`, the C++
//! `adb::range_reader` / `adb::range_cursor` concepts and `value_read.hpp`).
//!
//! An addition to the reader for the public interface (`rust/psitri`); nothing
//! here changes what the rest of the module does. For a value of `V` bytes the
//! selected range is
//!
//! ```text
//! available = offset < V ? V - offset : 0
//! count     = min(length, available)
//! ```
//!
//! (by subtraction: `offset + length` may overflow). A range inside one
//! allocation is borrowed: the record in the page, the external
//! `key_val_node`'s payload, the head's first payload or one `value_chunk`. A
//! range that crosses allocations is assembled, exactly `count` bytes of it,
//! and only the chunks it intersects are read: the directory is searched, not
//! walked from the start.

use super::{corrupt, stored_value, Cursor, Tree, Value};
use crate::inline_value::{Record, VT_BYTES, VT_EXTERN, VT_EXTERN_VAL};
use crate::key_val_node::KeyValNode;
use crate::large_value::{ValueChunkHeader, CHUNK_CAPACITY};
use crate::leaf_page::LeafPage;
use crate::radix_type_ids;
use core::mem::{offset_of, size_of};
use sal::{pod, Error, PtrAddress, Reader, Result};
use std::borrow::Cow;

/// "To the end of the value" (`adb::read_all`).
pub const READ_ALL: u64 = u64::MAX;

/// `adb::detail::value_slice`: the range of a contiguous value.
pub fn value_slice(value: &[u8], offset: u64, length: u64) -> &[u8] {
    let start = offset.min(value.len() as u64) as usize;
    let rest = &value[start..];
    let count = length.min(rest.len() as u64) as usize;
    &rest[..count]
}

fn bad(what: &'static str) -> Error {
    Error::corrupt(format!("invalid large value: {what}"))
}

/// The payload of the continuation `i` of `head`, checked as a whole read checks
/// it, and where in the value it begins.
fn chunk_payload<'a>(
    alloc: Reader<'a>,
    head: &KeyValNode<'a>,
    head_addr: PtrAddress,
    i: usize,
) -> Result<(u64, &'a [u8])> {
    let total = head.value_size() as u64;
    let count = head.continuation_count();
    let entry = head.chunk(i).ok_or_else(|| bad("directory"))?;
    let start = entry.start as u64;
    let end = match head.chunk(i + 1) {
        Some(next) if i + 1 < count => next.start as u64,
        _ => total,
    };
    if end <= start || end > total || end - start > CHUNK_CAPACITY {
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
    let payload_size = pod::u32_at(bytes, offset_of!(ValueChunkHeader, payload_size))
        .ok_or_else(|| bad("continuation size"))? as u64;
    if payload_size != end - start {
        return Err(bad("chunk length"));
    }
    let data_at = size_of::<ValueChunkHeader>();
    let data = bytes
        .get(data_at..data_at + payload_size as usize)
        .ok_or_else(|| bad("chunk length"))?;
    Ok((start, data))
}

/// A range of a chunked value (`value_detail::read` with an offset and a
/// length): borrowed when it lies in the head's payload or in one chunk,
/// assembled when it crosses.
fn chunked_range<'a>(
    alloc: Reader<'a>,
    head: &KeyValNode<'a>,
    head_addr: PtrAddress,
    offset: u64,
    length: u64,
) -> Result<Cow<'a, [u8]>> {
    if !head.chunked() || head.is_subtree() {
        return Err(bad("head bounds"));
    }
    let total = head.value_size() as u64;
    let count = head.continuation_count();
    let first = head.first_bytes();
    if first.is_empty() || first.len() as u64 >= total {
        return Err(bad("first payload bounds"));
    }
    if head.chunk(0).map(|e| e.start as u64) != Some(first.len() as u64) {
        return Err(bad("noncontiguous directory"));
    }
    let begin = offset.min(total);
    let wanted = length.min(total - begin);
    if wanted == 0 {
        // An empty range visits no payload.
        return Ok(Cow::Borrowed(&[]));
    }
    let end = begin + wanted;
    if end <= first.len() as u64 {
        return Ok(Cow::Borrowed(&first[begin as usize..end as usize]));
    }
    // The piece that holds `begin`: the head's payload (None), or the last
    // continuation that starts at or before it (binary search of the directory).
    let mut piece: Option<usize> = None;
    if begin >= first.len() as u64 {
        let (mut lo, mut hi) = (0usize, count);
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            let start = head.chunk(mid).ok_or_else(|| bad("directory"))?.start as u64;
            if start <= begin {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        piece = Some(lo);
        let (start, data) = chunk_payload(alloc, head, head_addr, lo)?;
        if begin < start {
            return Err(bad("noncontiguous directory"));
        }
        if end <= start + data.len() as u64 {
            return Ok(Cow::Borrowed(
                &data[(begin - start) as usize..(end - start) as usize],
            ));
        }
    }
    let mut out = Vec::new();
    out.try_reserve_exact(wanted as usize)
        .map_err(|_| Error::corrupt("a large value's range does not fit in memory"))?;
    let mut at = begin;
    if piece.is_none() {
        out.extend_from_slice(&first[begin as usize..]);
        at = first.len() as u64;
    }
    let mut i = piece.unwrap_or(0);
    while at < end {
        if i >= count {
            return Err(bad("incomplete"));
        }
        let (start, data) = chunk_payload(alloc, head, head_addr, i)?;
        if start > at || start + data.len() as u64 <= at {
            return Err(bad("noncontiguous directory"));
        }
        let from = (at - start) as usize;
        let to = (end.min(start + data.len() as u64) - start) as usize;
        out.extend_from_slice(&data[from..to]);
        at = start + to as u64;
        i += 1;
    }
    Ok(Cow::Owned(out))
}

/// What a byte read of a record gives for a range: plain bytes, `None` for a
/// subtree, `InvalidType` for a typed value (as a whole read does).
fn stored_range<'a>(
    alloc: Reader<'a>,
    pg: &LeafPage<'a>,
    rec: &Record<'a>,
    offset: u64,
    length: u64,
) -> Result<Option<Cow<'a, [u8]>>> {
    if matches!(rec.value_type, VT_EXTERN | VT_EXTERN_VAL) {
        let addr = pg.external_addr(rec)?;
        let kv = KeyValNode::open(alloc.resolve(addr)?)?;
        if kv.chunked() {
            if kv.value_type() != VT_BYTES {
                return Err(corrupt("a chunked value that is not plain bytes"));
            }
            return chunked_range(alloc, &kv, addr, offset, length).map(Some);
        }
    }
    // Everything else is in one allocation: read as a whole read does, and slice.
    match stored_value(alloc, pg, rec)? {
        Value::Bytes(Cow::Borrowed(b)) => Ok(Some(Cow::Borrowed(value_slice(b, offset, length)))),
        Value::Bytes(Cow::Owned(b)) => {
            Ok(Some(Cow::Owned(value_slice(&b, offset, length).to_vec())))
        }
        Value::Subtree(_) => Ok(None),
        Value::Typed { typenum, .. } => Err(Error::InvalidType { stored: typenum }),
    }
}

/// The size of a record's value without reading it: `None` for a subtree
/// (the C++ `value_size()` returns -1 there), `InvalidType` for a typed value.
fn stored_size(alloc: Reader<'_>, pg: &LeafPage<'_>, rec: &Record<'_>) -> Result<Option<u64>> {
    if matches!(rec.value_type, VT_EXTERN | VT_EXTERN_VAL) {
        let addr = pg.external_addr(rec)?;
        let kv = KeyValNode::open(alloc.resolve(addr)?)?;
        if kv.chunked() {
            return Ok(Some(kv.value_size() as u64));
        }
    }
    match stored_value(alloc, pg, rec)? {
        Value::Bytes(b) => Ok(Some(b.len() as u64)),
        Value::Subtree(_) => Ok(None),
        Value::Typed { typenum, .. } => Err(Error::InvalidType { stored: typenum }),
    }
}

impl<'a> Tree<'a> {
    /// The tree whose root node is at `root`, read through `alloc` (null: the
    /// empty tree). For a caller that holds a reference to that root (a
    /// [`crate::Snapshot`] of any session, a transaction's working root, a
    /// subtree found through a tree it holds), or reads a store nothing
    /// writes. The reader may be another session's than the one that holds the
    /// reference: the reference keeps the tree's objects alive and unchanged,
    /// the reader's lock keeps their segments from being reused under the
    /// read. An address that is not a tree's root reads as an error, never out
    /// of bounds; an address that was not read from a held tree is the misuse
    /// described at [`sal::Reader::resolve`].
    pub fn at(alloc: Reader<'a>, root: PtrAddress) -> Tree<'a> {
        Tree::new(alloc, root)
    }

    /// C++ `get<std::string>(key, offset, length)`: the bytes
    /// `[offset, offset + length)` of the value of `key`, cut at its end.
    /// `None` if the key is absent or its value is a subtree; an empty range
    /// of a present value is `Some` and empty. Borrowed when the range lies in
    /// one allocation.
    pub fn get_range(&self, key: &[u8], offset: u64, length: u64) -> Result<Option<Cow<'a, [u8]>>> {
        if self.root.is_null() {
            return Ok(None);
        }
        let pg = super::route_to_page(self.alloc, self.root, key)?;
        match pg.find(self.alloc, key)? {
            Some(idx) => stored_range(self.alloc, &pg, &pg.record(idx)?, offset, length),
            None => Ok(None),
        }
    }
    /// C++ `value_size` of a key: `None` if it is absent or a subtree.
    pub fn value_size(&self, key: &[u8]) -> Result<Option<u64>> {
        if self.root.is_null() {
            return Ok(None);
        }
        let pg = super::route_to_page(self.alloc, self.root, key)?;
        match pg.find(self.alloc, key)? {
            Some(idx) => stored_size(self.alloc, &pg, &pg.record(idx)?),
            None => Ok(None),
        }
    }
}

impl<'a> Cursor<'a> {
    /// C++ `value<std::string>(offset, length)`: a range of the value of the
    /// entry the cursor is on. `None` when it is on none (or on a subtree).
    pub fn value_range(&self, offset: u64, length: u64) -> Result<Option<Cow<'a, [u8]>>> {
        match (&self.page, &self.record) {
            (Some(pg), Some(rec)) if self.is_valid() => {
                stored_range(self.alloc, pg, rec, offset, length)
            }
            _ => Ok(None),
        }
    }
    /// C++ `value_size()`: the size of the value of the entry the cursor is
    /// on, without reading it. `None` when it is on none or on a subtree.
    pub fn value_size(&self) -> Result<Option<u64>> {
        match (&self.page, &self.record) {
            (Some(pg), Some(rec)) if self.is_valid() => stored_size(self.alloc, pg, rec),
            _ => Ok(None),
        }
    }
    /// C++ `cursor::get<std::string>(key, offset, length)`: a ranged point
    /// read through the cursor's tree; does not move the cursor.
    pub fn get_range(&self, key: &[u8], offset: u64, length: u64) -> Result<Option<Cow<'a, [u8]>>> {
        Tree::new(self.alloc, self.root).get_range(key, offset, length)
    }
}
