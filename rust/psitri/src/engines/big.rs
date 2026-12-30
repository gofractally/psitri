//! The Large Engine behind the engine traits: C++ `psitri::big_engine`
//! (`sal_art_ref::radix::engine`), over the Rust `sal_art_ref`.
//!
//! "Big" describes total database scale, not individual value size.
//!
//! # The role types
//!
//! | C++ (`sal_art_ref::radix`) | here |
//! |---|---|
//! | `database` | [`Database`] |
//! | `write_session`, `read_session` | [`WriteSession`], [`ReadSession`] |
//! | `transaction` (and `tree_handle`, its `primary()` / `open_root()`) | [`Transaction`] ([`RootEditor`]) |
//! | `write_transaction` (editor of a tree in no root) | [`WriteTransaction`] |
//! | `tree` (`get_root`, `get_tree`, `get_subtree`) | [`Tree`] |
//! | `shared_tree` | [`SharedTree`] |
//! | `cursor` | [`Cursor`] |
//! | `runtime_config`, `recovery_mode` | [`Config`], [`RecoveryMode`] |
//! | `storage_usage`, `storage_full` | [`StorageUsage`], [`StorageFull`] (in [`sal::Error::StorageFull`]) |
//!
//! # Threads
//!
//! | C++ pattern (`psitriStorage.cpp`) | here |
//! |---|---|
//! | one `database`, used from every thread | [`Database`] is `Send + Sync + Clone`: share it or clone it |
//! | a `write_session` per writer (the chain's, the cache root's thread, each owned writer) | [`WriteSession`]: one per writing thread; `Send`, so it can be made on one thread and used on another |
//! | a `read_session` per reading thread, and a pool of them | [`ReadSession`]: the same. It takes one of the store's 64 session slots at its first read, not when it is made |
//! | `SerializedNativeAccess`: one gate around a session used from several threads in turn | every session serializes its own calls (a mutex inside it), so a session, its trees and its cursors may be used from several threads; they then wait for each other. `Mutex<WriteSession>` is not needed for safety, only to make a *sequence* of calls atomic |
//! | `shared_tree` copied and dropped on any thread, with no session | [`SharedTree`]: `Send + Sync + Clone`, bound to the database only |
//! | `ws->share(tree)`, `rs->borrow_cursor(shared)`, `ws->adopt(shared)` | [`WriteSession::share`], [`ReadSession::borrow_cursor`], [`WriteSession::adopt`] / [`ReadSession::adopt`] |
//! | a second `start_transaction` on a root waits for the first | [`WriteSession::start_transaction`] waits; [`WriteSession::try_start_transaction`] refuses |
//! | a `transaction` stays on its thread (it holds a `std::mutex`) | [`Transaction`] is not `Send` |
//!
//! Everything else is `Send + Sync`: [`Tree`], [`Cursor`],
//! [`WriteTransaction`]. A tree or a cursor reads **through the session it
//! was made by** (it holds that session's read lock for the length of each
//! call, as a C++ cursor does), so two threads reading through handles of one
//! session take turns; give each reading thread its own [`ReadSession`] and
//! hand it [`SharedTree`]s.
//!
//! ## The rule about waiting
//!
//! A root has one writer at a time. `start_transaction(root)`,
//! `open_root(root)` and `set_root(root, ..)` **wait** while a transaction of
//! another thread is the root's writer. They never wait for the calling
//! thread itself: when the root's writer is a transaction this thread
//! started, the call fails at once with [`sal::Error::InvalidArgument`]
//! (in C++ that thread would lock a `std::mutex` twice). That is why a
//! [`Transaction`] is not `Send`: the thread that started it is the thread
//! that holds it. What is left to the caller, as in C++: two threads that
//! each hold one root and ask for the other's wait for each other
//! (`docs/api/reference.md`: open additional roots in ascending order).
//! While it waits a call holds nothing but its place in line: not its
//! session, not a read lock.
//!
//! ## Inside a callback
//!
//! A value read lends the bytes to a callback straight from the mapping,
//! while the session that reads is held. From inside the callback, a write
//! through the same session is refused with an error (the C++ says "do not
//! mutate the same database from a callback"); a read through it is served
//! by the database's own auxiliary session; one level deeper is refused too.
//! Handles may be dropped anywhere.
//!
//! # How it is put together
//!
//! * A [`Database`] owns the `sal_art_ref` database (with its compactor
//!   thread) and an auxiliary session used to give references back.
//! * A session owns a `sal_art_ref` write session (module `owned_session`,
//!   the one `unsafe` expression of the crate) and the transactions open in
//!   it, behind a mutex.
//! * A [`Tree`] or [`SharedTree`] owns one reference to its root (copies
//!   share it), so it reads the same whatever is written afterwards. The
//!   reference is taken on the control block and remembered by the database,
//!   not by a session: any thread may drop the last copy, and the reference
//!   is then given back on that thread through the auxiliary session (the C++
//!   posts it to its release thread; there is none here).
//! * A [`Cursor`] holds its tree and its position **as a key**, not a place
//!   in a page, and reads a batch of entries ahead: it holds no read lock
//!   between calls, so a cursor that is kept does not hold the compactor's
//!   segments back.
//!
//! Opened [`OpenMode::ReadOnly`], a database has no sessions underneath:
//! nothing is written, trees take no reference, reads take no lock, and
//! `start_write_session` is refused.
//!
//! # Not here
//!
//! See `docs/rust_port_review_notes.md`: the retain and release hooks of
//! typed values, `open_subtree` (an editor of a subtree in place), savepoints
//! of the engine's own transaction (`sub_transaction`), `pinned_value`,
//! `count_keys`, `set_storage_limits`.

use super::owned_session::{OwnedSession, State};
use crate::{EngineConfig, EngineTransaction, OpenMode, SyncMode};
use adb::{
    AbortableTransaction, KvCursor, KvDatabase, KvEngine, KvReadSession, KvTransaction, KvTree,
    KvWriteSession, KvWriter, MergeableCursor, MultiRootTransaction, OpenableDatabase, PointReader,
    RangeCursor, RangeReader, RootHandle, READ_ALL,
};
use sal::SessionOperation as Op;
use sal::{Error, PtrAddress, Reader, Result, RuntimeConfig, NULL_PTR_ADDRESS};
use sal_art_ref as sa;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, Weak};
use std::time::Duration;

/// What [`Tree::get_point_with`] and its like answer (C++ `adb::point_result`).
pub use adb::PointRead;
/// The health figures ([`Database::health`], [`Database::health_reader`]) and
/// the kinds of operation they count.
pub use sal::shutdown_record::PriorShutdown;
pub use sal::{CompactStats, StorageBound, StorageFull, StorageUsage};
pub use sal::{
    HealthLimitKind, HealthReader, SegmentHealth, SessionIoCounts, SessionIoRow, SessionKind,
    SessionOperation, StoreHealth, SESSION_OPERATION_COUNT, SESSION_OPERATION_NAMES,
    USER_READ_BYTES_COUNTED,
};
pub use sal_art_ref::RecoveryMode;

/// C++ `psitri::big_engine`: the bundle of the Large Engine's role types.
#[derive(Clone, Copy, Debug, Default)]
pub struct BigEngine;

impl BigEngine {
    /// C++ `engine::max_value_size`: 4 GiB - 1.
    pub const MAX_VALUE_SIZE: u64 = sa::large_value::MAX_VALUE_SIZE;
}

impl KvEngine for BigEngine {
    type Error = Error;
    type Database = Database;
    type WriteSession = WriteSession;
    type ReadSession = ReadSession;
    type Transaction = Transaction;
    type Cursor = Cursor;
}

// ── configuration ──────────────────────────────────────────────────────────────

/// C++ `E::config` (`sal_art_ref::radix::runtime_config`): SAL's
/// `runtime_config` with the Large Engine's defaults. Dereferences to
/// [`sal::RuntimeConfig`], whose fields are the C++ ones.
///
/// What each field does in this port:
///
/// | field | here |
/// |---|---|
/// | `sync_mode` | what a commit does to be durable ([`EngineConfig::set_sync_mode`]) |
/// | `checksum_on_commit` | each commit's sync header carries a checksum of what it synced; a power-loss recovery checks it |
/// | `max_database_size`, `min_free_disk_space` | the two bounds of [`Database::usage`]; a write that would pass either is refused with [`StorageFull`] |
/// | `compact_pinned_unused_threshold_mb`, `compact_unpinned_unused_threshold_mb` | how much dead space makes the compactor move a segment's live objects: the first for a pinned segment, the second for the others (with `max_pinned_cache_size_mb` 0 nothing is pinned) |
/// | `checksum_on_compact`, `update_checksum_on_compact`, `validate_checksum_on_compact` | the compactor's checksums, as in C++ |
/// | `max_pinned_cache_size_mb`, `enable_read_cache`, `read_cache_window_sec` | the pinned cache: how many MiB of segments are pinned (where new and hot objects are placed together), whether reads are sampled for promotion into them, and over what window; pinned segments are locked into memory only when asked |
/// | `write_protect_on_commit` | every sync write-protects what it commits (and pads to the OS page for it), whatever the sync level; off by default, as in C++ |
/// | `update_checksum_on_upsert`, `update_checksum_on_modify` | stored; read by neither implementation |
#[derive(Clone, Copy, Debug)]
pub struct Config {
    runtime: RuntimeConfig,
}
impl Default for Config {
    fn default() -> Self {
        Config {
            runtime: sa::default_config(),
        }
    }
}
impl std::ops::Deref for Config {
    type Target = RuntimeConfig;
    fn deref(&self) -> &RuntimeConfig {
        &self.runtime
    }
}
impl std::ops::DerefMut for Config {
    fn deref_mut(&mut self) -> &mut RuntimeConfig {
        &mut self.runtime
    }
}
impl EngineConfig for Config {
    fn set_sync_mode(&mut self, mode: SyncMode) {
        self.runtime.sync_mode = mode as i32;
    }
    fn sync_mode(&self) -> SyncMode {
        SyncMode::from_raw(self.runtime.sync_mode).unwrap_or(SyncMode::None)
    }
}

/// How a database is opened, beyond its [`Config`] ([`Database::open_with`]).
#[derive(Clone, Copy, Debug)]
pub struct OpenOptions {
    /// C++ `database::open`'s fourth argument: what to rebuild before the
    /// store is used. [`RecoveryMode::None`], the default, decides from the
    /// store's shutdown record, as the C++ default does.
    pub recovery: RecoveryMode,
    /// Whether the compactor thread runs (the C++ always starts it). Off, the
    /// store only grows until [`Database::compact_now`] is called: for tools
    /// and for tests that want exact sizes.
    pub compactor: bool,
}
impl Default for OpenOptions {
    fn default() -> Self {
        OpenOptions {
            recovery: RecoveryMode::None,
            compactor: true,
        }
    }
}

// ── errors of the handles ──────────────────────────────────────────────────────

fn closed() -> Error {
    Error::InvalidArgument("the database has been closed".into())
}
fn in_use() -> Error {
    Error::InvalidArgument(
        "the session is in use by the call this one was made from: a read's callback must not \
         write through the same session"
            .into(),
    )
}
fn read_only() -> Error {
    Error::InvalidArgument("the database is open read-only".into())
}
fn ended() -> Error {
    Error::InvalidArgument("the transaction has ended".into())
}
fn busy(root: u32) -> Error {
    Error::InvalidArgument(format!(
        "root {root} is being written by another transaction"
    ))
}
fn must_abort() -> Error {
    Error::InvalidArgument(
        "a write of this transaction failed after it had begun; it can only be aborted".into(),
    )
}
fn is_closed(error: &Error) -> bool {
    matches!(error, Error::InvalidArgument(what) if what == "the database has been closed")
}
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic inside a call (a caller's callback) leaves what the engine
    // itself guards: a write that was under way marked its transaction.
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// A number for the calling thread, never 0.
fn this_thread() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    thread_local! {
        static TOKEN: u64 = NEXT.fetch_add(1, Relaxed);
    }
    TOKEN.with(|t| *t)
}

// ── operation counts ───────────────────────────────────────────────────────────

/// Public operations a handle has performed and not yet counted in a
/// session's row of `session_ops.bin` (gofractally/psibase#2396).
///
/// Every public operation of this module is one count of its kind
/// ([`sal::SessionOperation`]), added to the row of the session the operation
/// goes through with a load and a store on that session's own cache line
/// ([`sal::AllocatorSession::count_operation`]), inside the entry of the
/// session the operation makes anyway. A cursor answers most steps from the
/// entries it read ahead, without entering its session: those it adds up here,
/// in the cursor, and they are written the next time the cursor enters its
/// session, or when it is dropped. What an operation does inside `sal_art_ref`
/// (the descent of a seek, the reads of a batch) is not counted.
///
/// | kind | operations |
/// |---|---|
/// | `CursorGet` | `get*`, `get_any`, `get_point*` of a tree and of a cursor |
/// | `CursorFind` | `Tree::get_subtree` |
/// | `CursorSeek` | `seek_begin`, `seek_last` |
/// | `CursorLowerBound`, `CursorUpperBound` | `lower_bound`, `upper_bound` |
/// | `CursorNext`, `CursorPrev` | `next`, `prev` |
/// | `CursorValue` | `value*`, `get_value*` |
/// | `CursorValueSize` | `value_size` |
/// | `TxnGet` | `get*`, `get_any`, `get_point*` of a transaction or an editor |
/// | `TxnUpsert` | `upsert`, `upsert_typed`, `upsert_subtree` |
/// | `TxnRemove`, `TxnRemoveRangeCounted` | `remove`, `remove_range_counted` |
///
/// The other kinds are operations this engine does not have and stay 0. A
/// database opened read-only has no sessions and counts nothing.
#[derive(Default)]
struct Ops {
    /// The operation that is entering the session now.
    one: Option<Op>,
    next: u32,
    prev: u32,
    value: u32,
    value_size: u32,
}
impl Clone for Ops {
    /// A copy of a cursor owes nothing: the original counts what it did.
    fn clone(&self) -> Ops {
        Ops::default()
    }
}
impl Ops {
    fn of(op: Op) -> Ops {
        Ops {
            one: Some(op),
            ..Ops::default()
        }
    }
    fn is_empty(&self) -> bool {
        self.one.is_none() && self.next | self.prev | self.value | self.value_size == 0
    }
    /// Writes the counts to the row of `ws`'s session; nothing is owed after.
    fn record(&mut self, ws: &sa::WriteSession<'_>) {
        if let Some(op) = self.one.take() {
            ws.count_operation(op, 1);
        }
        for (count, op) in [
            (&mut self.next, Op::CursorNext),
            (&mut self.prev, Op::CursorPrev),
            (&mut self.value, Op::CursorValue),
            (&mut self.value_size, Op::CursorValueSize),
        ] {
            if *count != 0 {
                ws.count_operation(op, std::mem::take(count) as u64);
            }
        }
    }
}

/// Bytes of keys and values a cursor handed to its caller from the entries it
/// had read ahead, not yet counted in its session's I/O counters
/// (`sal::session_io`, gofractally/psitri#63): written the next time the
/// cursor enters its session, or when it is dropped, as the steps it owes
/// ([`Ops`]). What a cursor hands over inside an entry of its session is
/// counted there and then, when the entry's work has returned: a callback of
/// the caller's that panics inside it loses what that entry had to count.
#[derive(Default)]
struct OwedBytes(u64);
impl Clone for OwedBytes {
    /// A copy of a cursor owes nothing: the original counts what it handed.
    fn clone(&self) -> OwedBytes {
        OwedBytes(0)
    }
}
impl OwedBytes {
    /// What is owed, to be counted now; nothing is owed after.
    #[inline(always)]
    fn take(&mut self) -> u64 {
        std::mem::take(&mut self.0)
    }
}

// ── a session behind its lock ──────────────────────────────────────────────────

enum SessionState {
    /// No `sal_art_ref` session yet (a read session before its first read).
    Unstarted,
    Open(OwnedSession),
    Closed,
}

/// A `sal_art_ref` session that one thread at a time is inside of, and which
/// knows which.
struct Gate {
    state: Mutex<SessionState>,
    /// The thread inside a call on this session now (0: none). Written by
    /// that thread only, under `state`; read by any thread to ask "is it me".
    inside: AtomicU64,
}

struct Entered<'a> {
    gate: &'a Gate,
    state: MutexGuard<'a, SessionState>,
}
impl Drop for Entered<'_> {
    fn drop(&mut self) {
        self.gate.inside.store(0, Release);
    }
}

impl Gate {
    fn new(state: SessionState) -> Gate {
        Gate {
            state: Mutex::new(state),
            inside: AtomicU64::new(0),
        }
    }
    /// Whether the calling thread is inside a call on this session (so the
    /// call it is making now comes from a callback).
    fn entered_by_caller(&self) -> bool {
        self.inside.load(Acquire) == this_thread()
    }
    /// Waits for the session and enters it. Refused from inside one of its
    /// own callbacks.
    fn enter(&self) -> Result<Entered<'_>> {
        if self.entered_by_caller() {
            return Err(in_use());
        }
        let state = locked(&self.state);
        self.inside.store(this_thread(), Release);
        Ok(Entered { gate: self, state })
    }
    /// Enters the session if nobody is inside it now.
    fn try_enter(&self) -> Option<Entered<'_>> {
        if self.entered_by_caller() {
            return None;
        }
        let state = match self.state.try_lock() {
            Ok(state) => state,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        self.inside.store(this_thread(), Release);
        Some(Entered { gate: self, state })
    }
    /// Runs `f` on the session, starting it if it was not yet. The session's
    /// read lock is given back when `f` returns: nothing read is borrowed
    /// beyond the call.
    fn with<R>(
        &self,
        db: &DbCore,
        f: impl for<'db> FnOnce(&mut State<'db>) -> Result<R>,
    ) -> Result<R> {
        let mut entered = self.enter()?;
        if matches!(*entered.state, SessionState::Unstarted) {
            let sa_db = db.sa()?;
            // (only a read session starts late: `start_read_session`)
            *entered.state = SessionState::Open(OwnedSession::new(sa_db, sal::SessionKind::Read)?);
        }
        match &mut *entered.state {
            SessionState::Open(owned) => owned.with(|state| {
                let result = f(state);
                state.ws.release_read_lock();
                result
            }),
            _ => Err(closed()),
        }
    }
    /// Ends the session (at close). Waits for a call that is inside it.
    fn end(&self) -> Result<()> {
        let mut entered = self.enter()?;
        match std::mem::replace(&mut *entered.state, SessionState::Closed) {
            SessionState::Open(owned) => owned.end(),
            _ => Ok(()),
        }
    }
}

