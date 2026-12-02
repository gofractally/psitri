//! `sal_art_ref/key_val_node.hpp`: a value (and, for a long key, the key) stored
//! outside a page.

use crate::inline_value::{VT_SUBTREE, VT_TYPED};
use crate::radix_type_ids;
use crate::versioned::Versioned;
use core::mem::{offset_of, size_of};
use sal::{pod, Error, Object, PtrAddress, Result};

/// `sal_art_ref::chunk_entry`: one continuation of a chunked value.
#[derive(Clone, Copy, Debug)]
#[repr(C, packed)]
pub struct ChunkEntry {
    /// Where in the value this chunk's bytes begin (never zero).
    pub start: u32,
    pub child: PtrAddress,
}
const _: () = assert!(size_of::<ChunkEntry>() == 8); // static_assert

/// `sal_art_ref::key_val_node`, the fixed part:
/// `[ versioned | value_len | key_len | continuation_count | value_type | key, chunk_entry[], first payload ]`.
#[derive(Clone, Copy)]
#[repr(C, packed)]
pub struct KeyValNodeHeader {
    pub versioned: Versioned,
    pub value_len: u32,
    pub key_len: u16,
    pub continuation_count: u16,
    /// `vt_bytes`, `vt_subtree` or `vt_typed`, as a byte.
    pub value_type: u8,
}
const _: () = assert!(size_of::<KeyValNodeHeader>() == 29); // static_assert
const _: () = assert!(offset_of!(KeyValNodeHeader, value_len) == 20);
const _: () = assert!(offset_of!(KeyValNodeHeader, key_len) == 24);
const _: () = assert!(offset_of!(KeyValNodeHeader, continuation_count) == 26);
const _: () = assert!(offset_of!(KeyValNodeHeader, value_type) == 28);

/// `key_val_node::max_key_len`: the key limit of the engine.
pub const MAX_KEY_LEN: usize = 1024;

/// A `key_val_node` whose parts were checked to lie inside it.
#[derive(Clone, Copy)]
pub struct KeyValNode<'a> {
    key: &'a [u8],
    /// `continuation_count` entries of 8 bytes.
    chunks: &'a [u8],
    first: &'a [u8],
    value_len: u32,
    value_type: u8,
}
impl<'a> KeyValNode<'a> {
    pub fn open(obj: Object<'a>) -> Result<Self> {
        if obj.header_type() != radix_type_ids::KEY_VAL {
            return Err(Error::corrupt("an external record is not a key_val_node"));
        }
        Self::parse(obj.bytes()).ok_or_else(|| Error::corrupt("a key_val_node's parts exceed it"))
    }
    fn parse(bytes: &'a [u8]) -> Option<Self> {
        let value_len = pod::u32_at(bytes, offset_of!(KeyValNodeHeader, value_len))?;
        let key_len = pod::u16_at(bytes, offset_of!(KeyValNodeHeader, key_len))? as usize;
        let count = pod::u16_at(bytes, offset_of!(KeyValNodeHeader, continuation_count))? as usize;
        let value_type = *bytes.get(offset_of!(KeyValNodeHeader, value_type))?;
        if key_len > MAX_KEY_LEN {
            return None;
        }
        let key_at = size_of::<KeyValNodeHeader>();
        let key = bytes.get(key_at..key_at + key_len)?;
        let chunks_at = key_at + key_len;
        let chunks = bytes.get(chunks_at..chunks_at + count * size_of::<ChunkEntry>())?;
        // first_bytes(): up to the first continuation's start, or the whole value
        let first_len = if count != 0 {
            pod::u32_at(chunks, 0)?
        } else {
            value_len
        } as usize;
        let first_at = chunks_at + chunks.len();
        let first = bytes.get(first_at..first_at.checked_add(first_len)?)?;
        Some(KeyValNode {
            key,
            chunks,
            first,
            value_len,
            value_type,
        })
    }
    /// The full key, or empty for a value-only record.
    #[inline]
    pub fn key(&self) -> &'a [u8] {
        self.key
    }
    #[inline]
    pub fn chunked(&self) -> bool {
        !self.chunks.is_empty()
    }
    #[inline]
    pub fn value_size(&self) -> u32 {
        self.value_len
    }
    pub fn continuation_count(&self) -> usize {
        self.chunks.len() / size_of::<ChunkEntry>()
    }
    pub fn chunk(&self, i: usize) -> Option<ChunkEntry> {
        let at = i.checked_mul(size_of::<ChunkEntry>())?;
        Some(ChunkEntry {
            start: pod::u32_at(self.chunks, at)?,
            child: PtrAddress(pod::u32_at(self.chunks, at + 4)?),
        })
    }
    /// `first_bytes()`: the whole value when not chunked, else its first part.
    #[inline]
    pub fn first_bytes(&self) -> &'a [u8] {
        self.first
    }
    #[inline]
    pub fn value_type(&self) -> u8 {
        self.value_type
    }
    #[inline]
    pub fn is_subtree(&self) -> bool {
        self.value_type == VT_SUBTREE
    }
    #[inline]
    pub fn is_typed(&self) -> bool {
        self.value_type == VT_TYPED
    }
    /// `subtree_root()`, for a subtree record.
    pub fn subtree_root(&self) -> Option<PtrAddress> {
        pod::u32_at(self.first, 0).map(PtrAddress)
    }
}
