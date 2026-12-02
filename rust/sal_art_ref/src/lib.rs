//! `sal_art_ref`: psitri's Large Engine (`psitri::big_engine`,
//! `sal_art_ref::radix::engine`), read-only.
//!
//! This crate mirrors the C++ library `libraries/sal_art_ref` on top of [`sal`]:
//! the node formats, one module per C++ header, and a reader for a database that a
//! C++ writer created and closed.
//!
//! ```no_run
//! use sal_art_ref::Database;
//! let db = Database::open_read_only("accounts")?;
//! let root = db.root(0)?;
//! if let Some(value) = root.get(b"account/alice")? {
//!     println!("{} bytes", value.len());
//! }
//! let mut cursor = root.cursor();
//! let mut more = cursor.lower_bound(b"account/")?;
//! while more {
//!     println!("{:?} = {:?}", cursor.key(), cursor.value()?);
//!     more = cursor.next()?;
//! }
//! # Ok::<(), sal_art_ref::Error>(())
//! ```
//!
//! What is read: roots, the routers of the page model (`setlist_u8`,
//! `bitset_c1_*`, `bitset_r2`, `bitset_r4`, `full_radix`), leaf pages, values in a
//! page, external values (`key_val_node`), chunked values (`value_chunk`), typed
//! values, and subtrees.
//!
//! What is not: see `docs/rust_port_review_notes.md`. In short: no writer, no
//! reading beside a writer, no checksum verification, and none of the layouts that
//! predate leaf pages.
//!
//! This crate has no `unsafe`: every read of mapped bytes goes through
//! [`sal::pod::read`] or a bounds-checked slice.
#![forbid(unsafe_code)]

pub mod bitset;
pub mod flat_addresses;
pub mod inline_value;
pub mod key_val_node;
pub mod large_value;
pub mod leaf_page;
pub mod radix_engine;
pub mod radix_node;
pub mod radix_nodes;
pub mod radix_type_ids;
pub mod smart_address;
pub mod versioned;

pub use radix_engine::{Cursor, Database, ReadSession, Tree, TreeStats, Value};
pub use radix_type_ids::RadixKind;
pub use sal::{Error, PtrAddress, Result};