// ── the shared core ────────────────────────────────────────────────────────────

/// The references to roots that trees hold, by slot. A reference is taken on
/// the control block by whoever makes the tree, and given back through the
/// auxiliary session by whoever drops its last copy, or by `close`.
#[derive(Default)]
struct Held {
    roots: Vec<PtrAddress>,
    /// When each reference was taken (beside `roots`; meaningful where the
    /// root is not null): how long a tree has been held.
    since: Vec<std::time::Instant>,
    free: Vec<usize>,
}

/// The trees that handles hold now ([`Database::held_trees`]): what readers,
/// cursors, snapshots and saved handles keep alive whatever the roots hold
/// by now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeldTrees {
    /// References held (one for a tree and all the copies of its handle).
    pub count: u64,
    /// Different trees among them.
    pub distinct: u64,
    /// How long the longest-held one has been held, milliseconds (0: none).
    pub oldest_ms: u64,
    /// How many have been held for more than a second, ten seconds, a minute.
    pub over_1s: u64,
    pub over_10s: u64,
    pub over_60s: u64,
    /// The longest-held ones, oldest first (at most 32): an opaque number
    /// that tells trees apart, and the age in milliseconds.
    pub oldest: Vec<(u32, u64)>,
}
/// Where a reference is remembered: which list (threads are spread over
/// several, so that readers that take and give back a root per read do not
/// all meet at one lock), and where in it.
type Slot = (usize, usize);
const HELD_LISTS: usize = 16;

struct DbCore {
    dir: PathBuf,
    read_only: bool,
    recovered: RecoveryMode,
    /// The engine's database; `None` once closed. A reader of this lock uses
    /// the database for the length of one call.
    sa: RwLock<Option<Arc<sa::Database>>>,
    closed: AtomicBool,
    /// The sessions made, to be ended at `close`.
    sessions: Mutex<Vec<Weak<SessionCore>>>,
    held: Vec<Mutex<Held>>,
    /// The auxiliary session: gives references back, and serves a read made
    /// from inside a callback of the session that would have served it.
    /// Lock order: a session's gate, then this gate, then a list of `held`.
    aux: Gate,
    /// References whose trees were dropped by the thread that is inside the
    /// auxiliary session (a tree dropped in the callback of a nested read):
    /// given back by the next release.
    deferred: Mutex<Vec<Slot>>,
    /// Transactions and editors open (close is refused while there are any).
    open_transactions: AtomicUsize,
    /// Counts every end of a root's writer; waiters for a root sleep on it.
    root_writer_ended: Mutex<u64>,
    root_writer_ended_cv: Condvar,
    /// The store's flush failure ([`Error::FlushFailed`]'s fields), kept
    /// from the first close that found it: the store itself is gone then, and
    /// every later close answers with it too.
    close_failure: Mutex<Option<(&'static str, PathBuf, i32)>>,
}

impl DbCore {
    /// The engine's database, for a short use (starting a session).
    fn sa(&self) -> Result<Arc<sa::Database>> {
        self.sa
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(closed)
    }
    /// Runs `f` on the engine's database without keeping it.
    fn with_sa<R>(&self, f: impl FnOnce(&sa::Database) -> Result<R>) -> Result<R> {
        match &*self.sa.read().unwrap_or_else(|e| e.into_inner()) {
            Some(db) => f(db),
            None => Err(closed()),
        }
    }
    fn is_closed(&self) -> bool {
        self.closed.load(Acquire)
    }

    /// A tree's hold on `root`, whose reference the caller has taken (and
    /// gives). Called while the session that took it is entered, so that
    /// `close` (which ends that session first) finds it here.
    fn adopt(self: &Arc<Self>, root: PtrAddress) -> Arc<RootRef> {
        let slot = if root.is_null() || self.read_only {
            None
        } else {
            let list = this_thread() as usize % HELD_LISTS;
            let mut held = locked(&self.held[list]);
            // (a clock read, not a system call; the list's lock is held anyway)
            let now = std::time::Instant::now();
            let at = match held.free.pop() {
                Some(at) => {
                    held.roots[at] = root;
                    held.since[at] = now;
                    at
                }
                None => {
                    held.roots.push(root);
                    held.since.push(now);
                    held.roots.len() - 1
                }
            };
            Some((list, at))
        };
        Arc::new(RootRef {
            db: self.clone(),
            root,
            slot,
        })
    }
    /// What is held now: see [`HeldTrees`]. Each list is locked in turn, for
    /// the length of a copy.
    fn held_trees(&self) -> HeldTrees {
        let now = std::time::Instant::now();
        let mut all: Vec<(u32, u64)> = Vec::new();
        for list in &self.held {
            let held = locked(list);
            for (root, since) in held.roots.iter().zip(&held.since) {
                if !root.is_null() {
                    all.push((
                        root.0,
                        now.saturating_duration_since(*since).as_millis() as u64,
                    ));
                }
            }
        }
        let mut out = HeldTrees {
            count: all.len() as u64,
            ..HeldTrees::default()
        };
        let mut ids: Vec<u32> = all.iter().map(|a| a.0).collect();
        ids.sort_unstable();
        ids.dedup();
        out.distinct = ids.len() as u64;
        out.over_1s = all.iter().filter(|a| a.1 > 1_000).count() as u64;
        out.over_10s = all.iter().filter(|a| a.1 > 10_000).count() as u64;
        out.over_60s = all.iter().filter(|a| a.1 > 60_000).count() as u64;
        all.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        out.oldest_ms = all.first().map_or(0, |a| a.1);
        all.truncate(32);
        out.oldest = all;
        out
    }
    /// Takes the reference in `slot` out of the list: the caller gives it
    /// back. `None` when `close` already has.
    fn forget(&self, (list, at): Slot) -> Option<PtrAddress> {
        let mut held = locked(&self.held[list]);
        match held.roots.get(at) {
            Some(root) if !root.is_null() => {
                held.free.push(at);
                Some(std::mem::replace(&mut held.roots[at], NULL_PTR_ADDRESS))
            }
            _ => None,
        }
    }
    /// Gives back the reference in `slot` (the last copy of a tree was
    /// dropped), on this thread, through the auxiliary session.
    fn release(&self, slot: Slot) {
        // C++ `shared_tree::drop` -> `post_release`: with a release thread
        // running the reference is posted and this returns at once, whatever
        // thread this is and whatever the tree's size.
        let posted = self.with_sa(|db| {
            let alloc = db.allocator();
            if !alloc.release_thread_running() {
                return Ok(false);
            }
            if let Some(root) = self.forget(slot) {
                alloc.post_release(root);
            }
            Ok(true)
        });
        if matches!(posted, Ok(true)) {
            return;
        }
        if self.aux.entered_by_caller() {
            locked(&self.deferred).push(slot);
            return;
        }
        let Ok(mut entered) = self.aux.enter() else {
            return;
        };
        let mut slots = std::mem::take(&mut *locked(&self.deferred));
        slots.push(slot);
        if let SessionState::Open(owned) = &mut *entered.state {
            owned.with(|state| {
                for slot in slots {
                    if let Some(root) = self.forget(slot) {
                        let _ = state.ws.release_root(root);
                    }
                }
                state.ws.release_read_lock();
            });
        }
    }
    /// A root's writer has ended: wakes those waiting for a root.
    fn root_writer_ended(&self) {
        *locked(&self.root_writer_ended) += 1;
        self.root_writer_ended_cv.notify_all();
    }
    fn root_writer_epoch(&self) -> u64 {
        *locked(&self.root_writer_ended)
    }
    /// Waits until a root's writer has ended since `epoch` was read. (A bound
    /// on the sleep makes a missed wake-up a delay, not a hang.)
    fn wait_for_root_writer(&self, epoch: u64) {
        let guard = locked(&self.root_writer_ended);
        if *guard == epoch {
            let _ = self
                .root_writer_ended_cv
                .wait_timeout(guard, Duration::from_millis(50));
        }
    }
    fn transaction_opened(&self) {
        self.open_transactions.fetch_add(1, Relaxed);
    }
    fn transaction_closed(&self) {
        self.open_transactions.fetch_sub(1, Relaxed);
    }

    /// `Database::close`.
    fn close(&self) -> Result<()> {
        if self.open_transactions.load(Relaxed) != 0 {
            return Err(Error::InvalidArgument(
                "a transaction is open: commit or abort it before the database is closed".into(),
            ));
        }
        let sessions: Vec<Arc<SessionCore>> = locked(&self.sessions)
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        if self.aux.entered_by_caller() || sessions.iter().any(|s| s.gate.entered_by_caller()) {
            return Err(in_use());
        }
        // A store whose flush has failed is not closed cleanly, and no close
        // says it was: not this one, and no later one by another handle. The
        // failure is kept here before the store is given up.
        let keep = |failure: &Error| {
            if let Error::FlushFailed {
                operation,
                path,
                os_error,
            } = failure
            {
                locked(&self.close_failure).get_or_insert((operation, path.clone(), *os_error));
            }
        };
        if let Ok(Some(failure)) = self.with_sa(|db| Ok(db.allocator().flush_failure())) {
            keep(&failure);
        }
        if self.closed.swap(true, Release) {
            // Closed already, or being closed by another thread. While that
            // thread waits for sessions to end it is not waited for: the
            // store was there a moment ago and had no failure. Once it has
            // given the store up, this waits (at the lock) for what the
            // store's own close answered.
            return match &*locked(&self.close_failure) {
                Some((operation, path, os_error)) => Err(Error::FlushFailed {
                    operation,
                    path: path.clone(),
                    os_error: *os_error,
                }),
                None => Ok(()),
            };
        }
        let mut first = Ok(());
        let mut note = |result: Result<()>| {
            if let Err(failure) = &result {
                keep(failure);
            }
            if first.is_ok() {
                first = result;
            }
        };
        // The sessions first: a call that is inside one finishes, and what it
        // took a reference to is in `held` by then.
        for session in &sessions {
            note(session.gate.end());
        }
        drop(sessions);
        // Then every tree still held is given up, and the auxiliary session.
        match self.aux.enter() {
            Ok(mut entered) => {
                if let SessionState::Open(mut owned) =
                    std::mem::replace(&mut *entered.state, SessionState::Closed)
                {
                    let roots: Vec<PtrAddress> = self
                        .held
                        .iter()
                        .flat_map(|list| std::mem::take(&mut *locked(list)).roots)
                        .collect();
                    locked(&self.deferred).clear();
                    note(owned.with(|state| {
                        let mut first = Ok(());
                        for root in roots {
                            let released = state.ws.release_root(root);
                            if first.is_ok() {
                                first = released;
                            }
                        }
                        first
                    }));
                    note(owned.end());
                }
            }
            Err(e) => note(Err(e)),
        }
        // And the database, which nothing else holds now. `close_failure` is
        // held from before the store is given up until its close has
        // answered: a close by another thread that finds the store gone
        // waits there for that answer. (No session is waited for in here:
        // they have ended.)
        let closed = {
            let mut kept = locked(&self.close_failure);
            let db = self.sa.write().unwrap_or_else(|e| e.into_inner()).take();
            let closed = match db.map(Arc::try_unwrap) {
                Some(Ok(db)) if !self.read_only => db.close(),
                Some(Ok(_)) | None => Ok(()),
                Some(Err(_)) if self.read_only => Ok(()), // a read is under way; nothing to flush
                Some(Err(_)) => Err(Error::InvalidArgument(
                    "the database is still in use at close".into(),
                )),
            };
            if let Err(Error::FlushFailed {
                operation,
                path,
                os_error,
            }) = &closed
            {
                kept.get_or_insert((operation, path.clone(), *os_error));
            }
            closed
        };
        note(closed);
        self.root_writer_ended();
        first
    }
}

/// One reference to a root, shared by the copies of a tree and by the cursors
/// on it.
struct RootRef {
    db: Arc<DbCore>,
    root: PtrAddress,
    /// Where `db` remembers the reference; `None` for the empty tree and in a
    /// store opened read-only (no reference is taken).
    slot: Option<Slot>,
}
impl Drop for RootRef {
    fn drop(&mut self) {
        if let Some(slot) = self.slot {
            self.db.release(slot);
        }
    }
}

/// What the session handles share.
struct SessionCore {
    db: Arc<DbCore>,
    /// The engine's database when it is open read-only (there is no session
    /// then, and reads take no lock).
    reader_of: Option<Arc<sa::Database>>,
    /// A read session's: a tree it drops is never destroyed on its thread
    /// (C++ `read_session`'s `set_defer_destroy`): the reference goes to the
    /// database, which posts it to the release thread.
    reader: bool,
    gate: Gate,
    /// Transactions whose handles were dropped while their thread was inside
    /// the session (in a callback): aborted by the next call.
    orphans: Mutex<Vec<usize>>,
}

impl SessionCore {
    fn new(db: &Arc<DbCore>, state: SessionState, reader: bool) -> Result<Arc<SessionCore>> {
        let reader_of = if db.read_only { Some(db.sa()?) } else { None };
        let core = Arc::new(SessionCore {
            db: db.clone(),
            reader_of,
            reader,
            gate: Gate::new(state),
            orphans: Mutex::new(Vec::new()),
        });
        let mut sessions = locked(&db.sessions);
        if db.is_closed() {
            return Err(closed());
        }
        sessions.retain(|s| s.strong_count() != 0);
        sessions.push(Arc::downgrade(&core));
        Ok(core)
    }
    /// Runs `f` on the session (a write, or anything that changes what the
    /// session holds).
    fn with<R>(&self, f: impl for<'db> FnOnce(&mut State<'db>) -> Result<R>) -> Result<R> {
        if self.reader_of.is_some() {
            return Err(read_only());
        }
        let orphans = std::mem::take(&mut *locked(&self.orphans));
        let aborted = !orphans.is_empty();
        let result = self.gate.with(&self.db, |state| {
            for slot in orphans {
                if let Some(tx) = state.txs.get_mut(slot).and_then(Option::take) {
                    let _ = state.ws.abort_detached(tx);
                }
            }
            f(state)
        });
        if aborted {
            self.db.root_writer_ended();
        }
        result
    }
    /// Runs a read with a reader that holds a read lock for its length. From
    /// inside a callback of this session, the read goes through the
    /// database's auxiliary session.
    ///
    /// `ops` is counted in the row of the session the read goes through (see
    /// [`Ops`]); a database opened read-only has no session and counts nothing.
    fn read<R>(&self, ops: &mut Ops, f: impl for<'r> FnOnce(Reader<'r>) -> Result<R>) -> Result<R> {
        self.read_counted(ops, |reader, _| f(reader))
    }
    /// [`SessionCore::read`] for a read that hands keys or values to the
    /// caller: `f` adds their bytes to its second argument, and they are
    /// counted as read by the user in the I/O counters of the session the
    /// read went through (`sal::session_io`, gofractally/psitri#63: a load
    /// and a store on that session's own block), inside the entry of the
    /// session, as `ops` is. A database opened read-only counts nothing.
    ///
    /// (The bytes come back out of `f` instead of being counted through the
    /// reader it is given: a reader that is used again after the read has to
    /// be kept, which costs a point read more than the counting does.)
    fn read_counted<R>(
        &self,
        ops: &mut Ops,
        f: impl for<'r> FnOnce(Reader<'r>, &mut u64) -> Result<R>,
    ) -> Result<R> {
        if let Some(db) = &self.reader_of {
            *ops = Ops::default();
            if self.db.is_closed() {
                return Err(closed());
            }
            let reader = db.allocator().read_only_reader().ok_or_else(closed)?;
            return f(reader, &mut 0);
        }
        // (two closures, one for each session: each is entered from one place)
        if self.gate.entered_by_caller() {
            return self
                .db
                .aux
                .with(&self.db, |state| Self::read_through(state, ops, f));
        }
        self.gate
            .with(&self.db, |state| Self::read_through(state, ops, f))
    }
    /// The read `f` inside the entry of the session `state` is of.
    #[inline(always)]
    fn read_through<R>(
        state: &mut State<'_>,
        ops: &mut Ops,
        f: impl for<'r> FnOnce(Reader<'r>, &mut u64) -> Result<R>,
    ) -> Result<R> {
        ops.record(&state.ws);
        let mut handed = 0;
        let result = f(state.ws.reader(), &mut handed);
        if handed != 0 {
            state.ws.count_user_read(handed);
        }
        result
    }
    /// Counts what a handle that is going away still owes (operations, and
    /// bytes it handed over): through this session if nobody is inside it,
    /// else through the database's auxiliary session. (Dropped from inside a
    /// callback of both, the counts are lost.)
    fn settle(&self, ops: &mut Ops, bytes: &mut OwedBytes) {
        if self.reader_of.is_some() {
            return;
        }
        let mut record = |state: &mut State<'_>| {
            ops.record(&state.ws);
            state.ws.count_user_read(bytes.take());
        };
        let gate = match self.gate.try_enter() {
            Some(mut entered) => {
                if let SessionState::Open(owned) = &mut *entered.state {
                    owned.with(&mut record);
                    return;
                }
                &self.db.aux
            }
            None => &self.db.aux,
        };
        if let Ok(mut entered) = gate.enter() {
            if let SessionState::Open(owned) = &mut *entered.state {
                owned.with(&mut record);
            }
        }
    }
    /// One more reference to `root`, which the caller reaches through a tree
    /// it holds (a nested tree; a tree being copied for an editor).
    fn hold(&self, root: PtrAddress) -> Result<Arc<RootRef>> {
        if self.db.read_only {
            if self.db.is_closed() {
                return Err(closed());
            }
            return Ok(self.db.adopt(root));
        }
        let take = |state: &mut State<'_>| {
            state.ws.retain_root(root)?;
            Ok(self.db.adopt(root))
        };
        if self.gate.entered_by_caller() {
            return self.db.aux.with(&self.db, take);
        }
        self.gate.with(&self.db, take)
    }
    /// Gives back the reference in `slot` through this session, if the session
    /// is free to do it now (nobody is inside it, and it has been started).
    /// False when it is not: the database's auxiliary session does it then.
    fn release_own(&self, slot: Slot) -> bool {
        if self.reader {
            return false; // the database posts it (or, with no release thread, gives it back)
        }
        let Some(mut entered) = self.gate.try_enter() else {
            return false;
        };
        let SessionState::Open(owned) = &mut *entered.state else {
            return false;
        };
        owned.with(|state| {
            if let Some(root) = self.db.forget(slot) {
                let _ = state.ws.release_root(root);
            }
            state.ws.release_read_lock();
        });
        true
    }
    fn same_database(&self, root: &RootRef) -> Result<()> {
        if Arc::ptr_eq(&self.db, &root.db) {
            Ok(())
        } else {
            Err(Error::InvalidArgument(
                "the tree belongs to another database".into(),
            ))
        }
    }
    /// Gives up a transaction whose handle is going away.
    fn abandon(&self, slot: usize) {
        if self.gate.entered_by_caller() {
            locked(&self.orphans).push(slot);
            return;
        }
        let _ = self.with(
            |state| match state.txs.get_mut(slot).and_then(Option::take) {
                Some(tx) => state.ws.abort_detached(tx),
                None => Ok(()),
            },
        );
    }
}

