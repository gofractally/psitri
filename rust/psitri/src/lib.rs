//! `psitri`: the public interface of the database
//! (C++ `libraries/psitri_api/include/psitri/`: `api.hpp`, `concepts.hpp`,
//! `engines/big.hpp`, `transactions.hpp`).
//!
//! ```no_run
//! use psitri::prelude::*;
//! use psitri::{BigEngine, DeltaTransaction, OpenMode, ABOVE_EVERY_KEY};
//!
//! let db = psitri::big::Database::open("accounts".as_ref(), OpenMode::CreateOrOpen, &Default::default())?;
//! let writer = db.start_write_session()?;
//!
//! // the engine's own transaction: changes a private copy of the tree as it goes
//! let mut tx = writer.start_transaction(0)?;
//! tx.upsert(b"account/alice", b"100")?;
//! assert_eq!(tx.remove(b"account/bob")?, -1);
//! tx.commit()?;
//!
//! // a transaction that keeps its changes aside until commit
//! let mut tx = DeltaTransaction::<BigEngine>::new(&writer, 0)?;
//! tx.upsert(b"account/carol", b"7")?;
//! let point = tx.save();
//! tx.remove_range(b"account/", ABOVE_EVERY_KEY)?;
//! tx.rollback(&point)?;
//! let mut cursor = tx.snapshot_cursor()?;          // sees carol, not yet committed
//! let mut more = cursor.lower_bound(b"account/")?;
//! while more {
//!     let key = cursor.key().to_vec();
//!     println!("{key:?} = {:?}", cursor.value()?);
//!     more = cursor.next()?;
//! }
//! tx.commit()?;
//!
//! let snapshot = writer.get_root(0)?;               // frozen: later commits do not show
//! assert_eq!(snapshot.get(b"account/alice")?.as_deref(), Some(&b"100"[..]));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # What is here
//!
//! | C++ | Rust |
//! |---|---|
//! | `psitri::engine<E>`, `psitri::range_engine<E>` | [`Engine`], [`RangeEngine`] (traits over [`adb`]'s, satisfied by every bundle that meets their bounds) |
//! | `psitri::big_engine`, `default_engine` | [`BigEngine`], [`DefaultEngine`]; its role types are in [`big`] |
//! | `database_for<E>`, `config_for<E>`, `snapshot_for<E>` | [`DatabaseFor`], [`ConfigFor`], [`SnapshotFor`] |
//! | `open_mode`, `sync_mode` | [`OpenMode`], [`SyncMode`] |
//! | `storage_full`, `incompatible_store` | [`Error::StorageFull`] with the C++ fields ([`big::StorageFull`], [`is_storage_full`]), [`Error::IncompatibleStore`] |
//! | `above_every_key`, `max_key_size`, `read_all`, `api_version` | [`ABOVE_EVERY_KEY`], [`MAX_KEY_SIZE`], [`READ_ALL`], [`API_VERSION`] |
//! | `delta_store`, `pooled_delta_store` | [`DeltaStore`], [`PooledDeltaStore`] |
//! | `merged_cursor<Base>` | [`MergedCursor`] (and [`EmptyCursor`] for a null root) |
//! | `transient_transaction<Snapshot>`, `delta_transaction<E>` | [`TransientTransaction`], [`DeltaTransaction`] |
//!
//! The Small Engine (`psitri::small_engine`) is not ported.
//!
//! # What changed shape, and why
//!
//! * **Traits instead of `requires`.** See [`adb`]: a concept is satisfied, a
//!   trait is implemented; the concepts that only add requirements are traits
//!   with a blanket implementation.
//! * **`Result` instead of exceptions.** One error type per engine
//!   ([`Error`] for the Large Engine); the transactions that keep their
//!   changes aside add their own refusals in [`TxError`].
//! * **Handles are owned and reference-counted, not borrowed.** A session, a
//!   transaction, a snapshot and a cursor of [`BigEngine`] each hold the
//!   database open (`Arc`), as the C++ ones hold `shared_ptr`s, so they can be
//!   kept in structs, moved to other threads, and a cursor can be held while
//!   its transaction is written to. What is `Send` and `Sync`, which calls
//!   wait, and the Rust form of each sharing pattern of the C++ node are in
//!   [`big`]'s documentation.
//! * **No overloading or default arguments.** `get(key)` and
//!   `get_with(key, callback)`; `get_range(key, offset, length)`.
//! * **`commit(self)` / `abort(self)`** consume the transaction.
//!
//! # What is not ported
//!
//! The hooks of typed values, the engine's own savepoints, an editor of a
//! subtree in place, `pinned_value`, `count_keys`, `set_storage_limits`, the
//! Small Engine. `docs/rust_port_review_notes.md` has the list and the table
//! of what the psibase node calls against what exists here.
#![deny(unsafe_code)]

