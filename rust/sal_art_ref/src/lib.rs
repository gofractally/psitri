//! `sal_art_ref`: psitri's Large Engine (`psitri::big_engine`,
//! `sal_art_ref::radix::engine`).
//!
//! This crate mirrors the C++ library `libraries/sal_art_ref` on top of [`sal`]:
//! the node formats, one module per C++ header (and a `_mut` module for the write
//! half of the larger ones), a reader for a database that a writer created and
//! closed, and a writer whose stores the C++ opens, reads and goes on writing, as
//! it does the C++'s.
//!
//! ```no_run
//! use sal_art_ref::{Database, OpenMode};
//! let db = Database::open("accounts", OpenMode::CreateOrOpen)?;
//! let mut session = db.start_write_session()?;
//! let mut tx = session.start_transaction(0)?;
//! tx.upsert(b"account/alice", b"100")?;
//! tx.remove(b"account/bob")?;
//! assert_eq!(tx.get(b"account/alice")?.as_deref(), Some(&b"100"[..]));
//! tx.commit()?;
//! session.finish()?;
//! db.close()?;
//! # Ok::<(), sal_art_ref::Error>(())
//! ```
//!
//! A reader on another thread, beside the writer (and the compactor): it takes
//! a snapshot of a root, which reads the same whatever is committed afterwards.
//!
//! ```no_run
//! use sal_art_ref::{Database, OpenMode};
//! let db = Database::open("accounts", OpenMode::OpenExisting)?;
//! std::thread::scope(|scope| {
//!     scope.spawn(|| -> sal_art_ref::Result<()> {
//!         let mut session = db.start_read_session();
//!         let snapshot = session.snapshot(0)?;
//!         let tree = session.snapshot_tree(&snapshot)?;
//!         let mut cursor = tree.cursor();
//!         let mut more = cursor.lower_bound(b"account/")?;
//!         while more {
//!             println!("{:?} = {:?}", cursor.key(), cursor.value()?);
//!             more = cursor.next()?;
//!         }
//!         session.release_snapshot(snapshot)
//!     });
//! });
//! # Ok::<(), sal_art_ref::Error>(())
//! ```
//!
//! A store that nothing writes, opened read-only:
//!
//! ```no_run
//! use sal_art_ref::Database;
//! let db = Database::open_read_only("accounts")?;
//! let root = db.root(0)?;
//! if let Some(value) = root.get(b"account/alice")? {
//!     println!("{} bytes", value.len());
//! }
//! # Ok::<(), sal_art_ref::Error>(())
//! ```
//!
//! What is read: roots, the routers of the page model (`setlist_u8`,
//! `bitset_c1_*`, `bitset_r2`, `bitset_r4`, `full_radix`), leaf pages, values in a
//! page, external values (`key_val_node`), chunked values (`value_chunk`), typed
//! values, and subtrees.
//!
//! What is written: the same ([`radix_engine_mut`]): `upsert`, `remove`,
//! `remove_range_counted`, typed values, a nested tree built and attached,
//! `commit`, `abort`, snapshots that stay as they were while the writer goes on.
//!
//! Beside the writer: readers on other threads ([`ReadSession`]), the compactor
//! on a thread of its own, and at open the recovery of a store that was not
//! closed cleanly ([`RecoveryMode`]).
//!
//! What is not: see `docs/rust_port_review_notes.md`. In short: sub-transactions,
//! editing an existing subtree, typed values' hooks, and none of the layouts that
//! predate leaf pages.
//!
//! This crate has no `unsafe`: every read of mapped bytes goes through
//! [`sal::pod::read`] or a bounds-checked slice of an object a [`sal::Reader`]
//! resolved, and every write through a slice [`sal::AllocatorSession`] hands to a
//! closure.
#![forbid(unsafe_code)]

pub mod bitset;
pub mod flat_addresses;
pub mod inline_value;
pub mod key_val_node;
pub mod large_value;
pub mod leaf_page;
pub mod leaf_page_mut;
pub mod radix_engine;
pub mod radix_engine_mut;
pub mod radix_node;
pub mod radix_nodes;
pub mod radix_nodes_mut;
pub mod radix_type_ids;
pub mod smart_address;
pub mod versioned;

pub use radix_engine::{
    value_slice, Cursor, Database, ReadSession, Snapshot, Tree, TreeStats, Value, READ_ALL,
};
pub use radix_engine_mut::{
    default_config, DetachedSavepoint, DetachedTransaction, OpenOptions, RecoveryMode, SubtreeWriter, Transaction,
    WriteSession, ABOVE_EVERY_KEY,
};
pub use radix_type_ids::RadixKind;
pub use sal::{Error, PtrAddress, Result};
pub use sal::{OpenMode, RuntimeConfig, SyncType};