// ── the database ───────────────────────────────────────────────────────────────

/// C++ `big_engine::database`. A handle: copies share the open store, and it
/// may be used from any thread. The store closes when the last handle of any
/// kind (database, session, transaction, tree, cursor) is gone, or at
/// [`Database::close`]; the compactor thread is stopped and joined either
/// way.
#[derive(Clone)]
pub struct Database {
    core: Arc<DbCore>,
}

impl Database {
    /// C++ `database::open(path, mode, cfg)`.
    ///
    /// `CreateOnly` refuses an existing database, `OpenExisting` and
    /// `ReadOnly` a missing one.
    ///
    /// A store that its last read-write owner did not close is **recovered**
    /// by a read-write open before it is used, as the C++ does it: from what
    /// the process left in the page cache when only the process stopped
    /// ([`RecoveryMode::AppCrash`]), from what the commits flushed when the
    /// machine stopped and `sync_mode` is `fsync` or stronger
    /// ([`RecoveryMode::PowerLoss`]). [`Database::recovery_performed`] says
    /// which. A read-only open refuses such a store
    /// ([`Error::NotCleanlyClosed`]), as the C++ read-only open does, and
    /// refuses a store a writer holds ([`Error::Locked`]).
    pub fn open(dir: &Path, mode: OpenMode, config: &Config) -> Result<Database> {
        Self::open_with(dir, mode, config, OpenOptions::default())
    }
    /// C++ `database::open(path, mode, cfg, recovery)`: [`Database::open`]
    /// with the choice of recovery. `options.recovery` other than
    /// [`RecoveryMode::None`] runs that recovery whatever the shutdown record
    /// says (`FullVerify` is the maintenance check: it fails the open on an
    /// object whose checksum does not match). Ignored by a read-only open.
    pub fn open_with(
        dir: &Path,
        mode: OpenMode,
        config: &Config,
        options: OpenOptions,
    ) -> Result<Database> {
        let read_only = mode == OpenMode::ReadOnly;
        let db = if read_only {
            sa::Database::open_read_only_with(dir, &config.runtime)?
        } else {
            let mode = match mode {
                OpenMode::CreateOrOpen => sal::OpenMode::CreateOrOpen,
                OpenMode::CreateOnly => sal::OpenMode::CreateNew,
                _ => sal::OpenMode::OpenExisting,
            };
            sa::Database::open_with_options(
                dir,
                mode,
                config.runtime,
                sa::OpenOptions {
                    recovery: options.recovery,
                    compactor: options.compactor,
                },
            )?
        };
        let recovered = db.recovery_performed();
        let db = Arc::new(db);
        let aux = if read_only {
            SessionState::Closed
        } else {
            // the database's own session, not one a user started: it is not
            // counted among the read and write sessions
            SessionState::Open(OwnedSession::new(db.clone(), sal::SessionKind::Background)?)
        };
        Ok(Database {
            core: Arc::new(DbCore {
                dir: dir.to_path_buf(),
                read_only,
                recovered,
                sa: RwLock::new(Some(db)),
                closed: AtomicBool::new(false),
                sessions: Mutex::new(Vec::new()),
                held: (0..HELD_LISTS)
                    .map(|_| Mutex::new(Held::default()))
                    .collect(),
                aux: Gate::new(aux),
                deferred: Mutex::new(Vec::new()),
                open_transactions: AtomicUsize::new(0),
                root_writer_ended: Mutex::new(0),
                root_writer_ended_cv: Condvar::new(),
                close_failure: Mutex::new(None),
            }),
        })
    }
    /// C++ `recovery_performed()`: the recovery this open ran
    /// ([`RecoveryMode::None`] when it ran none).
    pub fn recovery_performed(&self) -> RecoveryMode {
        self.core.recovered
    }
    /// C++ `start_write_session()`. Refused on a database opened read-only.
    /// The session takes one of the store's 64 session slots now.
    pub fn start_write_session(&self) -> Result<WriteSession> {
        if self.core.read_only {
            return Err(read_only());
        }
        let owned = OwnedSession::new(self.core.sa()?, sal::SessionKind::Write)?;
        Ok(WriteSession {
            core: SessionCore::new(&self.core, SessionState::Open(owned), false)?,
        })
    }
    /// C++ `start_read_session()`. The session takes one of the store's 64
    /// session slots at its first read (none in a store opened read-only).
    pub fn start_read_session(&self) -> Result<ReadSession> {
        if self.core.is_closed() {
            return Err(closed());
        }
        Ok(ReadSession {
            core: SessionCore::new(&self.core, SessionState::Unstarted, true)?,
        })
    }
    /// Closes the store now and reports what closing found: every session
    /// ends (a call that is under way on another thread finishes first),
    /// every tree still held is given up, the compactor is stopped and
    /// joined, the allocator flushes and closes its files, and the clean
    /// `shutdown` record is written. Handles that are still about answer
    /// every call with an error afterwards. Refused while a transaction or an
    /// editor is open: commit or abort it first.
    ///
    /// Dropping the last handle does the same and cannot report an error.
    pub fn close(self) -> Result<()> {
        self.core.close()
    }
    /// Waits until no writer holds the store in `dir` or `timeout` has passed;
    /// true when none does. To be called before opening a store whose writer
    /// process has just died or exited: its lock can outlive it by an instant
    /// ([`sal::wait_store_unlocked`]).
    pub fn wait_unlocked(dir: &Path, timeout: Duration) -> bool {
        sal::wait_store_unlocked(dir, timeout)
    }
    /// C++ `database::closed_cleanly(dir)`: whether the store in `dir` was
    /// closed by its last read-write owner.
    pub fn closed_cleanly(dir: &Path) -> bool {
        sal::shutdown_record::read(dir) == sal::shutdown_record::ShutdownState::Clean
    }
    /// C++ `usage()`: where the store stands against its limits: its size,
    /// the limit in force now, which of the two bounds that is, whether the
    /// last attempt to grow was refused. Any thread; also on a database
    /// opened read-only (where nothing is free or promised).
    pub fn usage(&self) -> Result<StorageUsage> {
        self.core.with_sa(|db| Ok(db.allocator().storage()))
    }
    /// C++ `health()`: the store's health figures for a sampler (see
    /// [`StoreHealth`] for each): segment counts by state, reclaimable
    /// bytes, the oldest reader's lag, session and queue counts, the
    /// compactor's heartbeat, totals of bytes written and of operations by
    /// kind.
    ///
    /// This call goes through the database's own lock (shared, as every call
    /// here does). A sampler should take a [`Database::health_reader`] once
    /// and sample through that instead: it takes no lock at all.
    pub fn health(&self) -> Result<StoreHealth> {
        self.core.with_sa(|db| Ok(db.health()))
    }
    /// A handle that samples the health figures by itself: relaxed loads of
    /// atomics in the mapped header and `session_ops.bin`. No segment is read
    /// (but, with a wait since sealing set, the close time in the footer of
    /// each segment that is over its threshold:
    /// [`Database::set_compact_min_sealed_ms`]),
    /// no lock is taken (not this database's, not the store's provider lock),
    /// nothing is allocated, the filesystem is not asked. For a thread that is
    /// not a session, as often as wanted, while writers and the compactor
    /// run. It does not keep the database open: once the database is closed
    /// and its last handle dropped, [`HealthReader::sample`] answers
    /// `None`.
    pub fn health_reader(&self) -> Result<HealthReader> {
        self.core.with_sa(|db| Ok(db.health_reader()))
    }
    /// C++ `database::set_compact_thresholds`: changes the compaction thresholds
    /// of the open store, in MiB of freed space: a segment qualifies for
    /// compaction from `unpinned_mb` on, a pinned one from `pinned_mb` on
    /// (which of those that qualify a pass moves:
    /// [`sal::Allocator::set_compact_thresholds`]).
    /// 0..=32 (the segment size; 32: only a segment that is wholly freed). Out
    /// of range: [`Error::InvalidArgument`], nothing changed. Any thread, while
    /// the compactor runs; in force from the compactor's next pass and in the
    /// health figures at once. The values of the configuration given to
    /// `open` are in force from the open (defaults 16 and 4).
    pub fn set_compact_thresholds(&self, unpinned_mb: u32, pinned_mb: u32) -> Result<()> {
        self.core
            .with_sa(|db| db.set_compact_thresholds(unpinned_mb, pinned_mb))
    }
    /// Changes the read cache's settings of the open store: whether reads are
    /// sampled for promotion, the window (seconds, not 0) the pinned cache's
    /// budget is spread over and after which a read's mark is cleared, and
    /// the pinned cache's size in MiB (32 per pinned segment). Any thread,
    /// while the store is read, written and compacted; a change starts the
    /// promotion controller again. See [`sal::Allocator::set_read_cache_settings`].
    pub fn set_read_cache_settings(&self, settings: sal::ReadCacheSettings) -> Result<()> {
        self.core.with_sa(|db| db.set_read_cache_settings(settings))
    }
    /// The read cache's settings in force.
    pub fn read_cache_settings(&self) -> Result<sal::ReadCacheSettings> {
        self.core.with_sa(|db| Ok(db.read_cache_settings()))
    }
    /// The read cache's totals since the store was created (bytes promoted,
    /// by where from and where to; what was left where it was).
    pub fn read_cache_totals(&self) -> Result<sal::CacheTotals> {
        self.core.with_sa(|db| Ok(db.read_cache_totals()))
    }
    /// The trees that handles hold now: how many, how many different ones, and
    /// for how long ([`HeldTrees`]). A tree a long-running reader holds stays
    /// alive, with everything only it reaches, however many blocks have been
    /// written and pruned since: this is where an operator sees it. (How many
    /// bytes a held tree alone keeps is not computed: it would take a walk of
    /// the tree.) Not on a hot path: it locks the lists the handles use.
    pub fn held_trees(&self) -> HeldTrees {
        self.core.held_trees()
    }
    /// C++ `pending_releases()`: references that wait to be given up by the
    /// release thread (queued by sessions, posted by dropped trees, or being
    /// destroyed). 0: every deferred release has been applied.
    pub fn pending_releases(&self) -> Result<u64> {
        self.core.with_sa(|db| Ok(db.pending_releases()))
    }
    /// C++ `wait_for_compactor(timeout)`: waits until nothing is pending
    /// ([`Database::pending_releases`]); true when nothing is. The name is the
    /// C++ engines'; it waits for the release thread, not for the compactor.
    /// What a test settles on before it counts objects.
    pub fn wait_for_compactor(&self, timeout: Duration) -> Result<bool> {
        self.core.with_sa(|db| Ok(db.wait_for_releases(timeout)))
    }
    /// The deferred releases' counters since this process opened the store:
    /// what was queued, posted, destroyed by the releasing thread and by the
    /// release thread, and the release thread's passes and busy time.
    pub fn release_stats(&self) -> Result<sal::ReleaseStats> {
        self.core.with_sa(|db| Ok(db.release_stats()))
    }
    /// C++ `object_count()` / `total_allocated_objects()`: how many objects
    /// the store holds (control blocks in use). What a test that nothing was
    /// leaked goes by: the count after giving something up is the count
    /// before it was made.
    pub fn object_count(&self) -> Result<u64> {
        self.core
            .with_sa(|db| Ok(db.allocator().control_blocks().total_allocations()))
    }
    /// How many commits of this process flushed to the device since the store
    /// was opened (a commit synced `none` or `mprotect`/`msync_async`
    /// publishes without waiting for the device and is not counted).
    pub fn commit_flushes(&self) -> Result<u64> {
        self.core.with_sa(|db| Ok(db.allocator().commit_flushes()))
    }
    /// Addresses the sessions queued for promotion that the compactor has not
    /// looked at yet (an instantaneous figure).
    pub fn read_cache_backlog(&self) -> Result<u64> {
        self.core.with_sa(|db| Ok(db.read_cache_backlog()))
    }
    /// Whether pinned segments are also locked into memory (`mlock`); off at
    /// open. See [`sal::Allocator::set_mlock_pinned`].
    pub fn set_mlock_pinned(&self, on: bool) -> Result<()> {
        self.core.with_sa(|db| {
            db.set_mlock_pinned(on);
            Ok(())
        })
    }
    /// C++ `database::compact_thresholds()`: the thresholds in force, MiB:
    /// `(unpinned_mb, pinned_mb)`.
    pub fn compact_thresholds(&self) -> Result<(u32, u32)> {
        self.core.with_sa(|db| Ok(db.compact_thresholds()))
    }
    /// The compactor takes a segment that is over its threshold only when it
    /// has been sealed (its writer has finished it) for `ms` milliseconds at
    /// least. 0, the default: no wait, as before this setting. What is
    /// short-lived in a segment dies in the first seconds after it is sealed;
    /// waiting them out, less is copied. A setting of this open, kept in the
    /// process and not stored: set it after every open. Any thread, while the
    /// compactor runs; in force from its next pass and in the health figures
    /// (`compact_min_sealed_ms`) at once. A store that cannot grow does not
    /// wait. See [`sal::Allocator::set_compact_min_sealed_ms`].
    pub fn set_compact_min_sealed_ms(&self, ms: u64) -> Result<()> {
        self.core.with_sa(|db| db.set_compact_min_sealed_ms(ms))
    }
    /// The wait since sealing in force, milliseconds.
    pub fn compact_min_sealed_ms(&self) -> Result<u64> {
        self.core.with_sa(|db| Ok(db.compact_min_sealed_ms()))
    }
    /// The Rust-only hybrid compaction policy's process-memory configuration.
    pub fn hybrid_compaction_config(&self) -> Result<sal::HybridCompactionConfig> {
        self.core.with_sa(|db| Ok(db.hybrid_compaction_config()))
    }
    /// Change the Rust-only hybrid compaction policy's process-memory
    /// configuration (not stored in the database; no on-disk format change).
    pub fn set_hybrid_compaction_config(&self, cfg: sal::HybridCompactionConfig) -> Result<()> {
        self.core.with_sa(|db| db.set_hybrid_compaction_config(cfg))
    }
    /// C++ `underlying_allocator().get_runtime_config()`: the configuration as
    /// the store holds it.
    pub fn runtime_config(&self) -> Result<RuntimeConfig> {
        self.core.with_sa(|db| Ok(db.allocator().config()))
    }
    /// Whether the database was opened [`OpenMode::ReadOnly`].
    pub fn read_only(&self) -> bool {
        self.core.read_only
    }
    /// The directory the database was opened in.
    pub fn directory(&self) -> &Path {
        &self.core.dir
    }
    /// Control blocks in use (C++ `get_total_allocated_objects`): a test's
    /// measure of whether anything was left allocated.
    pub fn total_allocated_objects(&self) -> Result<u64> {
        self.core
            .with_sa(|db| Ok(db.allocator().control_blocks().total_allocations()))
    }
    /// Compacts, on the calling thread, every segment with at least
    /// `min_freed` bytes of dead space (0: every segment nobody is writing).
    /// The compactor thread does this by the configured thresholds; this is
    /// for tools and tests.
    pub fn compact_now(&self, min_freed: u32) -> Result<CompactStats> {
        self.core.with_sa(|db| db.compact_now(min_freed))
    }
    /// Force defragmentation: pack all live objects into contiguous segments at
    /// the head of the file and truncate the free tail. Requires no open read or
    /// write sessions (no active transactions); the database's own auxiliary
    /// background session is allowed. The final file size is rounded to whole
    /// 32 MiB segments, so `padding_bytes` is the segment-rounded slack.
    pub fn force_defrag(&self) -> Result<sal::DefragStats> {
        self.core.with_sa(|db| db.force_defrag())
    }
}

impl KvDatabase for Database {
    type Error = Error;
    type WriteSession = WriteSession;
    type ReadSession = ReadSession;
    fn start_write_session(&self) -> Result<WriteSession> {
        Database::start_write_session(self)
    }
    fn start_read_session(&self) -> Result<ReadSession> {
        Database::start_read_session(self)
    }
}
impl OpenableDatabase<OpenMode> for Database {
    type Config = Config;
    fn open(dir: &Path, mode: OpenMode, config: &Config) -> Result<Database> {
        Database::open(dir, mode, config)
    }
}