pub mod delta_store;
pub mod engines;
pub mod merged_cursor;
pub mod transactions;

pub use adb;
pub use adb::READ_ALL;
pub use delta_store::{DeltaEntry, DeltaStore, Mark, PooledDeltaStore, ValueTooLarge, View};
pub use engines::big;
pub use engines::big::BigEngine;
pub use merged_cursor::{EmptyCursor, MergedCursor};
pub use transactions::{DeltaTransaction, Savepoint, TransientTransaction, TxError, MAX_KEY_SIZE};

use adb::{
    AbortableTransaction, KvEngine, MergeableCursor, OpenableDatabase, OpenableEngine,
};

/// The traits, for `use psitri::prelude::*;` (their methods are what a caller
/// calls on the role types).
pub mod prelude {
    pub use crate::{EngineConfig, EngineTransaction};
    pub use adb::{
        AbortableTransaction, KvCursor, KvDatabase, KvReadSession, KvTransaction, KvTree,
        KvWriteSession, KvWriter, MergeableCursor, MultiRootTransaction, OpenableDatabase,
        RangeCursor, RangeReader, RootHandle,
    };
}

/// C++ `psitri::api_version`: the source-level version of this interface. It
/// does not version an engine's disk format.
pub const API_VERSION: u32 = 2;

/// C++ `psitri::open_mode` (`sal::open_mode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    /// Open an existing database or create a new one.
    CreateOrOpen,
    /// Create new; fails if the database already exists.
    CreateOnly,
    /// Open existing; fails if the database is missing.
    OpenExisting,
    /// `OpenExisting`, and nothing is written (Large Engine).
    ReadOnly,
}

/// C++ `psitri::sync_mode` (`sal::sync_type`): what a commit does to make
/// itself durable.
pub use sal::SyncType as SyncMode;

/// The Large Engine's error type. C++ `psitri::storage_full` is
/// [`Error::StorageFull`]: returned by a writer's calls only, before the write
/// has changed anything, with the transaction intact. Its fields (`which`,
/// `limit_bytes`, `size_bytes`, `disk_free_bytes`, `disk_margin_bytes`,
/// `os_error`) are [`big::StorageFull`]'s, reached with
/// [`Error::storage_full`]. C++
/// `psitri::incompatible_store` is [`Error::IncompatibleStore`]: returned by
/// `open` for a store written by an incompatible version of the storage
/// format; nothing was read from it or changed.
pub use sal::Error;
pub use sal::{CacheTotals, ReadCacheSettings, ReleaseStats, INLINE_DESTROY_BUDGET};

/// Whether an error is `psitri::storage_full`.
pub fn is_storage_full(error: &Error) -> bool {
    matches!(error, Error::StorageFull { .. })
}

/// C++ `psitri::above_every_key`: an upper bound above every key (one byte
/// longer than the longest key any engine takes, all 0xFF). Ranges are
/// half-open, `[low, high)`, with no special meaning for an empty bound; pass
/// this as `high` to mean "to the end".
pub const ABOVE_EVERY_KEY: &[u8] = &[0xFF; MAX_KEY_SIZE + 1];

/// What C++ `psitri::engine` asks of `E::config` (`cfg.sync_mode =
/// sync_mode::none` must compile).
pub trait EngineConfig: Default {
    fn set_sync_mode(&mut self, mode: SyncMode);
    fn sync_mode(&self) -> SyncMode;
}