// ── trees ──────────────────────────────────────────────────────────────────────

/// A tree as a session's: the reference to its root, and the session reads go
/// through.
#[derive(Clone)]
struct Attached {
    session: Arc<SessionCore>,
    /// `Some` until this value is dropped.
    root: Option<Arc<RootRef>>,
}
impl Attached {
    fn root(&self) -> &Arc<RootRef> {
        self.root.as_ref().expect("present until the drop")
    }
    /// The address of the tree's root node.
    fn address(&self) -> PtrAddress {
        self.root().root
    }
}
impl Drop for Attached {
    /// The last holder of a tree gives its reference back. When that holder
    /// is a tree or a cursor of a session (the usual case: a reader drops
    /// what it read), it does so through its own session, which nobody else
    /// is using; only what a session cannot do just now, and trees that
    /// belong to no session (`SharedTree`), go through the database's
    /// auxiliary session, where threads take turns.
    fn drop(&mut self) {
        let Some(root) = self.root.take() else {
            return;
        };
        if root.slot.is_none() {
            return;
        }
        // (`into_inner`: exactly one of the holders that drop at the same
        // moment is the last)
        if let Some(mut last) = Arc::into_inner(root) {
            if let Some(slot) = last.slot {
                if self.session.release_own(slot) {
                    last.slot = None;
                }
            }
            // else: `last` is dropped here and goes through the database
        }
    }
}

/// C++ `sal_art_ref::radix::tree`, `psitri::snapshot_for<big_engine>`: an
/// owned tree, bound to the session that made it. What `get_root` returns is
/// a frozen snapshot of the root's committed state; the same type is what an
/// editor hands off (`get_tree`), what `set_root` exchanges and what
/// `upsert_subtree` stores.
///
/// Copies share one reference to the tree's root (the C++ takes a reference
/// per copy). `Tree::default()` is the empty tree of `set_root({})`: it can be
/// assigned, but it is not attached to a database and no cursor can be made on
/// it. A tree from `get_root` or `create_temporary_tree` is attached and
/// readable also when it holds no key.
///
/// Reads go through the tree's session (see the module documentation); to
/// read it on another thread, [`WriteSession::share`] it and let that thread's
/// session [`ReadSession::adopt`] it or make a cursor on it.
#[derive(Clone, Default)]
pub struct Tree {
    inner: Option<Attached>,
}

/// C++ `sal_art_ref::radix::shared_tree`: an owning reference to a tree that
/// belongs to the database, not to a session. It is `Send + Sync`, and is
/// copied, moved and dropped on any thread with no session. It is what
/// crosses between threads: the writer shares what it built
/// ([`WriteSession::share`]), any thread keeps it alive, and each reader
/// opens its own cursor on it ([`ReadSession::borrow_cursor`]). The tree it
/// names is immutable: holding it forces the writer to copy what it changes.
///
/// `SharedTree::default()` is the empty tree.
#[derive(Clone, Default)]
pub struct SharedTree {
    root: Option<Arc<RootRef>>,
}

impl SharedTree {
    /// C++ `explicit operator bool`: false for the empty tree.
    pub fn is_empty(&self) -> bool {
        self.root.as_ref().is_none_or(|r| r.root.is_null())
    }
}
impl std::fmt::Debug for SharedTree {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.root {
            Some(root) => write!(f, "SharedTree({:?})", root.root),
            None => f.write_str("SharedTree(empty)"),
        }
    }
}

impl std::fmt::Debug for Tree {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.inner {
            Some(tree) => write!(f, "Tree({:?})", tree.address()),
            None => f.write_str("Tree(unattached)"),
        }
    }
}

impl Tree {
    fn of(session: &Arc<SessionCore>, root: Arc<RootRef>) -> Tree {
        Tree {
            inner: Some(Attached {
                session: session.clone(),
                root: Some(root),
            }),
        }
    }
    fn attached(&self) -> Result<&Attached> {
        self.inner.as_ref().ok_or_else(|| {
            Error::InvalidArgument(
                "a default-constructed tree is not attached to a database: it can be assigned \
                 with set_root, not read"
                    .into(),
            )
        })
    }
    /// The root's address for a call on `session`'s database (null for
    /// `Tree::default()`).
    fn root_for(&self, session: &SessionCore) -> Result<PtrAddress> {
        match &self.inner {
            None => Ok(NULL_PTR_ADDRESS),
            Some(tree) => {
                session.same_database(tree.root())?;
                Ok(tree.address())
            }
        }
    }
    /// Whether the tree is attached to a database (anything but
    /// `Tree::default()`).
    pub fn is_attached(&self) -> bool {
        self.inner.is_some()
    }

    /// C++ `snapshot_cursor()`: a cursor over the tree.
    pub fn snapshot_cursor(&self) -> Result<Cursor> {
        Ok(Cursor::new(self.attached()?.clone()))
    }
    /// C++ `get(key, callback, offset, length)`.
    pub fn get_range_with(
        &self,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool> {
        let tree = self.attached()?;
        read_range(
            &tree.session,
            Op::CursorGet,
            tree.address(),
            key,
            callback,
            offset,
            length,
        )
    }
    /// C++ `get(key, callback)`.
    pub fn get_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<bool> {
        self.get_range_with(key, callback, 0, READ_ALL)
    }
    /// C++ `get<std::string>(key)`: `None` if the key is absent or holds a
    /// subtree.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.get_range(key, 0, READ_ALL)
    }
    /// C++ `get<std::string>(key, offset, length)`.
    pub fn get_range(&self, key: &[u8], offset: u64, length: u64) -> Result<Option<Vec<u8>>> {
        let mut result = None;
        self.get_range_with(key, |v| result = Some(v.to_vec()), offset, length)?;
        Ok(result)
    }
    /// C++ `get_point(key, callback)`: the point read with three outcomes.
    /// What `get_with` does, and a key that holds a nested tree is
    /// [`PointRead::Subtree`] (the callback is not called) instead of not
    /// found. No cursor, and counted as `get_with` is.
    pub fn get_point_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<PointRead> {
        let tree = self.attached()?;
        read_point(&tree.session, Op::CursorGet, tree.address(), key, callback)
    }
    /// [`Self::get_point_with`] into the caller's buffer: on
    /// [`PointRead::Found`] `out` is cleared and holds the value (one copy,
    /// and no allocation when its capacity is enough); otherwise `out` is
    /// left as it was.
    pub fn get_point_into(&self, key: &[u8], out: &mut Vec<u8>) -> Result<PointRead> {
        self.get_point_with(key, |v| {
            out.clear();
            out.extend_from_slice(v);
        })
    }
    /// C++ `get_subtree(key)`: the nested tree stored under `key`, held.
    pub fn get_subtree(&self, key: &[u8]) -> Result<Option<Tree>> {
        let tree = self.attached()?;
        let root = tree.address();
        let found = tree.session.read(&mut Ops::of(Op::CursorFind), |reader| {
            Ok(sa::Tree::at(reader, root)
                .get_subtree(key)?
                .map(|sub| sub.root_address()))
        })?;
        found
            .map(|sub| Ok(Tree::of(&tree.session, tree.session.hold(sub)?)))
            .transpose()
    }
    /// C++ `get_any(key)`: the value of whatever kind.
    pub fn get_any(&self, key: &[u8]) -> Result<Option<AnyValue>> {
        let tree = self.attached()?;
        read_any(&tree.session, Op::CursorGet, tree.address(), key)
    }
    /// C++ `write_session::share(tree)` without the session: the tree as the
    /// database's, to hand to another thread.
    pub fn share(&self) -> SharedTree {
        SharedTree {
            root: self.inner.as_ref().map(|tree| tree.root().clone()),
        }
    }
}

// The point read with three outcomes, on everything that has `get_with`.
impl PointReader for Tree {
    type Error = Error;
    fn get_point_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<PointRead> {
        Tree::get_point_with(self, key, callback)
    }
}
impl PointReader for Cursor {
    type Error = Error;
    fn get_point_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<PointRead> {
        Cursor::get_point_with(self, key, callback)
    }
}
impl PointReader for Transaction {
    type Error = Error;
    fn get_point_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<PointRead> {
        Transaction::get_point_with(self, key, callback)
    }
}
impl PointReader for RootEditor<'_> {
    type Error = Error;
    fn get_point_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<PointRead> {
        RootEditor::get_point_with(self, key, callback)
    }
}
impl PointReader for WriteTransaction {
    type Error = Error;
    fn get_point_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<PointRead> {
        WriteTransaction::get_point_with(self, key, callback)
    }
}

impl KvTree for Tree {
    type Error = Error;
    type Cursor = Cursor;
    fn snapshot_cursor(&self) -> Result<Cursor> {
        Tree::snapshot_cursor(self)
    }
}
impl RangeReader for Tree {
    type Error = Error;
    fn get_range_with(
        &self,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool> {
        Tree::get_range_with(self, key, callback, offset, length)
    }
}

/// What a read without a type gives (C++ `get_any`, `value_any`): plain bytes,
/// a typed value's number and token, or a nested tree.
#[derive(Clone, Debug)]
pub enum AnyValue {
    Bytes(Vec<u8>),
    /// A typed value (`docs/api/reference.md`, "Typed values in the Large
    /// Engine"). The token is returned as stored: this port has no retain or
    /// release hooks, so it must not be taken for a reference of its own.
    Typed {
        typenum: u16,
        token: Vec<u8>,
    },
    Subtree(Tree),
}

fn read_range(
    session: &SessionCore,
    op: Op,
    root: PtrAddress,
    key: &[u8],
    callback: impl FnOnce(&[u8]),
    offset: u64,
    length: u64,
) -> Result<bool> {
    session.read_counted(&mut Ops::of(op), |reader, handed| {
        let tree = sa::Tree::at(reader, root);
        // A whole read goes the way whole reads always went.
        let value = if offset == 0 && length == READ_ALL {
            tree.get(key)?
        } else {
            tree.get_range(key, offset, length)?
        };
        Ok(match value {
            Some(bytes) => {
                *handed += bytes.len() as u64;
                callback(&bytes);
                true
            }
            None => false,
        })
    })
}
/// The point read with three outcomes (C++ `get_point`,
/// gofractally/psibase#2402): the lookup of a whole `get`, and a key that
/// holds a nested tree is said to hold one. A typed value is an error, as in
/// `get`.
///
/// The bytes of the value handed to `callback` are added to `handed`, for
/// the caller to count as read by the user.
fn point_of(
    tree: sa::Tree<'_>,
    key: &[u8],
    callback: impl FnOnce(&[u8]),
    handed: &mut u64,
) -> Result<PointRead> {
    Ok(match tree.get_any(key)? {
        None => PointRead::NotFound,
        Some(sa::Value::Bytes(bytes)) => {
            *handed += bytes.len() as u64;
            callback(&bytes);
            PointRead::Found
        }
        Some(sa::Value::Subtree(_)) => PointRead::Subtree,
        Some(sa::Value::Typed { typenum, .. }) => {
            return Err(Error::InvalidType { stored: typenum })
        }
    })
}
fn read_point(
    session: &SessionCore,
    op: Op,
    root: PtrAddress,
    key: &[u8],
    callback: impl FnOnce(&[u8]),
) -> Result<PointRead> {
    session.read_counted(&mut Ops::of(op), |reader, handed| {
        point_of(sa::Tree::at(reader, root), key, callback, handed)
    })
}
fn read_any(
    session: &Arc<SessionCore>,
    op: Op,
    root: PtrAddress,
    key: &[u8],
) -> Result<Option<AnyValue>> {
    enum Found {
        Value(AnyValue),
        Subtree(PtrAddress),
    }
    let found = session.read_counted(&mut Ops::of(op), |reader, handed| {
        Ok(sa::Tree::at(reader, root).get_any(key)?.map(|v| match v {
            sa::Value::Bytes(b) => {
                *handed += b.len() as u64;
                Found::Value(AnyValue::Bytes(b.into_owned()))
            }
            sa::Value::Typed { typenum, token } => {
                *handed += token.len() as u64;
                Found::Value(AnyValue::Typed {
                    typenum,
                    token: token.to_vec(),
                })
            }
            sa::Value::Subtree(sub) => Found::Subtree(sub.root_address()),
        }))
    })?;
    Ok(match found {
        None => None,
        Some(Found::Value(v)) => Some(v),
        Some(Found::Subtree(sub)) => Some(AnyValue::Subtree(Tree::of(session, session.hold(sub)?))),
    })
}

// ── cursors ────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Place {
    Rend,
    Valid,
    End,
}

/// An entry a cursor has read: where its key is in the cursor's buffer, and
/// its value when that was plain bytes short enough to take along.
#[derive(Clone, Copy)]
struct Entry {
    key: (u32, u32),
    value: Option<(u32, u32)>,
}

/// The entries a cursor has read, in the order it was moving, with their
/// bytes in one buffer (no allocation per entry).
#[derive(Clone, Default)]
struct Batch {
    entries: Vec<Entry>,
    bytes: Vec<u8>,
}
impl Batch {
    fn clear(&mut self) {
        self.entries.clear();
        self.bytes.clear();
    }
    fn put(&mut self, part: &[u8]) -> (u32, u32) {
        let start = self.bytes.len() as u32;
        self.bytes.extend_from_slice(part);
        (start, self.bytes.len() as u32)
    }
    /// Takes along the entry `c` is on.
    fn push(&mut self, c: &sa::Cursor<'_>) {
        let key = self.put(c.key());
        // Anything that is not short plain bytes (a long value, a typed value,
        // a subtree, an entry that cannot be read) is left to be read where it
        // is asked for, with whatever that read answers.
        let value = match c.value_size() {
            Ok(Some(size)) if size <= PEEK => match c.value() {
                Ok(Some(value)) => Some(self.put(&value)),
                _ => None,
            },
            _ => None,
        };
        self.entries.push(Entry { key, value });
    }
    fn key(&self, at: usize) -> &[u8] {
        let (start, end) = self.entries[at].key;
        &self.bytes[start as usize..end as usize]
    }
    fn key_len(&self, at: usize) -> u64 {
        let (start, end) = self.entries[at].key;
        (end - start) as u64
    }
    fn value(&self, at: usize) -> Option<&[u8]> {
        self.entries[at]
            .value
            .map(|(start, end)| &self.bytes[start as usize..end as usize])
    }
}

/// A value up to this size is copied when a cursor reads the entry it is in,
/// so that reading it afterwards costs no second descent.
const PEEK: u64 = 512;
/// The most entries a cursor reads ahead of where it is.
const READ_AHEAD: usize = 64;

/// C++ `big_engine::cursor`: a cursor over a tree as it was when the cursor
/// was made. It holds the tree, so it can be kept across later writes and
/// commits and goes on showing what it showed.
///
/// A new cursor is at the end; position it before calling [`Cursor::key`].
///
/// A cursor reads through the session it was made by, and holds that
/// session's read lock only for the length of each call. It does not hold a
/// place in the store between calls: it keeps the key it is on, and the
/// entries it read on the way. A seek is one descent and takes the entry's
/// value along when it is short; a run of `next` (or `prev`) descends once
/// for a batch of entries, 4 at first and up to 64 as the run goes on. The
/// tree cannot change under it, so what was read ahead is what is there.
#[derive(Clone)]
pub struct Cursor {
    tree: Attached,
    place: Place,
    /// The entries read, in the order the cursor was moving (`forward`); the
    /// cursor is on entry `at` of it when `place` is `Valid`.
    ahead: Batch,
    /// The batch before, kept for its memory.
    spare: Batch,
    at: usize,
    forward: bool,
    /// The read that filled `ahead` reached the end it was moving toward.
    exhausted: bool,
    /// How many entries the next read ahead asks for.
    batch: usize,
    /// Operations performed and not yet counted in the session's row.
    owed: Ops,
    /// Bytes handed over and not yet counted in the session's I/O counters.
    owed_bytes: OwedBytes,
}
impl Drop for Cursor {
    fn drop(&mut self) {
        if !self.owed.is_empty() || self.owed_bytes.0 != 0 {
            self.tree
                .session
                .settle(&mut self.owed, &mut self.owed_bytes);
        }
    }
}

impl Cursor {
    fn new(tree: Attached) -> Cursor {
        Cursor {
            tree,
            place: Place::End,
            ahead: Batch::default(),
            spare: Batch::default(),
            at: 0,
            forward: true,
            exhausted: false,
            batch: 0,
            owed: Ops::default(),
            owed_bytes: OwedBytes(0),
        }
    }
    fn leave(&mut self, place: Place) {
        self.place = place;
        self.ahead.clear();
        self.at = 0;
        self.exhausted = false;
    }

    /// An absolute positioning: `f` on a new `sal_art_ref` cursor.
    ///
    /// (The key of the entry a move ends on is the caller's to read,
    /// [`Cursor::key`], and is counted as read by the user once, by the move:
    /// here and in a read ahead inside the entry of the session, for a step
    /// to an entry already read with what the cursor owes.)
    fn seek(
        &mut self,
        forward: bool,
        f: impl for<'a> FnOnce(&mut sa::Cursor<'a>) -> Result<bool>,
    ) -> Result<bool> {
        let root = self.tree.address();
        let (ahead, owed_bytes) = (&mut self.ahead, &mut self.owed_bytes);
        let landed = self
            .tree
            .session
            .read_counted(&mut self.owed, |reader, handed| {
                *handed += owed_bytes.take();
                let mut c = sa::Tree::at(reader, root).cursor();
                Ok(match f(&mut c)? {
                    true => {
                        ahead.clear();
                        ahead.push(&c);
                        *handed += ahead.key_len(0);
                        Ok(())
                    }
                    false => Err(if c.is_rend() { Place::Rend } else { Place::End }),
                })
            });
        self.batch = 0;
        self.forward = forward;
        match landed {
            Ok(Ok(())) => {
                self.place = Place::Valid;
                self.at = 0;
                self.exhausted = false;
                Ok(true)
            }
            Ok(Err(place)) => {
                self.leave(place);
                Ok(false)
            }
            Err(e) => {
                // as a `sal_art_ref` cursor: an error leaves the cursor at the end
                self.leave(Place::End);
                Err(e)
            }
        }
    }
    /// A step from the entry the cursor is on, in the direction `forward`.
    fn advance(&mut self, forward: bool) -> Result<bool> {
        debug_assert!(self.place == Place::Valid);
        // an entry already read, on either side of the current one
        if forward == self.forward {
            if self.at + 1 < self.ahead.entries.len() {
                self.at += 1;
                self.owed_bytes.0 += self.ahead.key_len(self.at);
                return Ok(true);
            }
            if self.exhausted {
                self.leave(if forward { Place::End } else { Place::Rend });
                return Ok(false);
            }
        } else if self.at > 0 {
            self.at -= 1;
            self.owed_bytes.0 += self.ahead.key_len(self.at);
            return Ok(true);
        }
        // read on from the current key
        self.batch = if forward == self.forward {
            (self.batch * 2).clamp(4, READ_AHEAD)
        } else {
            4
        };
        let (root, batch) = (self.tree.address(), self.batch);
        let key = self.ahead.key(self.at);
        let (next, owed_bytes) = (&mut self.spare, &mut self.owed_bytes);
        next.clear();
        let read = self
            .tree
            .session
            .read_counted(&mut self.owed, |reader, handed| {
                *handed += owed_bytes.take();
                let mut c = sa::Tree::at(reader, root).cursor();
                if !c.find(key)? {
                    return Err(Error::corrupt(
                        "a cursor's key is no longer in the tree the cursor holds",
                    ));
                }
                let mut exhausted = false;
                while next.entries.len() < batch {
                    if !(if forward { c.next() } else { c.prev() })? {
                        exhausted = true;
                        break;
                    }
                    next.push(&c);
                }
                if !next.entries.is_empty() {
                    // the entry the step ends on
                    *handed += next.key_len(0);
                }
                Ok(exhausted)
            });
        match read {
            Ok(exhausted) => {
                self.forward = forward;
                if self.spare.entries.is_empty() {
                    self.leave(if forward { Place::End } else { Place::Rend });
                    return Ok(false);
                }
                std::mem::swap(&mut self.ahead, &mut self.spare);
                self.at = 0;
                self.exhausted = exhausted;
                Ok(true)
            }
            Err(e) => {
                self.leave(Place::End);
                Err(e)
            }
        }
    }
    /// Reads at the entry the cursor is on, through a `sal_art_ref` cursor put
    /// there.
    /// (`f` adds the bytes of what it hands to the caller to its second
    /// argument: [`SessionCore::read_counted`].)
    fn here<R>(
        &mut self,
        f: impl for<'a> FnOnce(&sa::Cursor<'a>, &mut u64) -> Result<R>,
    ) -> Result<R> {
        let root = self.tree.address();
        let key = self.ahead.key(self.at);
        let owed_bytes = &mut self.owed_bytes;
        self.tree
            .session
            .read_counted(&mut self.owed, |reader, handed| {
                *handed += owed_bytes.take();
                let mut c = sa::Tree::at(reader, root).cursor();
                if !c.find(key)? {
                    return Err(Error::corrupt(
                        "a cursor's key is no longer in the tree the cursor holds",
                    ));
                }
                f(&c, handed)
            })
    }

    pub fn seek_begin(&mut self) -> Result<bool> {
        self.owed.one = Some(Op::CursorSeek);
        self.seek(true, |c| c.seek_begin())
    }
    pub fn seek_last(&mut self) -> Result<bool> {
        self.owed.one = Some(Op::CursorSeek);
        self.seek(false, |c| c.seek_last())
    }
    /// The first key `>= key`.
    pub fn lower_bound(&mut self, key: &[u8]) -> Result<bool> {
        self.owed.one = Some(Op::CursorLowerBound);
        self.seek(true, |c| c.lower_bound(key))
    }
    /// The last key `<= key` (a floor lookup, not `std::map::upper_bound`).
    pub fn upper_bound(&mut self, key: &[u8]) -> Result<bool> {
        self.owed.one = Some(Op::CursorUpperBound);
        self.seek(false, |c| c.upper_bound(key))
    }
    /// Moves forward; false, and the cursor at the end, after the last key.
    /// From before the first key this is `seek_begin`; at the end it stays
    /// there.
    // The C++ name; fallible and lending, so it cannot be `Iterator::next`.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<bool> {
        self.owed.next += 1;
        match self.place {
            Place::End => Ok(false),
            Place::Rend => self.seek(true, |c| c.seek_begin()),
            Place::Valid => self.advance(true),
        }
    }
    /// Moves backward; false, and the cursor before the first key, at the
    /// first. From the end this is `seek_last`.
    pub fn prev(&mut self) -> Result<bool> {
        self.owed.prev += 1;
        match self.place {
            Place::Rend => Ok(false),
            Place::End => self.seek(false, |c| c.seek_last()),
            Place::Valid => self.advance(false),
        }
    }
    pub fn is_end(&self) -> bool {
        self.place == Place::End
    }
    pub fn is_rend(&self) -> bool {
        self.place == Place::Rend
    }
    /// The key of the entry the cursor is on; empty when it is on none.
    pub fn key(&self) -> &[u8] {
        match self.place {
            Place::Valid => self.ahead.key(self.at),
            _ => &[],
        }
    }

    /// C++ `get_value(callback, offset, length)`.
    pub fn get_value_range(
        &mut self,
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool> {
        self.owed.value += 1;
        if self.place != Place::Valid {
            return Ok(false);
        }
        // (what is handed over is counted as read by the user: from the
        // entries read ahead with what the cursor owes its session, else in
        // the entry of the session that reads it)
        if let Some(value) = self.ahead.value(self.at) {
            let part = adb::value_slice(value, offset, length);
            self.owed_bytes.0 += part.len() as u64;
            callback(part);
            return Ok(true);
        }
        self.here(|c, handed| {
            let value = if offset == 0 && length == READ_ALL {
                c.value()?
            } else {
                c.value_range(offset, length)?
            };
            Ok(match value {
                Some(bytes) => {
                    *handed += bytes.len() as u64;
                    callback(&bytes);
                    true
                }
                None => false,
            })
        })
    }
    /// C++ `get_value(callback)`: lends the value at the current position.
    /// False, and no call, at either end and on a subtree.
    pub fn get_value(&mut self, callback: impl FnOnce(&[u8])) -> Result<bool> {
        self.get_value_range(callback, 0, READ_ALL)
    }
    /// C++ `value<std::string>()`.
    pub fn value(&mut self) -> Result<Option<Vec<u8>>> {
        self.value_range(0, READ_ALL)
    }
    /// C++ `value<std::string>(offset, length)`.
    pub fn value_range(&mut self, offset: u64, length: u64) -> Result<Option<Vec<u8>>> {
        let mut result = None;
        self.get_value_range(|v| result = Some(v.to_vec()), offset, length)?;
        Ok(result)
    }
    /// C++ `value_size()`: the size of the value at the current position
    /// without reading it; `None` at either end and on a subtree (where the
    /// C++ returns -1).
    pub fn value_size(&mut self) -> Result<Option<u64>> {
        self.owed.value_size += 1;
        if self.place != Place::Valid {
            return Ok(None);
        }
        if let Some(value) = self.ahead.value(self.at) {
            return Ok(Some(value.len() as u64));
        }
        self.here(|c, _| c.value_size())
    }
    /// Whether the entry the cursor is on is a nested tree.
    pub fn is_subtree(&mut self) -> Result<bool> {
        if self.place != Place::Valid || self.ahead.value(self.at).is_some() {
            return Ok(false);
        }
        self.here(|c, _| c.is_subtree())
    }
    /// The tree of C++ `subtree_cursor()`: the nested tree at the current
    /// position, held, bound to the cursor's session. `None` when the entry
    /// is not one.
    pub fn subtree(&mut self) -> Result<Option<Tree>> {
        if self.place != Place::Valid || self.ahead.value(self.at).is_some() {
            return Ok(None);
        }
        let found = self.here(|c, _| Ok(c.subtree()?.map(|sub| sub.root_address())))?;
        found
            .map(|sub| Ok(Tree::of(&self.tree.session, self.tree.session.hold(sub)?)))
            .transpose()
    }
    /// C++ `subtree_shared()`: the nested tree at the current position as the
    /// database's.
    pub fn subtree_shared(&mut self) -> Result<Option<SharedTree>> {
        Ok(self.subtree()?.map(|tree| tree.share()))
    }
    /// C++ `subtree_cursor()`: a cursor over the nested tree at the current
    /// position.
    pub fn subtree_cursor(&mut self) -> Result<Option<Cursor>> {
        match self.subtree()? {
            Some(tree) => Ok(Some(tree.snapshot_cursor()?)),
            None => Ok(None),
        }
    }
    /// C++ `share()`: the tree the cursor reads, as the database's.
    pub fn share(&self) -> SharedTree {
        SharedTree {
            root: Some(self.tree.root().clone()),
        }
    }

    /// C++ `get(key, callback, offset, length)`: a point read on the cursor's
    /// tree. It does not move the cursor.
    pub fn get_range_with(
        &self,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool> {
        read_range(
            &self.tree.session,
            Op::CursorGet,
            self.tree.address(),
            key,
            callback,
            offset,
            length,
        )
    }
    /// C++ `get(key, callback)`.
    pub fn get_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<bool> {
        self.get_range_with(key, callback, 0, READ_ALL)
    }
    /// C++ `get<std::string>(key)`.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.get_range(key, 0, READ_ALL)
    }
    /// C++ `get<std::string>(key, offset, length)`.
    pub fn get_range(&self, key: &[u8], offset: u64, length: u64) -> Result<Option<Vec<u8>>> {
        let mut result = None;
        self.get_range_with(key, |v| result = Some(v.to_vec()), offset, length)?;
        Ok(result)
    }
    /// C++ `get_point(key, callback)`: the point read with three outcomes on
    /// the cursor's tree (see [`Tree::get_point_with`]). It does not move the
    /// cursor.
    pub fn get_point_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<PointRead> {
        read_point(
            &self.tree.session,
            Op::CursorGet,
            self.tree.address(),
            key,
            callback,
        )
    }
    /// [`Self::get_point_with`] into the caller's buffer: on
    /// [`PointRead::Found`] `out` is cleared and holds the value (one copy,
    /// and no allocation when its capacity is enough); otherwise `out` is
    /// left as it was.
    pub fn get_point_into(&self, key: &[u8], out: &mut Vec<u8>) -> Result<PointRead> {
        self.get_point_with(key, |v| {
            out.clear();
            out.extend_from_slice(v);
        })
    }
}