/// What C++ `psitri::engine` asks of `E::transaction` beyond
/// `adb::kv_transaction`: its own cursor and a counted range remove.
///
/// Contract (`docs/api/reference.md`, "Transactions"):
/// * `snapshot_cursor()` is a cursor on the root as this transaction has
///   changed it so far, in both directions; a snapshot, like any cursor;
/// * `remove_range_counted(low, high)` removes every key in `[low, high)`,
///   uncommitted ones included, and returns how many. An empty `low` is the
///   beginning; an empty `high` leaves the range empty (pass
///   [`ABOVE_EVERY_KEY`] to remove to the end). All of the range goes or none
///   of it.
pub trait EngineTransaction: AbortableTransaction {
    type Cursor: MergeableCursor<Error = Self::Error>;
    fn snapshot_cursor(&self) -> Result<Self::Cursor, Self::Error>;
    fn remove_range_counted(&mut self, lower: &[u8], upper: &[u8]) -> Result<u64, Self::Error>;
}

/// C++ `psitri::engine<E>`: the complete portable byte-database contract. See
/// `docs/api/reference.md`.
///
/// Beyond what the signatures say, an engine promises:
///  - Roots are independent. Write sessions working on different roots run at
///    the same time without affecting each other.
///  - A transaction holds its root's writer from `start_transaction` until it
///    commits or aborts. A second writer on that root waits and starts from
///    what the first published; no commit is lost.
///  - Readers see only committed states and never wait for a writer's work. A
///    cursor is a snapshot: it does not change after it is created.
///  - A transaction's own cursor shows the root as that transaction has
///    changed it so far, in both directions, and is likewise a snapshot.
///
/// `tests/conformance.rs`, `tests/transactions.rs` and `tests/threads.rs`
/// check these on every engine listed there.
///
/// A transaction of the Large Engine stays on the thread that started it, as
/// the C++ one does (see [`big`]): it is not `Send`.
///
/// ```compile_fail
/// fn send<T: Send>() {}
/// send::<psitri::big::Transaction>();
/// ```
/// ```
/// fn send<T: Send + Sync>() {}
/// send::<psitri::big::Database>();
/// send::<psitri::big::WriteSession>();
/// send::<psitri::big::ReadSession>();
/// send::<psitri::big::SharedTree>();
/// send::<psitri::big::Cursor>();
/// ```
///
/// Holds for every bundle that satisfies the bounds, and for nothing else
/// (C++ `static_assert(!psitri::engine<int>)`):
///
/// ```compile_fail
/// fn needs_engine<E: psitri::Engine>() {}
/// needs_engine::<i32>();
/// ```
/// ```
/// fn needs_engine<E: psitri::Engine>() {}
/// needs_engine::<psitri::BigEngine>();
/// ```
pub trait Engine:
    OpenableEngine<OpenMode>
    + KvEngine<
        Database: OpenableDatabase<OpenMode, Config: EngineConfig>,
        Transaction: EngineTransaction<Cursor = <Self as KvEngine>::Cursor>,
    >
{
}
impl<E> Engine for E where
    E: OpenableEngine<OpenMode>
        + KvEngine<
            Database: OpenableDatabase<OpenMode, Config: EngineConfig>,
            Transaction: EngineTransaction<Cursor = <E as KvEngine>::Cursor>,
        >
{
}

/// C++ `psitri::range_engine<E>`: optional range reads.
///
/// ```compile_fail
/// fn needs_ranges<E: psitri::RangeEngine>() {}
/// needs_ranges::<i32>();
/// ```
pub trait RangeEngine: Engine + adb::RangeEngine {}
impl<E> RangeEngine for E where E: Engine + adb::RangeEngine {}

/// C++ `psitri::database_for<E>`.
pub type DatabaseFor<E> = <E as KvEngine>::Database;
/// C++ `psitri::config_for<E>`.
pub type ConfigFor<E> = adb::ConfigFor<E, OpenMode>;
/// C++ `psitri::snapshot_for<E>`: the owned tree `E::write_session::get_root`
/// returns.
pub type SnapshotFor<E> = adb::SnapshotFor<E>;

/// C++ `psitri::default_engine`.
pub type DefaultEngine = BigEngine;

// C++ `static_assert(engine<big_engine>)`, `static_assert(range_engine<big_engine>)`.
const _: () = {
    const fn engine<E: Engine>() {}
    const fn range_engine<E: RangeEngine>() {}
    engine::<BigEngine>();
    range_engine::<BigEngine>();
};