impl KvCursor for Cursor {
    type Error = Error;
    fn seek_begin(&mut self) -> Result<bool> {
        Cursor::seek_begin(self)
    }
    fn lower_bound(&mut self, key: &[u8]) -> Result<bool> {
        Cursor::lower_bound(self, key)
    }
    fn next(&mut self) -> Result<bool> {
        Cursor::next(self)
    }
    fn is_end(&self) -> bool {
        Cursor::is_end(self)
    }
    fn key(&self) -> &[u8] {
        Cursor::key(self)
    }
    fn value(&mut self) -> Result<Option<Vec<u8>>> {
        Cursor::value(self)
    }
}
impl MergeableCursor for Cursor {
    fn seek_last(&mut self) -> Result<bool> {
        Cursor::seek_last(self)
    }
    fn upper_bound(&mut self, key: &[u8]) -> Result<bool> {
        Cursor::upper_bound(self, key)
    }
    fn prev(&mut self) -> Result<bool> {
        Cursor::prev(self)
    }
    fn is_rend(&self) -> bool {
        Cursor::is_rend(self)
    }
    fn is_subtree(&mut self) -> Result<bool> {
        Cursor::is_subtree(self)
    }
    fn get_value(&mut self, callback: impl FnOnce(&[u8])) -> Result<bool> {
        Cursor::get_value(self, callback)
    }
    fn get_with(&mut self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<bool> {
        Cursor::get_with(self, key, callback)
    }
}
impl RangeCursor for Cursor {
    fn get_range_with(
        &mut self,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool> {
        Cursor::get_range_with(self, key, callback, offset, length)
    }
    fn get_value_range(
        &mut self,
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool> {
        Cursor::get_value_range(self, callback, offset, length)
    }
}

// ── sessions ───────────────────────────────────────────────────────────────────

/// C++ `big_engine::write_session`: where transactions and trees come from.
/// One per writing thread; copies are handles on the same session. See the
/// module documentation for threads.
#[derive(Clone)]
pub struct WriteSession {
    core: Arc<SessionCore>,
}

/// Becomes a root's writer: `attempt` is tried until it does not answer
/// "busy" (`Ok(None)`), sleeping between tries until some root's writer has
/// ended. Nothing is held while it sleeps.
fn wait_for_root<R>(
    db: &DbCore,
    root: u32,
    wait: bool,
    mut attempt: impl FnMut() -> Result<Option<R>>,
) -> Result<R> {
    loop {
        let epoch = db.root_writer_epoch();
        match attempt()? {
            Some(result) => return Ok(result),
            None if !wait => return Err(busy(root)),
            None => db.wait_for_root_writer(epoch),
        }
    }
}

impl WriteSession {
    fn begin(&self, root: u32, wait: bool) -> Result<usize> {
        wait_for_root(&self.core.db, root, wait, || {
            self.core
                .with(|state| Ok(state.ws.try_begin_detached(root)?.map(|tx| state.keep(tx))))
        })
    }
    /// C++ `start_transaction(root)`: a transaction on root `root`
    /// (0..=1023), working on the tree as committed.
    ///
    /// **Waits** while a transaction of another thread is the root's writer,
    /// and then starts from what that one published. Fails at once when the
    /// root's writer is a transaction the calling thread started (see "The
    /// rule about waiting" in the module documentation).
    pub fn start_transaction(&self, root: u32) -> Result<Transaction> {
        let slot = self.begin(root, true)?;
        Ok(Transaction::new(&self.core, root, slot))
    }
    /// [`WriteSession::start_transaction`] without the wait: a root that has
    /// a writer is refused with [`Error::InvalidArgument`].
    pub fn try_start_transaction(&self, root: u32) -> Result<Transaction> {
        let slot = self.begin(root, false)?;
        Ok(Transaction::new(&self.core, root, slot))
    }
    /// C++ `get_root(root)`: the committed tree of root `root`, held: a frozen
    /// snapshot.
    pub fn get_root(&self, root: u32) -> Result<Tree> {
        Ok(self.get_root_versioned(root)?.0)
    }
    /// [`WriteSession::get_root`], with the number of the commit that
    /// published the tree (0: the root was never committed). The two belong
    /// together: the tree is what that commit published.
    pub fn get_root_versioned(&self, root: u32) -> Result<(Tree, u64)> {
        let (held, version) = self.core.with(|state| {
            let (address, version) = state.ws.root_held(root)?;
            Ok((self.core.db.adopt(address), version))
        })?;
        Ok((Tree::of(&self.core, held), version))
    }
    /// Syncs this session without publishing anything: everything it has
    /// written since its last sync (the trees of its detached editors
    /// included) becomes read-only and, as `sync` says, durable.
    ///
    /// NOT needed in the usual pattern, and not to be called there: a
    /// session that builds a tree and then stores it itself (a transaction
    /// on a root, `upsert_subtree`, `commit`) has it synced by that commit,
    /// which syncs everything the session wrote. This exists only for a tree
    /// that a DIFFERENT session is going to store and commit: that commit
    /// vouches for what its own session wrote, not for the builder's.
    pub fn sync(&self, sync: SyncMode) -> Result<()> {
        self.core.with(|state| state.ws.sync_session(sync))
    }
    /// A transaction on root `root` that is never committed: for work that
    /// is expected to be thrown away (a speculative run). It reads the root
    /// as committed now, with its own writes over it, takes no writer (any
    /// number run at once, beside the root's own transaction), and is ended
    /// by dropping it. See [`crate::TransientTransaction`].
    pub fn start_transient_transaction(
        &self,
        root: u32,
    ) -> Result<crate::TransientTransaction<Tree>> {
        Ok(crate::TransientTransaction::new(self.get_root(root)?))
    }
    /// C++ `create_temporary_tree()`: an empty tree in no root.
    pub fn create_temporary_tree(&self) -> Result<Tree> {
        if self.core.db.is_closed() {
            return Err(closed());
        }
        Ok(Tree::of(&self.core, self.core.db.adopt(NULL_PTR_ADDRESS)))
    }
    /// C++ `start_write_transaction(tree)`: an editor of a tree that is in no
    /// root. The tree given is not changed for anyone else who holds it; the
    /// editor's first write to a shared node copies it.
    pub fn start_write_transaction(&self, base: Tree) -> Result<WriteTransaction> {
        let root = base.root_for(&self.core)?;
        let slot = self.core.with(|state| {
            state.ws.retain_root(root)?; // the editor's own reference
            let tx = state.ws.edit_detached(root);
            Ok(state.keep(tx))
        })?;
        // `base` is dropped here: if it was the only holder, the editor is.
        drop(base);
        self.core.db.transaction_opened();
        Ok(WriteTransaction {
            session: self.core.clone(),
            slot: Some(slot),
        })
    }
    /// C++ `set_root(index, tree)`: publishes `tree` as root `index` in one
    /// step, without a flush (`sync_type::none`, the C++ default). Like a
    /// transaction on the root, it waits for the root's writer.
    pub fn set_root(&self, index: u32, tree: &Tree) -> Result<()> {
        self.set_root_synced(index, tree, SyncMode::None)
    }
    /// C++ `set_root(index, tree, sync)`.
    pub fn set_root_synced(&self, index: u32, tree: &Tree, sync: SyncMode) -> Result<()> {
        self.set_root_versioned(index, tree, sync).map(|_| ())
    }
    /// [`WriteSession::set_root_synced`], returning the commit's number (what
    /// `get_root_versioned` reports for the tree this published).
    pub fn set_root_versioned(&self, index: u32, tree: &Tree, sync: SyncMode) -> Result<u64> {
        let root = tree.root_for(&self.core)?;
        let version = wait_for_root(&self.core.db, index, true, || {
            self.core
                .with(|state| state.ws.try_publish_root(index, root, sync))
        })?;
        self.core.db.root_writer_ended();
        Ok(version)
    }
    /// C++ `adopt(shared_tree)`: a tree of this session from one of the
    /// database's (no copy: the same tree, read through this session).
    pub fn adopt(&self, shared: &SharedTree) -> Tree {
        adopt(&self.core, shared)
    }
    /// C++ `share(tree)`: the database's tree from a session's, to hand to
    /// another thread.
    pub fn share(&self, tree: Tree) -> SharedTree {
        tree.share()
    }
}

fn adopt(session: &Arc<SessionCore>, shared: &SharedTree) -> Tree {
    let root = match &shared.root {
        Some(root) => root.clone(),
        None => session.db.adopt(NULL_PTR_ADDRESS),
    };
    Tree::of(session, root)
}

impl KvWriteSession for WriteSession {
    type Error = Error;
    type Transaction = Transaction;
    type Tree = Tree;
    fn start_transaction(&self, root: u32) -> Result<Transaction> {
        WriteSession::start_transaction(self, root)
    }
    fn get_root(&self, root: u32) -> Result<Tree> {
        WriteSession::get_root(self, root)
    }
}

/// C++ `big_engine::read_session`: where cursors over committed roots come
/// from. One per reading thread; copies are handles on the same session. A
/// reader never waits for a writer's work: `get_root` takes the root as
/// committed at that moment.
#[derive(Clone)]
pub struct ReadSession {
    core: Arc<SessionCore>,
}

impl ReadSession {
    /// C++ `get_root(root)`: the committed tree of root `root`, held.
    pub fn get_root(&self, root: u32) -> Result<Tree> {
        Ok(self.get_root_versioned(root)?.0)
    }
    /// [`ReadSession::get_root`], with the number of the commit that
    /// published the tree (0: the root was never committed).
    pub fn get_root_versioned(&self, root: u32) -> Result<(Tree, u64)> {
        if let Some(db) = &self.core.reader_of {
            if self.core.db.is_closed() {
                return Err(closed());
            }
            let record = db.allocator().root_record(root)?;
            let address = db.allocator().get_root(root)?;
            return Ok((
                Tree::of(&self.core, self.core.db.adopt(address)),
                record.version,
            ));
        }
        let (held, version) = self.core.gate.with(&self.core.db, |state| {
            let (address, version) = state.ws.root_held(root)?;
            Ok((self.core.db.adopt(address), version))
        })?;
        Ok((Tree::of(&self.core, held), version))
    }
    /// C++ `create_cursor(root)`: a cursor over root `root` as committed now.
    pub fn create_cursor(&self, root: u32) -> Result<Cursor> {
        self.get_root(root)?.snapshot_cursor()
    }
    /// C++ `borrow_cursor(shared_tree)`: a cursor of this session over a tree
    /// of the database (what a reading thread does with a tree a writer
    /// shared).
    pub fn borrow_cursor(&self, tree: &SharedTree) -> Result<Cursor> {
        self.adopt(tree)?.snapshot_cursor()
    }
    /// A tree of this session from one of the database's: the same tree,
    /// read through this session (the reader's side of C++ `adopt`).
    pub fn adopt(&self, shared: &SharedTree) -> Result<Tree> {
        if let Some(root) = &shared.root {
            self.core.same_database(root)?;
        }
        if self.core.db.is_closed() {
            return Err(closed());
        }
        Ok(adopt(&self.core, shared))
    }
}

impl KvReadSession for ReadSession {
    type Error = Error;
    type Cursor = Cursor;
    fn create_cursor(&self, root: u32) -> Result<Cursor> {
        ReadSession::create_cursor(self, root)
    }
}

// ── editing: shared by the transaction, its root editors and the detached editor ──

/// One write of kind `op` (counted in the session's row; see [`Ops`]) to
/// which the caller gave `given` bytes of keys and values (counted in the
/// session's I/O counters, `sal::session_io`, when the write succeeded).
fn edit<R>(
    session: &SessionCore,
    slot: usize,
    op: Op,
    given: usize,
    f: impl for<'s, 'db> FnOnce(&mut sa::Transaction<'s, 'db>) -> Result<R>,
) -> Result<R> {
    session.with(|state| {
        let State { ws, txs, .. } = state;
        ws.count_operation(op, 1);
        let tx = txs
            .get_mut(slot)
            .and_then(Option::as_mut)
            .ok_or_else(ended)?;
        let done = ws.with_transaction(tx, f)?;
        ws.count_user_write(given as u64);
        Ok(done)
    })
}
fn edit_remove(session: &SessionCore, slot: usize, key: &[u8]) -> Result<i32> {
    Ok(
        if edit(session, slot, Op::TxnRemove, key.len(), |t| t.remove(key))? {
            0
        } else {
            -1
        },
    )
}
/// The working root of the transaction in `slot`, read under the session.
fn edit_read_point(
    session: &SessionCore,
    slot: usize,
    key: &[u8],
    callback: impl FnOnce(&[u8]),
) -> Result<PointRead> {
    // One entry of the session, as edit_read_range.
    session.with(|state| {
        state.ws.count_operation(Op::TxnGet, 1);
        let root = state
            .txs
            .get(slot)
            .and_then(Option::as_ref)
            .ok_or_else(ended)?
            .root_address();
        let mut handed = 0;
        let found = point_of(
            sa::Tree::at(state.ws.reader(), root),
            key,
            callback,
            &mut handed,
        );
        state.ws.count_user_read(handed);
        found
    })
}
fn working_root(session: &SessionCore, slot: usize) -> Result<PtrAddress> {
    session.with(|state| {
        Ok(state
            .txs
            .get(slot)
            .and_then(Option::as_ref)
            .ok_or_else(ended)?
            .root_address())
    })
}
fn edit_read_range(
    session: &SessionCore,
    slot: usize,
    key: &[u8],
    callback: impl FnOnce(&[u8]),
    offset: u64,
    length: u64,
) -> Result<bool> {
    // One entry of the session: the working root cannot be replaced between
    // finding it and reading it (the transaction's writes come through the
    // same session).
    session.with(|state| {
        state.ws.count_operation(Op::TxnGet, 1);
        let root = state
            .txs
            .get(slot)
            .and_then(Option::as_ref)
            .ok_or_else(ended)?
            .root_address();
        let tree = sa::Tree::at(state.ws.reader(), root);
        let value = if offset == 0 && length == READ_ALL {
            tree.get(key)?
        } else {
            tree.get_range(key, offset, length)?
        };
        Ok(match value {
            Some(bytes) => {
                state.ws.count_user_read(bytes.len() as u64);
                callback(&bytes);
                true
            }
            None => false,
        })
    })
}
fn edit_cursor(session: &Arc<SessionCore>, slot: usize) -> Result<Cursor> {
    let held = session.with(|state| {
        let root = state
            .txs
            .get(slot)
            .and_then(Option::as_ref)
            .ok_or_else(ended)?
            .root_address();
        state.ws.retain_root(root)?;
        Ok(session.db.adopt(root))
    })?;
    Tree::of(session, held).snapshot_cursor()
}
fn edit_subtree(session: &SessionCore, slot: usize, key: &[u8], tree: &Tree) -> Result<()> {
    let sub = tree.root_for(session)?;
    session.with(|state| {
        let State { ws, txs, .. } = state;
        ws.count_operation(Op::TxnUpsert, 1);
        let tx = txs
            .get_mut(slot)
            .and_then(Option::as_mut)
            .ok_or_else(ended)?;
        ws.upsert_subtree(tx, key, sub)?;
        ws.count_user_write(key.len() as u64);
        Ok(())
    })
}
fn edit_set_root(session: &Arc<SessionCore>, slot: usize, tree: Tree) -> Result<Tree> {
    let new = tree.root_for(session)?;
    let displaced = session.with(|state| {
        let State { ws, txs, .. } = state;
        let tx = txs
            .get_mut(slot)
            .and_then(Option::as_mut)
            .ok_or_else(ended)?;
        ws.retain_root(new)?; // the transaction's reference to its new tree
        match ws.exchange_root(tx, new) {
            Ok(old) => Ok(session.db.adopt(old)),
            Err(e) => {
                let _ = ws.release_root(new);
                Err(e)
            }
        }
    })?;
    Ok(Tree::of(session, displaced))
}

// ── the engine's own transaction ───────────────────────────────────────────────

/// C++ `big_engine::frame`: a savepoint of a [`Transaction`]
/// ([`Transaction::sub_transaction`]). It is the transaction for as long as
/// it lives (every method of the transaction is called through it), and ends
/// with [`Frame::commit`] or [`Frame::abort`]; dropped, it aborts.
pub struct Frame<'t> {
    tx: &'t mut Transaction,
    saved: Option<SavedHandle>,
}
impl Frame<'_> {
    /// Keeps what was written since the frame was made in the transaction.
    /// Nothing is published: the transaction's own commit does that.
    pub fn commit(mut self) -> Result<()> {
        match self.saved.take() {
            Some(saved) => self.tx.end_frame(saved, true),
            None => Ok(()),
        }
    }
    /// Gives up what was written since the frame was made: the transaction's
    /// working tree is as it was then.
    pub fn abort(mut self) -> Result<()> {
        match self.saved.take() {
            Some(saved) => self.tx.end_frame(saved, false),
            None => Ok(()),
        }
    }
}
impl std::ops::Deref for Frame<'_> {
    type Target = Transaction;
    fn deref(&self) -> &Transaction {
        self.tx
    }
}
impl std::ops::DerefMut for Frame<'_> {
    fn deref_mut(&mut self) -> &mut Transaction {
        self.tx
    }
}
impl Drop for Frame<'_> {
    fn drop(&mut self) {
        if let Some(saved) = self.saved.take() {
            let _ = self.tx.end_frame(saved, false);
        }
    }
}

struct HeldRoot {
    index: u32,
    slot: usize,
    /// The subtrees open under this root (C++ `tree_handle::_children`).
    children: Vec<Child>,
}
/// A subtree open for editing (C++ `tree_handle::open_child`): the key it is
/// stored under in its parent, the editor of its own working tree (a detached
/// transaction in the session's `slot`), and the subtrees open under it. What
/// is written through it goes to its own working tree; the parent's record is
/// written when the transaction commits, deepest first.
struct Child {
    key: Vec<u8>,
    slot: usize,
    children: Vec<Child>,
}
/// What a savepoint keeps of a handle (C++ `tree_handle::savepoint`): its
/// working tree and, for every subtree open at that moment, its key and the
/// same again.
struct SavedHandle {
    /// The slot of the savepoint in the session's state.
    working: usize,
    children: Vec<(Vec<u8>, SavedHandle)>,
}

/// The children of the handle at `path` under a root's own children.
fn children_at<'c>(mut children: &'c mut Vec<Child>, path: &[usize]) -> Result<&'c mut Vec<Child>> {
    for &i in path {
        children = &mut children.get_mut(i).ok_or_else(ended)?.children;
    }
    Ok(children)
}
fn child_slots(children: &[Child], out: &mut Vec<usize>) {
    for c in children {
        out.push(c.slot);
        child_slots(&c.children, out);
    }
}
/// Gives up the editors of `children` and of everything open under them.
fn close_children(session: &SessionCore, children: Vec<Child>) -> Result<()> {
    let mut slots = Vec::new();
    child_slots(&children, &mut slots);
    if slots.is_empty() {
        return Ok(());
    }
    if session.gate.entered_by_caller() {
        for slot in slots {
            session.abandon(slot);
        }
        return Ok(());
    }
    session.with(|state| {
        let mut first = Ok(());
        for slot in slots {
            if let Some(tx) = state.txs.get_mut(slot).and_then(Option::take) {
                let done = state.ws.abort_detached(tx);
                if first.is_ok() {
                    first = done;
                }
            }
        }
        first
    })
}
/// C++ `tree_handle::flush`: writes every open subtree back into its parent's
/// working tree, deepest first. A subtree is taken off the list only when its
/// record is written, so that an error leaves the rest to be given up with
/// the transaction.
fn flush_children(session: &SessionCore, parent: usize, children: &mut Vec<Child>) -> Result<()> {
    while let Some(mut child) = children.pop() {
        let done = flush_children(session, child.slot, &mut child.children).and_then(|()| {
            session.with(|state| {
                let State { ws, txs, .. } = state;
                if txs
                    .get(child.slot)
                    .and_then(Option::as_ref)
                    .ok_or_else(ended)?
                    .must_abort()
                {
                    return Err(must_abort());
                }
                let editor = txs
                    .get_mut(child.slot)
                    .and_then(Option::take)
                    .ok_or_else(ended)?;
                let root = ws.into_root(editor); // the editor's reference, now ours
                let stored = match txs.get_mut(parent).and_then(Option::as_mut) {
                    // (the record takes a reference of its own)
                    Some(tx) => ws.upsert_subtree(tx, &child.key, root),
                    None => Err(ended()),
                };
                if stored.is_ok() {
                    // the key the caller opened the subtree under, written now
                    ws.count_user_write(child.key.len() as u64);
                }
                let released = ws.release_root(root);
                stored.and(released)
            })
        });
        if let Err(e) = done {
            // (its editor may be gone already; closing looks for what is left)
            children.push(child);
            return Err(e);
        }
    }
    Ok(())
}
fn save_handle(state: &mut State<'_>, slot: usize, children: &[Child]) -> Result<SavedHandle> {
    let working = {
        let State { ws, txs, .. } = state;
        let tx = txs.get(slot).and_then(Option::as_ref).ok_or_else(ended)?;
        let savepoint = ws.save_detached(tx)?;
        state.keep_saved(savepoint)
    };
    let mut saved = SavedHandle {
        working,
        children: Vec::with_capacity(children.len()),
    };
    for c in children {
        match save_handle(state, c.slot, &c.children) {
            Ok(s) => saved.children.push((c.key.clone(), s)),
            Err(e) => {
                let _ = release_saved(state, saved);
                return Err(e);
            }
        }
    }
    Ok(saved)
}
fn release_saved(state: &mut State<'_>, saved: SavedHandle) -> Result<()> {
    let mut first = match state.take_saved(saved.working) {
        Some(savepoint) => state.ws.release_savepoint(savepoint),
        None => Ok(()), // (the session ended: it gave every savepoint up)
    };
    for (_, child) in saved.children {
        let done = release_saved(state, child);
        if first.is_ok() {
            first = done;
        }
    }
    first
}
/// C++ `tree_handle::restore`: the handle in `slot` is as it was at the
/// savepoint: its working tree, the same subtrees open (found by key: one
/// that `set_root` closed since is opened again on the tree it had), each as
/// it was, and none of those opened since. Goes on past an error and returns
/// the first.
fn restore_handle(
    state: &mut State<'_>,
    slot: usize,
    children: &mut Vec<Child>,
    saved: SavedHandle,
) -> Result<()> {
    let mut first = match state.take_saved(saved.working) {
        Some(savepoint) => {
            let State { ws, txs, .. } = state;
            match txs.get_mut(slot).and_then(Option::as_mut) {
                Some(tx) => ws.rollback_detached(tx, savepoint),
                None => ws.release_savepoint(savepoint).and(Err(ended())),
            }
        }
        None => Err(ended()),
    };
    let mut now = std::mem::take(children);
    for (key, saved_child) in saved.children {
        let mut child = match now.iter().position(|c| c.key == key) {
            Some(at) => now.remove(at),
            None => {
                // closed since: an editor on nothing, which the restore below
                // gives the tree the subtree had (and its own subtrees)
                let editor = state.ws.edit_detached(NULL_PTR_ADDRESS);
                Child {
                    key,
                    slot: state.keep(editor),
                    children: Vec::new(),
                }
            }
        };
        let done = restore_handle(state, child.slot, &mut child.children, saved_child);
        if first.is_ok() {
            first = done;
        }
        children.push(child);
    }
    // what is left was opened since the savepoint
    let mut slots = Vec::new();
    child_slots(&now, &mut slots);
    for slot in slots {
        if let Some(tx) = state.txs.get_mut(slot).and_then(Option::take) {
            let done = state.ws.abort_detached(tx);
            if first.is_ok() {
                first = done;
            }
        }
    }
    first
}

/// C++ `big_engine::transaction`: the one writer of a root, from
/// `start_transaction` to `commit` or `abort`. It changes a private copy of
/// the tree as it goes and publishes it on commit. Dropping it aborts.
///
/// Reads see the transaction's own writes. A write that needs storage the
/// store cannot take fails with [`Error::StorageFull`] before it has changed
/// anything; a write that fails after it had begun leaves a transaction that
/// can only be aborted ([`Transaction::must_abort`]).
///
/// A transaction stays on the thread that started it (it is not `Send`), as
/// the C++ one does, which holds a `std::mutex`: see "The rule about waiting"
/// in the module documentation.
pub struct Transaction {
    session: Arc<SessionCore>,
    /// The roots held: the primary first, then those opened with `open_root`.
    /// Emptied when the transaction ends.
    roots: Vec<HeldRoot>,
    /// Not `Send`: the root's write lock remembers the thread that took it.
    _thread: PhantomData<MutexGuard<'static, ()>>,
}

impl Transaction {
    fn new(session: &Arc<SessionCore>, index: u32, slot: usize) -> Transaction {
        session.db.transaction_opened();
        Transaction {
            session: session.clone(),
            roots: vec![HeldRoot {
                index,
                slot,
                children: Vec::new(),
            }],
            _thread: PhantomData,
        }
    }
    fn primary_slot(&self) -> Result<usize> {
        self.roots.first().map(|r| r.slot).ok_or_else(ended)
    }
    /// The root this transaction was started on.
    pub fn root_index(&self) -> u32 {
        self.roots.first().map_or(0, |r| r.index)
    }
    /// Whether a write failed after it had begun: the working tree may be half
    /// changed, `commit` is refused and the transaction can only be aborted.
    pub fn must_abort(&self) -> bool {
        let mut slots: Vec<usize> = self.roots.iter().map(|r| r.slot).collect();
        for root in &self.roots {
            child_slots(&root.children, &mut slots);
        }
        self.session
            .with(|state| {
                Ok(slots.iter().any(|&slot| {
                    state
                        .txs
                        .get(slot)
                        .and_then(Option::as_ref)
                        .is_some_and(|tx| tx.must_abort())
                }))
            })
            .unwrap_or(false)
    }

    /// C++ `upsert(key, value)`. Keys are at most 1,024 bytes; values below
    /// 4 GiB.
    pub fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        edit(
            &self.session,
            self.primary_slot()?,
            Op::TxnUpsert,
            key.len() + value.len(),
            |t| t.upsert(key, value),
        )
    }
    /// C++ `remove(key)`: 0 if the key was there, -1 if not (a key over 1,024
    /// bytes is never there).
    pub fn remove(&mut self, key: &[u8]) -> Result<i32> {
        edit_remove(&self.session, self.primary_slot()?, key)
    }
    /// C++ `remove_range_counted(lower, upper)`: removes every key in
    /// `[lower, upper)` and returns how many.
    pub fn remove_range_counted(&mut self, lower: &[u8], upper: &[u8]) -> Result<u64> {
        edit(
            &self.session,
            self.primary_slot()?,
            Op::TxnRemoveRangeCounted,
            lower.len() + upper.len(),
            |t| t.remove_range_counted(lower, upper),
        )
    }
    /// C++ `upsert_subtree(key, tree)`: stores a share of `tree` under `key`
    /// as a nested tree.
    pub fn upsert_subtree(&mut self, key: &[u8], tree: &Tree) -> Result<()> {
        edit_subtree(&self.session, self.primary_slot()?, key, tree)
    }
    /// C++ `upsert_typed(key, type_number, token)`: stores a typed value. The
    /// bytes are kept as they are; the type's retain and release hooks do not
    /// exist in this port.
    pub fn upsert_typed(&mut self, key: &[u8], typenum: u16, token: &[u8]) -> Result<()> {
        edit(
            &self.session,
            self.primary_slot()?,
            Op::TxnUpsert,
            key.len() + token.len(),
            |t| t.upsert_typed(key, typenum, token),
        )
    }

    /// C++ `get(key, callback, offset, length)`.
    pub fn get_range_with(
        &self,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool> {
        edit_read_range(
            &self.session,
            self.primary_slot()?,
            key,
            callback,
            offset,
            length,
        )
    }
    /// C++ `get(key, callback)`.
    pub fn get_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<bool> {
        self.get_range_with(key, callback, 0, READ_ALL)
    }
    /// C++ `get<std::string>(key)`, uncommitted writes included.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.get_range(key, 0, READ_ALL)
    }
    /// C++ `get<std::string>(key, offset, length)`.
    pub fn get_range(&self, key: &[u8], offset: u64, length: u64) -> Result<Option<Vec<u8>>> {
        let mut result = None;
        self.get_range_with(key, |v| result = Some(v.to_vec()), offset, length)?;
        Ok(result)
    }
    /// C++ `get_point(key, callback)`: the point read with three outcomes,
    /// uncommitted writes included (see [`Tree::get_point_with`]). Counted as
    /// `get_with` is.
    pub fn get_point_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<PointRead> {
        edit_read_point(&self.session, self.primary_slot()?, key, callback)
    }
    /// [`Self::get_point_with`] into the caller's buffer: on
    /// [`PointRead::Found`] `out` is cleared and holds the value (one copy,
    /// and no allocation when its capacity is enough); otherwise `out` is
    /// left as it was.
    pub fn get_point_into(&self, key: &[u8], out: &mut Vec<u8>) -> Result<PointRead> {
        self.get_point_with(key, |v| {
            out.clear();
            out.extend_from_slice(v);
        })
    }
    /// C++ `get_any(key)`.
    pub fn get_any(&self, key: &[u8]) -> Result<Option<AnyValue>> {
        // (no write of this transaction can come between the two steps: a
        // write takes the transaction mutably)
        let root = working_root(&self.session, self.primary_slot()?)?;
        read_any(&self.session, Op::TxnGet, root, key)
    }
    /// C++ `snapshot_cursor()`: a cursor on the root as this transaction has
    /// changed it so far; a snapshot, like any cursor.
    pub fn snapshot_cursor(&self) -> Result<Cursor> {
        edit_cursor(&self.session, self.primary_slot()?)
    }

    /// C++ `primary()`: the editor of the root the transaction was started on.
    pub fn primary(&mut self) -> RootEditor<'_> {
        RootEditor { tx: self, at: 0 }
    }
    /// C++ `open_root(index)`: the editor of another root, held by this
    /// transaction until it ends. Asking again for a root the transaction
    /// holds gives its editor. Waits for the root's writer as
    /// `start_transaction` does; open additional roots in ascending index
    /// order, so that two transactions cannot wait for each other.
    pub fn open_root(&mut self, index: u32) -> Result<RootEditor<'_>> {
        self.open_root_impl(index, true)
    }
    /// [`Transaction::open_root`] without the wait.
    pub fn try_open_root(&mut self, index: u32) -> Result<RootEditor<'_>> {
        self.open_root_impl(index, false)
    }
    fn open_root_impl(&mut self, index: u32, wait: bool) -> Result<RootEditor<'_>> {
        if self.roots.is_empty() {
            return Err(ended());
        }
        let at = match self.roots.iter().position(|r| r.index == index) {
            Some(at) => at,
            None => {
                let session = &self.session;
                let slot = wait_for_root(&session.db, index, wait, || {
                    session.with(|state| {
                        Ok(state.ws.try_begin_detached(index)?.map(|tx| state.keep(tx)))
                    })
                })?;
                self.roots.push(HeldRoot {
                    index,
                    slot,
                    children: Vec::new(),
                });
                self.roots.len() - 1
            }
        };
        Ok(RootEditor { tx: self, at })
    }

    /// C++ `commit()`: publishes the working tree as the root, synced as the
    /// database's `sync_mode` says. With further roots open, they are
    /// published one after another in ascending index order; that is not
    /// atomic across roots (`docs/api/reference.md`).
    pub fn commit(self) -> Result<()> {
        self.commit_versioned().map(|_| ())
    }
    /// [`Transaction::commit`], returning the number of the commit that
    /// published the root the transaction was started on: what
    /// `get_root_versioned` reports for the tree it published.
    pub fn commit_versioned(self) -> Result<u64> {
        self.commit_impl(None)
    }
    /// [`Transaction::commit`] with the sync of this one commit given by the
    /// caller in place of the database's `sync_mode`. `SyncMode::None`
    /// publishes with no flush: the commit is visible at once and is as
    /// durable as an unflushed write is (it survives the death of the
    /// process, not a power loss). A later commit that flushes does NOT make
    /// it durable: a sync flushes what that sync closes, in its own segment,
    /// and the roots file as it is then (C++ `sal/config.hpp`: "durability is
    /// that of the level each commit was made with"). With further roots open,
    /// each is published with the same `sync`.
    pub fn commit_synced(self, sync: SyncMode) -> Result<()> {
        self.commit_impl(Some(sync)).map(|_| ())
    }
    /// [`Transaction::commit_synced`], returning the commit's number.
    pub fn commit_versioned_synced(self, sync: SyncMode) -> Result<u64> {
        self.commit_impl(Some(sync))
    }
    /// [`Transaction::commit`], handing back the tree it published: the
    /// read-only view of the root as of this commit, which is what the
    /// transaction is once it has committed. The tree is taken from the
    /// transaction, with its own reference, before the root's writer is given
    /// up: no other commit can come between this one and the tree returned
    /// (`get_root` after a commit can be given a later writer's tree). It is
    /// what to store under a key of another root as this commit's snapshot
    /// (`upsert_subtree`).
    pub fn commit_tree(self) -> Result<Tree> {
        self.commit_tree_impl(None)
    }
    /// [`Transaction::commit_tree`] with the sync of this commit given by the
    /// caller ([`Transaction::commit_synced`]).
    pub fn commit_tree_synced(self, sync: SyncMode) -> Result<Tree> {
        self.commit_tree_impl(Some(sync))
    }
    fn commit_tree_impl(self, sync: Option<SyncMode>) -> Result<Tree> {
        let slot = self.primary_slot()?;
        let session = self.session.clone();
        // (open subtrees are written back first: the tree handed back is the
        // one published; an error here aborts, as dropping `self` does)
        let mut this = self;
        this.flush_subtrees()?;
        let self_ = this;
        // the view's own reference, taken while the transaction still holds
        // the root's writer
        let root = session.with(|state| {
            let State { ws, txs, .. } = state;
            let tx = txs.get(slot).and_then(Option::as_ref).ok_or_else(ended)?;
            let root = tx.working_root();
            ws.retain_root(root)?;
            Ok(root)
        })?;
        match self_.commit_impl(sync) {
            Ok(_) => Ok(Tree::of(&session, session.db.adopt(root))),
            Err(e) => {
                let _ = session.with(|state| state.ws.release_root(root));
                Err(e)
            }
        }
    }
    fn commit_impl(mut self, sync: Option<SyncMode>) -> Result<u64> {
        if self.roots.is_empty() {
            return Err(ended());
        }
        if self.must_abort() {
            // (dropping `self` aborts)
            return Err(must_abort());
        }
        // C++ commit(): every open subtree is written back, deepest first.
        // An error (the store is full) leaves the transaction aborted.
        self.flush_subtrees()?;
        let primary = self.roots[0].index;
        let mut roots = std::mem::take(&mut self.roots);
        self.session.db.transaction_closed();
        roots.sort_by_key(|r| r.index);
        let mut first: Result<()> = Ok(());
        let mut version = 0;
        for root in roots {
            let publish = first.is_ok();
            let done = self.session.with(|state| {
                let tx = state
                    .txs
                    .get_mut(root.slot)
                    .and_then(Option::take)
                    .ok_or_else(ended)?;
                if publish {
                    match sync {
                        Some(sync) => state.ws.commit_detached_synced(tx, sync),
                        None => state.ws.commit_detached(tx),
                    }
                } else {
                    // a root after one that failed is not published
                    state.ws.abort_detached(tx).map(|()| 0)
                }
            });
            match done {
                Ok(v) if root.index == primary => version = v,
                Ok(_) => {}
                Err(e) => {
                    if matches!(e, Error::InvalidArgument(_)) {
                        // the session was in use (a commit from inside a read's
                        // callback) or is closed: the working tree is given up
                        // by the session's next call, if at all
                        self.session.abandon(root.slot);
                    }
                    if first.is_ok() {
                        first = Err(e);
                    }
                }
            }
        }
        self.session.db.root_writer_ended();
        first.map(|()| version)
    }
    /// C++ `sub_transaction()`: a savepoint over the root the transaction was
    /// started on. What is written through the frame is written in the
    /// transaction; [`Frame::commit`] keeps it there, [`Frame::abort`] (or
    /// dropping the frame) puts the working tree back as it was when the
    /// frame was made. Frames nest: a frame makes frames, to any depth, and
    /// each costs one reference to the working tree, no copy.
    ///
    /// A write that fails inside a frame after it had begun no longer condemns
    /// the transaction once the frame is aborted (what it left half changed is
    /// what the abort gives up). Roots opened with `open_root` are not
    /// covered, as in C++.
    pub fn sub_transaction(&mut self) -> Result<Frame<'_>> {
        let root = self.roots.first().ok_or_else(ended)?;
        let saved = self
            .session
            .with(|state| save_handle(state, root.slot, &root.children))?;
        Ok(Frame {
            tx: self,
            saved: Some(saved),
        })
    }
    fn end_frame(&mut self, saved: SavedHandle, keep: bool) -> Result<()> {
        let session = self.session.clone();
        match self.roots.first_mut() {
            Some(root) if !keep => {
                session.with(|state| restore_handle(state, root.slot, &mut root.children, saved))
            }
            // kept, or the transaction has ended (its trees are gone with it)
            _ => session.with(|state| release_saved(state, saved)),
        }
    }

    // ── subtrees open for editing ───────────────────────────────────────────

    /// C++ `open_subtree(key)`: an editor of the tree stored under `key` of
    /// the root this transaction was started on, in place. What is written
    /// through it is part of the transaction: the record under `key` is
    /// written when the transaction commits (deepest subtree first) and is
    /// given up when it aborts. Asking again for the same key gives the same
    /// editor. A key that holds no tree (absent, or a value) gives an editor
    /// of an empty tree, which replaces what the key held at commit.
    ///
    /// Reads through the transaction itself see the subtree as it was when
    /// it was opened; the subtree's own writes are read through its editor.
    pub fn open_subtree(&mut self, key: &[u8]) -> Result<SubtreeEditor<'_>> {
        let at = self.open_child(0, &[], key, false)?;
        Ok(SubtreeEditor {
            tx: self,
            root: 0,
            path: vec![at],
        })
    }
    /// C++ `create_subtree(key)`: an editor of a new, empty tree to be stored
    /// under `key` (or the editor already open for that key).
    pub fn create_subtree(&mut self, key: &[u8]) -> Result<SubtreeEditor<'_>> {
        let at = self.open_child(0, &[], key, true)?;
        Ok(SubtreeEditor {
            tx: self,
            root: 0,
            path: vec![at],
        })
    }
    /// The slot of the handle at `path` under root `root` (the root's own
    /// transaction for an empty path).
    fn handle_slot(&self, root: usize, path: &[usize]) -> Result<usize> {
        let held = self.roots.get(root).ok_or_else(ended)?;
        let mut slot = held.slot;
        let mut children = &held.children;
        for &i in path {
            let child = children.get(i).ok_or_else(ended)?;
            slot = child.slot;
            children = &child.children;
        }
        Ok(slot)
    }
    /// Opens (or finds) the subtree under `key` of the handle at `path`;
    /// returns its place among that handle's children.
    fn open_child(
        &mut self,
        root: usize,
        path: &[usize],
        key: &[u8],
        create: bool,
    ) -> Result<usize> {
        let parent = self.handle_slot(root, path)?;
        {
            let held = self.roots.get_mut(root).ok_or_else(ended)?;
            let children = children_at(&mut held.children, path)?;
            if let Some(at) = children.iter().position(|c| c.key == key) {
                return Ok(at);
            }
        }
        let session = self.session.clone();
        // the tree the key holds now in the parent's working tree, if any
        let base = if create {
            NULL_PTR_ADDRESS
        } else {
            let working = session.with(|state| {
                let tx = state
                    .txs
                    .get(parent)
                    .and_then(Option::as_ref)
                    .ok_or_else(ended)?;
                if tx.must_abort() {
                    return Err(must_abort());
                }
                Ok(tx.working_root())
            })?;
            session
                .read(&mut Ops::of(Op::TxnGet), |reader| {
                    Ok(sa::Tree::at(reader, working)
                        .get_subtree(key)?
                        .map(|tree| tree.root_address()))
                })?
                .unwrap_or(NULL_PTR_ADDRESS)
        };
        let slot = session.with(|state| {
            state.ws.retain_root(base)?; // the editor's reference
            let editor = state.ws.edit_detached(base);
            Ok(state.keep(editor))
        })?;
        let held = self.roots.get_mut(root).ok_or_else(ended)?;
        let children = children_at(&mut held.children, path)?;
        children.push(Child {
            key: key.to_vec(),
            slot,
            children: Vec::new(),
        });
        Ok(children.len() - 1)
    }
    /// The subtrees open under the handle at `path` are closed and what was
    /// written through them given up (`set_root` on that handle: they
    /// belonged to the tree it replaced).
    fn close_children_of(&mut self, root: usize, path: &[usize]) -> Result<()> {
        let session = self.session.clone();
        let held = self.roots.get_mut(root).ok_or_else(ended)?;
        let children = std::mem::take(children_at(&mut held.children, path)?);
        close_children(&session, children)
    }
    /// Writes every open subtree back, under every root held.
    fn flush_subtrees(&mut self) -> Result<()> {
        let session = self.session.clone();
        for root in &mut self.roots {
            flush_children(&session, root.slot, &mut root.children)?;
        }
        Ok(())
    }
    /// C++ `abort()`: gives the working trees up; the roots are as they were.
    pub fn abort(mut self) -> Result<()> {
        self.abort_impl()
    }
    fn abort_impl(&mut self) -> Result<()> {
        if self.roots.is_empty() {
            return Ok(());
        }
        self.session.db.transaction_closed();
        let mut first: Result<()> = Ok(());
        for mut root in std::mem::take(&mut self.roots) {
            let closed = close_children(&self.session, std::mem::take(&mut root.children));
            if first.is_ok() && !matches!(&closed, Err(e) if is_closed(e)) {
                first = closed;
            }
            if self.session.gate.entered_by_caller() {
                // dropped inside a callback of its own session: later
                self.session.abandon(root.slot);
                continue;
            }
            let done = self.session.with(|state| {
                match state.txs.get_mut(root.slot).and_then(Option::take) {
                    Some(tx) => state.ws.abort_detached(tx),
                    None => Ok(()),
                }
            });
            if first.is_ok() && !matches!(&done, Err(e) if is_closed(e)) {
                first = done;
            }
        }
        self.session.db.root_writer_ended();
        first
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        if !self.roots.is_empty() {
            let _ = self.abort_impl();
        }
    }
}

impl KvWriter for Transaction {
    type Error = Error;
    fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        Transaction::upsert(self, key, value)
    }
    fn remove(&mut self, key: &[u8]) -> Result<i32> {
        Transaction::remove(self, key)
    }
}
impl KvTransaction for Transaction {
    fn commit(self) -> Result<()> {
        Transaction::commit(self)
    }
    fn get_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<bool> {
        Transaction::get_with(self, key, callback)
    }
}
impl AbortableTransaction for Transaction {
    fn abort(self) -> Result<()> {
        Transaction::abort(self)
    }
}
impl EngineTransaction for Transaction {
    type Cursor = Cursor;
    fn snapshot_cursor(&self) -> Result<Cursor> {
        Transaction::snapshot_cursor(self)
    }
    fn remove_range_counted(&mut self, lower: &[u8], upper: &[u8]) -> Result<u64> {
        Transaction::remove_range_counted(self, lower, upper)
    }
}
impl RangeReader for Transaction {
    type Error = Error;
    fn get_range_with(
        &self,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool> {
        Transaction::get_range_with(self, key, callback, offset, length)
    }
}
impl MultiRootTransaction for Transaction {
    type Tree = Tree;
    type Handle<'a> = RootEditor<'a>;
    fn primary(&mut self) -> RootEditor<'_> {
        Transaction::primary(self)
    }
    fn open_root(&mut self, index: u32) -> Result<RootEditor<'_>> {
        Transaction::open_root(self, index)
    }
}

/// C++ `tree_handle`: the editor of one of a transaction's roots
/// ([`Transaction::primary`], [`Transaction::open_root`]). Its changes are
/// published when the transaction commits.
pub struct RootEditor<'a> {
    tx: &'a mut Transaction,
    at: usize,
}

impl RootEditor<'_> {
    fn slot(&self) -> Result<usize> {
        self.tx.roots.get(self.at).map(|r| r.slot).ok_or_else(ended)
    }
    pub fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        edit(
            &self.tx.session,
            self.slot()?,
            Op::TxnUpsert,
            key.len() + value.len(),
            |t| t.upsert(key, value),
        )
    }
    /// 0 if the key was there, -1 if not.
    pub fn remove(&mut self, key: &[u8]) -> Result<i32> {
        edit_remove(&self.tx.session, self.slot()?, key)
    }
    pub fn remove_range_counted(&mut self, lower: &[u8], upper: &[u8]) -> Result<u64> {
        edit(
            &self.tx.session,
            self.slot()?,
            Op::TxnRemoveRangeCounted,
            lower.len() + upper.len(),
            |t| t.remove_range_counted(lower, upper),
        )
    }
    pub fn upsert_subtree(&mut self, key: &[u8], tree: &Tree) -> Result<()> {
        edit_subtree(&self.tx.session, self.slot()?, key, tree)
    }
    /// C++ `set_root(tree)`: the exchange. The root's working tree becomes
    /// `tree` (`Tree::default()`: empty) and what it was is returned, held.
    ///
    /// Subtrees open under this root are closed: they belonged to the tree
    /// replaced, and what was written through them is given up.
    pub fn set_root(&mut self, tree: Tree) -> Result<Tree> {
        let displaced = edit_set_root(&self.tx.session, self.slot()?, tree)?;
        self.tx.close_children_of(self.at, &[])?;
        Ok(displaced)
    }
    /// [`Transaction::open_subtree`] for this root.
    pub fn open_subtree(&mut self, key: &[u8]) -> Result<SubtreeEditor<'_>> {
        let at = self.tx.open_child(self.at, &[], key, false)?;
        Ok(SubtreeEditor {
            tx: self.tx,
            root: self.at,
            path: vec![at],
        })
    }
    /// [`Transaction::create_subtree`] for this root.
    pub fn create_subtree(&mut self, key: &[u8]) -> Result<SubtreeEditor<'_>> {
        let at = self.tx.open_child(self.at, &[], key, true)?;
        Ok(SubtreeEditor {
            tx: self.tx,
            root: self.at,
            path: vec![at],
        })
    }
    pub fn get_range_with(
        &self,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool> {
        edit_read_range(
            &self.tx.session,
            self.slot()?,
            key,
            callback,
            offset,
            length,
        )
    }
    pub fn get_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<bool> {
        self.get_range_with(key, callback, 0, READ_ALL)
    }
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.get_range(key, 0, READ_ALL)
    }
    pub fn get_range(&self, key: &[u8], offset: u64, length: u64) -> Result<Option<Vec<u8>>> {
        let mut result = None;
        self.get_range_with(key, |v| result = Some(v.to_vec()), offset, length)?;
        Ok(result)
    }
    /// C++ `get_point(key, callback)` (see [`Tree::get_point_with`]).
    pub fn get_point_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<PointRead> {
        edit_read_point(&self.tx.session, self.slot()?, key, callback)
    }
    /// [`Self::get_point_with`] into the caller's buffer: on
    /// [`PointRead::Found`] `out` is cleared and holds the value (one copy,
    /// and no allocation when its capacity is enough); otherwise `out` is
    /// left as it was.
    pub fn get_point_into(&self, key: &[u8], out: &mut Vec<u8>) -> Result<PointRead> {
        self.get_point_with(key, |v| {
            out.clear();
            out.extend_from_slice(v);
        })
    }
    /// A cursor on this root as the transaction has changed it so far.
    pub fn snapshot_cursor(&self) -> Result<Cursor> {
        edit_cursor(&self.tx.session, self.slot()?)
    }
}

/// C++ `tree_handle` of an open subtree ([`Transaction::open_subtree`]): the
/// editor of a tree stored under a key of a transaction's root, or of another
/// open subtree. It borrows the transaction; ask for it again by its key to
/// go on (the same editor is found). Its reads see what was written through
/// it.
pub struct SubtreeEditor<'a> {
    tx: &'a mut Transaction,
    root: usize,
    path: Vec<usize>,
}

impl SubtreeEditor<'_> {
    fn slot(&self) -> Result<usize> {
        self.tx.handle_slot(self.root, &self.path)
    }
    pub fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        edit(
            &self.tx.session,
            self.slot()?,
            Op::TxnUpsert,
            key.len() + value.len(),
            |t| t.upsert(key, value),
        )
    }
    /// 0 if the key was there, -1 if not.
    pub fn remove(&mut self, key: &[u8]) -> Result<i32> {
        edit_remove(&self.tx.session, self.slot()?, key)
    }
    pub fn remove_range_counted(&mut self, lower: &[u8], upper: &[u8]) -> Result<u64> {
        edit(
            &self.tx.session,
            self.slot()?,
            Op::TxnRemoveRangeCounted,
            lower.len() + upper.len(),
            |t| t.remove_range_counted(lower, upper),
        )
    }
    pub fn upsert_subtree(&mut self, key: &[u8], tree: &Tree) -> Result<()> {
        edit_subtree(&self.tx.session, self.slot()?, key, tree)
    }
    /// C++ `set_root(tree)` on a subtree's handle: its working tree becomes
    /// `tree` and what it was is returned, held. Subtrees open under it are
    /// closed.
    pub fn set_root(&mut self, tree: Tree) -> Result<Tree> {
        let displaced = edit_set_root(&self.tx.session, self.slot()?, tree)?;
        self.tx.close_children_of(self.root, &self.path)?;
        Ok(displaced)
    }
    /// An editor of the tree stored under `key` of this subtree
    /// ([`Transaction::open_subtree`], one level down).
    pub fn open_subtree(&mut self, key: &[u8]) -> Result<SubtreeEditor<'_>> {
        let at = self.tx.open_child(self.root, &self.path, key, false)?;
        let mut path = self.path.clone();
        path.push(at);
        Ok(SubtreeEditor {
            tx: self.tx,
            root: self.root,
            path,
        })
    }
    /// [`Transaction::create_subtree`], one level down.
    pub fn create_subtree(&mut self, key: &[u8]) -> Result<SubtreeEditor<'_>> {
        let at = self.tx.open_child(self.root, &self.path, key, true)?;
        let mut path = self.path.clone();
        path.push(at);
        Ok(SubtreeEditor {
            tx: self.tx,
            root: self.root,
            path,
        })
    }
    pub fn get_range_with(
        &self,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool> {
        edit_read_range(
            &self.tx.session,
            self.slot()?,
            key,
            callback,
            offset,
            length,
        )
    }
    pub fn get_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<bool> {
        self.get_range_with(key, callback, 0, READ_ALL)
    }
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut result = None;
        self.get_range_with(key, |v| result = Some(v.to_vec()), 0, READ_ALL)?;
        Ok(result)
    }
    /// C++ `get_point(key, callback)` (see [`Tree::get_point_with`]).
    pub fn get_point_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<PointRead> {
        edit_read_point(&self.tx.session, self.slot()?, key, callback)
    }
    pub fn get_point_into(&self, key: &[u8], out: &mut Vec<u8>) -> Result<PointRead> {
        self.get_point_with(key, |v| {
            out.clear();
            out.extend_from_slice(v);
        })
    }
    /// A cursor on this subtree as the transaction has changed it so far.
    pub fn snapshot_cursor(&self) -> Result<Cursor> {
        edit_cursor(&self.tx.session, self.slot()?)
    }
}
impl KvWriter for SubtreeEditor<'_> {
    type Error = Error;
    fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        SubtreeEditor::upsert(self, key, value)
    }
    fn remove(&mut self, key: &[u8]) -> Result<i32> {
        SubtreeEditor::remove(self, key)
    }
}

impl KvWriter for RootEditor<'_> {
    type Error = Error;
    fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        RootEditor::upsert(self, key, value)
    }
    fn remove(&mut self, key: &[u8]) -> Result<i32> {
        RootEditor::remove(self, key)
    }
}
impl RootHandle for RootEditor<'_> {
    type Tree = Tree;
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        RootEditor::get(self, key)
    }
    fn set_root(&mut self, tree: Tree) -> Result<Tree> {
        RootEditor::set_root(self, tree)
    }
}
impl RangeReader for RootEditor<'_> {
    type Error = Error;
    fn get_range_with(
        &self,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool> {
        RootEditor::get_range_with(self, key, callback, offset, length)
    }
}

// ── the editor of a tree in no root ────────────────────────────────────────────

/// A savepoint of a [`WriteTransaction`] ([`WriteTransaction::sub_transaction`]).
/// It is the editor for as long as it lives; it ends with
/// [`EditorFrame::commit`] or [`EditorFrame::abort`]; dropped, it aborts.
pub struct EditorFrame<'t> {
    editor: &'t mut WriteTransaction,
    saved: Option<usize>,
}
impl EditorFrame<'_> {
    /// Keeps what was written since the frame was made.
    pub fn commit(mut self) -> Result<()> {
        match self.saved.take() {
            Some(saved) => self.editor.end_frame(saved, true),
            None => Ok(()),
        }
    }
    /// Gives up what was written since the frame was made.
    pub fn abort(mut self) -> Result<()> {
        match self.saved.take() {
            Some(saved) => self.editor.end_frame(saved, false),
            None => Ok(()),
        }
    }
}
impl std::ops::Deref for EditorFrame<'_> {
    type Target = WriteTransaction;
    fn deref(&self) -> &WriteTransaction {
        self.editor
    }
}
impl std::ops::DerefMut for EditorFrame<'_> {
    fn deref_mut(&mut self) -> &mut WriteTransaction {
        self.editor
    }
}
impl Drop for EditorFrame<'_> {
    fn drop(&mut self) {
        if let Some(saved) = self.saved.take() {
            let _ = self.editor.end_frame(saved, false);
        }
    }
}

/// C++ `write_transaction`: an editor of a detached tree
/// (`start_write_transaction(create_temporary_tree())`, or of a copy of a tree
/// someone holds). Reads reflect its writes; [`WriteTransaction::get_tree`]
/// hands the result off, to be stored under a key (`upsert_subtree`), assigned
/// to a root (`set_root`) or just kept. Nothing is published by it. Dropping
/// it gives the tree up. It holds no root's write lock, so it is `Send`.
pub struct WriteTransaction {
    session: Arc<SessionCore>,
    slot: Option<usize>,
}

impl WriteTransaction {
    fn slot(&self) -> Result<usize> {
        self.slot.ok_or_else(ended)
    }
    pub fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        edit(
            &self.session,
            self.slot()?,
            Op::TxnUpsert,
            key.len() + value.len(),
            |t| t.upsert(key, value),
        )
    }
    /// 0 if the key was there, -1 if not.
    pub fn remove(&mut self, key: &[u8]) -> Result<i32> {
        edit_remove(&self.session, self.slot()?, key)
    }
    pub fn remove_range_counted(&mut self, lower: &[u8], upper: &[u8]) -> Result<u64> {
        edit(
            &self.session,
            self.slot()?,
            Op::TxnRemoveRangeCounted,
            lower.len() + upper.len(),
            |t| t.remove_range_counted(lower, upper),
        )
    }
    /// C++ `upsert_subtree(key, tree)`.
    pub fn upsert_subtree(&mut self, key: &[u8], tree: &Tree) -> Result<()> {
        edit_subtree(&self.session, self.slot()?, key, tree)
    }
    pub fn upsert_typed(&mut self, key: &[u8], typenum: u16, token: &[u8]) -> Result<()> {
        edit(
            &self.session,
            self.slot()?,
            Op::TxnUpsert,
            key.len() + token.len(),
            |t| t.upsert_typed(key, typenum, token),
        )
    }
    pub fn get_range_with(
        &self,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool> {
        edit_read_range(&self.session, self.slot()?, key, callback, offset, length)
    }
    pub fn get_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<bool> {
        self.get_range_with(key, callback, 0, READ_ALL)
    }
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut result = None;
        self.get_with(key, |v| result = Some(v.to_vec()))?;
        Ok(result)
    }
    /// C++ `get_point(key, callback)` (see [`Tree::get_point_with`]).
    pub fn get_point_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<PointRead> {
        edit_read_point(&self.session, self.slot()?, key, callback)
    }
    /// [`Self::get_point_with`] into the caller's buffer: on
    /// [`PointRead::Found`] `out` is cleared and holds the value (one copy,
    /// and no allocation when its capacity is enough); otherwise `out` is
    /// left as it was.
    pub fn get_point_into(&self, key: &[u8], out: &mut Vec<u8>) -> Result<PointRead> {
        self.get_point_with(key, |v| {
            out.clear();
            out.extend_from_slice(v);
        })
    }
    /// A cursor on the tree as edited so far.
    pub fn snapshot_cursor(&self) -> Result<Cursor> {
        edit_cursor(&self.session, self.slot()?)
    }
    /// A savepoint of this editor's tree, as [`Transaction::sub_transaction`]
    /// is of a root's transaction: writes go through the frame, which keeps
    /// them ([`EditorFrame::commit`]) or puts the tree back as it was
    /// ([`EditorFrame::abort`], or a drop). Frames nest. This is what a block
    /// built on a detached tree uses for each of its transactions.
    pub fn sub_transaction(&mut self) -> Result<EditorFrame<'_>> {
        let slot = self.slot()?;
        let saved = self.session.with(|state| {
            let State { ws, txs, .. } = state;
            let tx = txs.get(slot).and_then(Option::as_ref).ok_or_else(ended)?;
            let savepoint = ws.save_detached(tx)?;
            Ok(state.keep_saved(savepoint))
        })?;
        Ok(EditorFrame {
            editor: self,
            saved: Some(saved),
        })
    }
    fn end_frame(&mut self, saved: usize, keep: bool) -> Result<()> {
        let slot = self.slot;
        self.session.with(|state| {
            let Some(savepoint) = state.take_saved(saved) else {
                return Ok(()); // (the session ended: it gave every savepoint up)
            };
            let State { ws, txs, .. } = state;
            match slot
                .and_then(|slot| txs.get_mut(slot))
                .and_then(Option::as_mut)
            {
                Some(tx) if !keep => ws.rollback_detached(tx, savepoint),
                _ => ws.release_savepoint(savepoint),
            }
        })
    }
    /// C++ `get_tree()`: ends the editor and hands its tree over.
    pub fn get_tree(mut self) -> Result<Tree> {
        let slot = self.slot()?;
        let session = self.session.clone();
        let held = session.with(|state| {
            let tx = state
                .txs
                .get_mut(slot)
                .and_then(Option::take)
                .ok_or_else(ended)?;
            if tx.must_abort() {
                state.ws.abort_detached(tx)?;
                return Err(Error::InvalidArgument(
                    "a write of this editor failed after it had begun; its tree was given up"
                        .into(),
                ));
            }
            // the editor's reference becomes the tree's
            Ok(session.db.adopt(state.ws.into_root(tx)))
        });
        match held {
            Ok(held) => {
                self.slot = None;
                session.db.transaction_closed();
                Ok(Tree::of(&session, held))
            }
            // (dropping `self` gives the editor up, now or by the session's next call)
            Err(e) => Err(e),
        }
    }
}

impl Drop for WriteTransaction {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            self.session.db.transaction_closed();
            self.session.abandon(slot);
        }
    }
}

impl KvWriter for WriteTransaction {
    type Error = Error;
    fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        WriteTransaction::upsert(self, key, value)
    }
    fn remove(&mut self, key: &[u8]) -> Result<i32> {
        WriteTransaction::remove(self, key)
    }
}
impl RangeReader for WriteTransaction {
    type Error = Error;
    fn get_range_with(
        &self,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool> {
        WriteTransaction::get_range_with(self, key, callback, offset, length)
    }
}

// What may cross threads, checked by the compiler (the table at the top of the
// module). A `Transaction` must not be `Send`; that it is not is a
// `compile_fail` test on `psitri::Engine`.
const _: fn() = || {
    fn send_and_sync<T: Send + Sync>() {}
    send_and_sync::<Database>();
    send_and_sync::<WriteSession>();
    send_and_sync::<ReadSession>();
    send_and_sync::<Tree>();
    send_and_sync::<SharedTree>();
    send_and_sync::<Cursor>();
    send_and_sync::<WriteTransaction>();
    send_and_sync::<crate::View>();
    send_and_sync::<crate::Mark>();
    send_and_sync::<crate::MergedCursor<Cursor>>();
};
