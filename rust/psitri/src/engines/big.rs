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
//! | `tree` (`get_root`, `get_tree`, `get_subtree`), `shared_tree` | [`Tree`], [`SharedTree`] |
//! | `cursor` | [`Cursor`] |
//! | `runtime_config` | [`Config`] |
//!
//! # How it is put together, and what that costs today
//!
//! `sal_art_ref` gives one write session at a time, which borrows its database
//! mutably; a transaction borrows the session, and trees and cursors borrow
//! whichever of them they read. The C++ interface, and the node that uses it,
//! hold all of these side by side: a transaction and a snapshot of the root as
//! committed (`delta_transaction`), a cursor that stays valid while its
//! transaction is written to, trees kept in long-lived structures. So here:
//!
//! * A [`Database`] opened for writing owns the `sal_art_ref` database **and
//!   its one write session**, from `open` until the last handle is gone (or
//!   [`Database::close`]). Every [`WriteSession`] and [`ReadSession`] is a
//!   handle on it. All handles are reference-counted (`Rc`): each keeps the
//!   store open, and none is `Send`. **One thread.**
//! * A [`Transaction`] keeps its working root apart from the session
//!   (`sal_art_ref::DetachedTransaction`) and borrows the session only for the
//!   length of each call. Several transactions can be open, on different
//!   roots. A second transaction on a root that has one open would wait for
//!   ever on one thread (`docs/api/operations.md`), so it is refused with an
//!   error instead.
//! * A [`Tree`] holds a reference to its root, so it reads the same whatever
//!   is written afterwards (copy-on-write does the rest). Copies of a `Tree`
//!   share that one reference.
//! * A [`Cursor`] holds a `Tree` and its position **as a key**, not a place in
//!   a page: that is what makes it safe to keep beside a writer without
//!   reader locks. A seek is one descent; a run of `next` or `prev` finds the
//!   key again and reads a batch of entries ahead (up to 64, with their values
//!   when those are short), so a scan costs a descent per batch and a copy
//!   per entry, not a move to the next slot of a page. It is the part to
//!   replace when `sal_art_ref` has cursors that can be held while the store
//!   is written.
//! * A value read lends the bytes to a callback, straight from the mapping
//!   when the value (or the range asked for) lies in one allocation. The
//!   callback must not write to the same database: such a call is refused with
//!   an error (the C++ says "do not mutate the same database ... from a
//!   callback").
//!
//! Opened [`OpenMode::ReadOnly`], a database has no session: nothing is
//! written, trees take no reference, and `start_write_session` is refused.
//!
//! # Not here
//!
//! See `docs/rust_port_review_notes.md`: threads, recovery (a store that was
//! not closed cleanly is refused), the compactor, checksums
//! (`checksum_on_commit` is refused), the retain and release hooks of typed
//! values, `open_subtree` (an editor of a subtree in place), savepoints of the
//! engine's own transaction (`sub_transaction`), `pinned_value`, `count_keys`.

use super::owned_session::OwnedSession;
use crate::{EngineConfig, EngineTransaction, OpenMode, SyncMode};
use adb::{
    AbortableTransaction, KvCursor, KvDatabase, KvEngine, KvReadSession, KvTransaction, KvTree,
    KvWriteSession, KvWriter, MergeableCursor, MultiRootTransaction, OpenableDatabase,
    RangeCursor, RangeReader, RootHandle, READ_ALL,
};
use sal::{Allocator, Error, PtrAddress, Result, RuntimeConfig, StorageUsage};
use sal_art_ref as sa;
use sal_art_ref::{DetachedTransaction, Snapshot};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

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
/// [`sal::RuntimeConfig`], whose fields are the C++ ones (`max_database_size`,
/// `min_free_disk_space`, `max_pinned_cache_size_mb`, `enable_read_cache`, ...).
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

// ── the shared core ────────────────────────────────────────────────────────────

enum State {
    Closed,
    /// Opened read-only: nothing writes the store.
    Reader(Box<sa::Database>),
    Writer(OwnedSession),
}

/// Work that could not be done when its handle was dropped because the store
/// was in use (a handle dropped inside a read callback): done before the next
/// write.
enum Pending {
    Release(Snapshot),
    Abort(DetachedTransaction),
}

struct Core {
    dir: PathBuf,
    read_only: bool,
    state: RefCell<State>,
    pending: RefCell<Vec<Pending>>,
    /// Roots that have a transaction open.
    open_roots: RefCell<Vec<u32>>,
    /// Editors of detached trees that are open.
    open_editors: Cell<usize>,
}

fn closed() -> Error {
    Error::InvalidArgument("the database has been closed".into())
}
fn in_use() -> Error {
    Error::InvalidArgument(
        "the database is in use by the call this one was made from: a read's callback must not \
         write to the same database"
            .into(),
    )
}

impl Core {
    /// Runs a read on the store.
    fn read<R>(&self, f: impl FnOnce(&Allocator) -> Result<R>) -> Result<R> {
        let state = self.state.try_borrow().map_err(|_| in_use())?;
        match &*state {
            State::Closed => Err(closed()),
            State::Reader(db) => f(db.allocator()),
            State::Writer(owned) => f(owned.get().allocator()),
        }
    }
    /// Runs a write on the store's session.
    fn write<R>(&self, f: impl FnOnce(&mut sa::WriteSession<'static>) -> Result<R>) -> Result<R> {
        let mut state = self.state.try_borrow_mut().map_err(|_| in_use())?;
        match &mut *state {
            State::Closed => Err(closed()),
            State::Reader(_) => Err(Error::InvalidArgument(
                "the database is open read-only".into(),
            )),
            State::Writer(owned) => {
                let ws = owned.get_mut();
                for work in self.pending.take() {
                    match work {
                        Pending::Release(snapshot) => {
                            let _ = ws.release_snapshot(snapshot);
                        }
                        Pending::Abort(tx) => {
                            let _ = ws.abort_detached(tx);
                        }
                    }
                }
                f(ws)
            }
        }
    }
    fn release(&self, snapshot: Snapshot) {
        match self.state.try_borrow_mut() {
            Ok(mut state) => {
                if let State::Writer(owned) = &mut *state {
                    let _ = owned.get_mut().release_snapshot(snapshot);
                }
                // closed: the session released every snapshot when it ended
            }
            Err(_) => self.pending.borrow_mut().push(Pending::Release(snapshot)),
        }
    }
    fn abort(&self, tx: DetachedTransaction) {
        match self.state.try_borrow_mut() {
            Ok(mut state) => {
                if let State::Writer(owned) = &mut *state {
                    let _ = owned.get_mut().abort_detached(tx);
                }
            }
            Err(_) => self.pending.borrow_mut().push(Pending::Abort(tx)),
        }
    }
    fn claim_root(&self, index: u32) -> Result<()> {
        let mut open = self.open_roots.borrow_mut();
        if open.contains(&index) {
            return Err(Error::InvalidArgument(format!(
                "root {index} has a transaction open: a second writer waits for the first, and on \
                 one thread that wait would never end"
            )));
        }
        open.push(index);
        Ok(())
    }
    fn unclaim_root(&self, index: u32) {
        self.open_roots.borrow_mut().retain(|&i| i != index);
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        // The last handle is gone. What dropped handles left to be done is done
        // before the session ends (the state's own drop), so that nothing stays
        // allocated in the store.
        if !std::thread::panicking() {
            let _ = self.write(|_| Ok(()));
        }
    }
}

// ── the database ───────────────────────────────────────────────────────────────

/// C++ `big_engine::database`. A handle: copies share the open store, which
/// closes when the last handle of any kind (database, session, transaction,
/// tree, cursor) is gone, or at [`Database::close`].
#[derive(Clone)]
pub struct Database {
    core: Rc<Core>,
}

impl Database {
    /// C++ `database::open(path, mode, cfg)`.
    ///
    /// `CreateOnly` refuses an existing database, `OpenExisting` and
    /// `ReadOnly` a missing one. A store that its last writer did not close is
    /// refused ([`Error::NotCleanlyClosed`]): recovery is not ported. A
    /// read-only open refuses a store a writer holds ([`Error::Locked`]).
    pub fn open(dir: &Path, mode: OpenMode, config: &Config) -> Result<Database> {
        let state = match mode {
            OpenMode::ReadOnly => State::Reader(Box::new(sa::Database::open_read_only(dir)?)),
            _ => {
                let mode = match mode {
                    OpenMode::CreateOrOpen => sal::OpenMode::CreateOrOpen,
                    OpenMode::CreateOnly => sal::OpenMode::CreateNew,
                    _ => sal::OpenMode::OpenExisting,
                };
                let db = sa::Database::open_with(dir, mode, config.runtime)?;
                State::Writer(OwnedSession::new(db)?)
            }
        };
        Ok(Database {
            core: Rc::new(Core {
                dir: dir.to_path_buf(),
                read_only: mode == OpenMode::ReadOnly,
                state: RefCell::new(state),
                pending: RefCell::new(Vec::new()),
                open_roots: RefCell::new(Vec::new()),
                open_editors: Cell::new(0),
            }),
        })
    }
    /// C++ `start_write_session()`. Refused on a database opened read-only.
    pub fn start_write_session(&self) -> Result<WriteSession> {
        self.core.write(|_| Ok(()))?;
        Ok(WriteSession {
            core: self.core.clone(),
        })
    }
    /// C++ `start_read_session()`.
    pub fn start_read_session(&self) -> Result<ReadSession> {
        self.core.read(|_| Ok(()))?;
        Ok(ReadSession {
            core: self.core.clone(),
        })
    }
    /// Closes the store now and reports what closing found: the session ends
    /// (every tree still held is given up), the allocator flushes and closes
    /// its files, and the clean `shutdown` record is written. Handles that are
    /// still about answer every call with an error afterwards. Refused while a
    /// transaction is open: commit or abort it first.
    ///
    /// Dropping the last handle does the same and cannot report an error.
    pub fn close(self) -> Result<()> {
        if !self.core.open_roots.borrow().is_empty() || self.core.open_editors.get() != 0 {
            return Err(Error::InvalidArgument(
                "a transaction is open: commit or abort it before the database is closed".into(),
            ));
        }
        // what dropped handles left to be done
        match self.core.write(|_| Ok(())) {
            Err(e) if !self.core.read_only && !is_closed(&e) => return Err(e),
            _ => {}
        }
        let mut state = self.core.state.try_borrow_mut().map_err(|_| in_use())?;
        match std::mem::replace(&mut *state, State::Closed) {
            State::Writer(owned) => owned.close(),
            State::Reader(_) | State::Closed => Ok(()),
        }
    }
    /// C++ `database::closed_cleanly(dir)`: whether the store in `dir` was
    /// closed by its last read-write owner.
    pub fn closed_cleanly(dir: &Path) -> bool {
        sal::shutdown_record::read(dir) == sal::shutdown_record::ShutdownState::Clean
    }
    /// C++ `usage()`: the store's size and what it could still grow by, as far
    /// as the Rust allocator works it out. Only for a database open for
    /// writing.
    pub fn usage(&self) -> Result<StorageUsage> {
        self.core.write(|ws| Ok(ws.allocator().storage()))
    }
    /// C++ `underlying_allocator().get_runtime_config()`: the configuration as
    /// the store holds it.
    pub fn runtime_config(&self) -> Result<RuntimeConfig> {
        self.core.read(|alloc| Ok(alloc.config()))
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
        self.core.write(|ws| Ok(ws.total_allocated_objects()))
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

enum Held {
    /// A reference to the root, registered with the session.
    Session(Option<Snapshot>),
    /// A store opened read-only: nothing writes it and no reference is taken.
    Address(PtrAddress),
}

struct TreeRef {
    core: Rc<Core>,
    held: Held,
}
impl TreeRef {
    fn root(&self) -> PtrAddress {
        match &self.held {
            Held::Session(snapshot) => snapshot
                .as_ref()
                .map_or(sal::NULL_PTR_ADDRESS, |s| s.root_address()),
            Held::Address(root) => *root,
        }
    }
    fn snapshot(&self) -> Option<&Snapshot> {
        match &self.held {
            Held::Session(snapshot) => snapshot.as_ref(),
            Held::Address(_) => None,
        }
    }
}
impl Drop for TreeRef {
    fn drop(&mut self) {
        if let Held::Session(snapshot) = &mut self.held {
            if let Some(snapshot) = snapshot.take() {
                self.core.release(snapshot);
            }
        }
    }
}

/// C++ `sal_art_ref::radix::tree`, `psitri::snapshot_for<big_engine>`: an
/// owned tree. What `get_root` returns is a frozen snapshot of the root's
/// committed state; the same type is what an editor hands off (`get_tree`),
/// what `set_root` exchanges and what `upsert_subtree` stores.
///
/// Copies share one reference to the tree's root (the C++ takes a reference
/// per copy). `Tree::default()` is the empty tree of `set_root({})`: it can be
/// assigned, but it is not attached to a database and no cursor can be made on
/// it. A tree from `get_root` or `create_temporary_tree` is attached and
/// readable also when it holds no key.
#[derive(Clone, Default)]
pub struct Tree {
    inner: Option<Rc<TreeRef>>,
}

/// C++ `sal_art_ref::radix::shared_tree`: a tree that belongs to the store,
/// not to a session, and may be handed between threads. Until the port has
/// threads it is the same type as [`Tree`]; `adopt` and `share` convert in
/// name only.
pub type SharedTree = Tree;

impl std::fmt::Debug for Tree {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.inner {
            Some(tree) => write!(f, "Tree({:?})", tree.root()),
            None => f.write_str("Tree(unattached)"),
        }
    }
}

impl Tree {
    fn held(core: &Rc<Core>, snapshot: Snapshot) -> Tree {
        Tree {
            inner: Some(Rc::new(TreeRef {
                core: core.clone(),
                held: Held::Session(Some(snapshot)),
            })),
        }
    }
    /// The tree whose root is at `root`, found through a tree the caller
    /// holds (a subtree).
    fn hold(core: &Rc<Core>, root: PtrAddress) -> Result<Tree> {
        if core.read_only {
            return Ok(Tree {
                inner: Some(Rc::new(TreeRef {
                    core: core.clone(),
                    held: Held::Address(root),
                })),
            });
        }
        let snapshot = core.write(|ws| ws.hold(root))?;
        Ok(Tree::held(core, snapshot))
    }
    fn attached(&self) -> Result<&Rc<TreeRef>> {
        self.inner.as_ref().ok_or_else(|| {
            Error::InvalidArgument(
                "a default-constructed tree is not attached to a database: it can be assigned \
                 with set_root, not read"
                    .into(),
            )
        })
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
        read_range(&tree.core, tree.root(), key, callback, offset, length)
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
    /// C++ `get_subtree(key)`: the nested tree stored under `key`, held.
    pub fn get_subtree(&self, key: &[u8]) -> Result<Option<Tree>> {
        let tree = self.attached()?;
        let root = tree.root();
        let found = tree.core.read(|alloc| {
            Ok(sa::Tree::at(alloc, root)
                .get_subtree(key)?
                .map(|sub| sub.root_address()))
        })?;
        found.map(|sub| Tree::hold(&tree.core, sub)).transpose()
    }
    /// C++ `get_any(key)`: the value of whatever kind.
    pub fn get_any(&self, key: &[u8]) -> Result<Option<AnyValue>> {
        let tree = self.attached()?;
        read_any(&tree.core, tree.root(), key)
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
    Typed { typenum: u16, token: Vec<u8> },
    Subtree(Tree),
}

fn read_range(
    core: &Core,
    root: PtrAddress,
    key: &[u8],
    callback: impl FnOnce(&[u8]),
    offset: u64,
    length: u64,
) -> Result<bool> {
    core.read(|alloc| {
        let tree = sa::Tree::at(alloc, root);
        // A whole read goes the way whole reads always went.
        let value = if offset == 0 && length == READ_ALL {
            tree.get(key)?
        } else {
            tree.get_range(key, offset, length)?
        };
        Ok(match value {
            Some(bytes) => {
                callback(&bytes);
                true
            }
            None => false,
        })
    })
}
fn read_any(core: &Rc<Core>, root: PtrAddress, key: &[u8]) -> Result<Option<AnyValue>> {
    enum Found {
        Value(AnyValue),
        Subtree(PtrAddress),
    }
    let found = core.read(|alloc| {
        Ok(sa::Tree::at(alloc, root).get_any(key)?.map(|v| match v {
            sa::Value::Bytes(b) => Found::Value(AnyValue::Bytes(b.into_owned())),
            sa::Value::Typed { typenum, token } => Found::Value(AnyValue::Typed {
                typenum,
                token: token.to_vec(),
            }),
            sa::Value::Subtree(sub) => Found::Subtree(sub.root_address()),
        }))
    })?;
    Ok(match found {
        None => None,
        Some(Found::Value(v)) => Some(v),
        Some(Found::Subtree(sub)) => Some(AnyValue::Subtree(Tree::hold(core, sub)?)),
    })
}

// ── cursors ────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Place {
    Rend,
    Valid,
    End,
}

/// An entry a cursor has read: its key, and its value when that was plain
/// bytes short enough to take along.
#[derive(Clone)]
struct Entry {
    key: Vec<u8>,
    value: Option<Vec<u8>>,
}

/// A value up to this size is copied when a cursor reads the entry it is in,
/// so that reading it afterwards costs no second descent.
const PEEK: u64 = 512;
/// The most entries a cursor reads ahead of where it is.
const READ_AHEAD: usize = 64;

fn entry_at(c: &sa::Cursor<'_>) -> Entry {
    // Anything that is not short plain bytes (a long value, a typed value, a
    // subtree, an entry that cannot be read) is left to be read where it is
    // asked for, with whatever that read answers.
    let value = match c.value_size() {
        Ok(Some(size)) if size <= PEEK => c.value().ok().flatten().map(|v| v.into_owned()),
        _ => None,
    };
    Entry {
        key: c.key().to_vec(),
        value,
    }
}

/// C++ `big_engine::cursor`: a cursor over a tree as it was when the cursor
/// was made. It holds the tree, so it can be kept across later writes and
/// commits and goes on showing what it showed.
///
/// A new cursor is at the end; position it before calling [`Cursor::key`].
///
/// It does not hold a place in the store between calls (see the module
/// documentation): it keeps the key it is on, and the entries it read on the
/// way. A seek is one descent and takes the entry's value along when it is
/// short; a run of `next` (or `prev`) descends once for a batch of entries,
/// 4 at first and up to 64 as the run goes on. The tree cannot change under
/// it, so what was read ahead is what is there.
#[derive(Clone)]
pub struct Cursor {
    tree: Rc<TreeRef>,
    place: Place,
    /// The entries read, in the order the cursor was moving (`forward`); the
    /// cursor is on `ahead[at]` when `place` is `Valid`.
    ahead: Vec<Entry>,
    at: usize,
    forward: bool,
    /// The read that filled `ahead` reached the end it was moving toward.
    exhausted: bool,
    /// How many entries the next read ahead asks for.
    batch: usize,
}

impl Cursor {
    fn new(tree: Rc<TreeRef>) -> Cursor {
        Cursor {
            tree,
            place: Place::End,
            ahead: Vec::new(),
            at: 0,
            forward: true,
            exhausted: false,
            batch: 0,
        }
    }
    fn leave(&mut self, place: Place) {
        self.place = place;
        self.ahead.clear();
        self.at = 0;
        self.exhausted = false;
    }

    /// An absolute positioning: `f` on a new `sal_art_ref` cursor.
    fn seek(
        &mut self,
        forward: bool,
        f: impl for<'a> FnOnce(&mut sa::Cursor<'a>) -> Result<bool>,
    ) -> Result<bool> {
        let root = self.tree.root();
        let landed = self.tree.core.read(|alloc| {
            let mut c = sa::Tree::at(alloc, root).cursor();
            Ok(match f(&mut c)? {
                true => Ok(entry_at(&c)),
                false => Err(if c.is_rend() { Place::Rend } else { Place::End }),
            })
        });
        self.batch = 0;
        self.forward = forward;
        match landed {
            Ok(Ok(entry)) => {
                self.leave(Place::Valid);
                self.ahead.push(entry);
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
            if self.at + 1 < self.ahead.len() {
                self.at += 1;
                return Ok(true);
            }
            if self.exhausted {
                self.leave(if forward { Place::End } else { Place::Rend });
                return Ok(false);
            }
        } else if self.at > 0 {
            self.at -= 1;
            return Ok(true);
        }
        // read on from the current key
        self.batch = if forward == self.forward {
            (self.batch * 2).clamp(4, READ_AHEAD)
        } else {
            4
        };
        let (root, batch) = (self.tree.root(), self.batch);
        let key = &self.ahead[self.at].key;
        let read = self.tree.core.read(|alloc| {
            let mut c = sa::Tree::at(alloc, root).cursor();
            if !c.find(key)? {
                return Err(Error::corrupt(
                    "a cursor's key is no longer in the tree the cursor holds",
                ));
            }
            let mut entries = Vec::with_capacity(batch);
            let mut exhausted = false;
            while entries.len() < batch {
                if !(if forward { c.next() } else { c.prev() })? {
                    exhausted = true;
                    break;
                }
                entries.push(entry_at(&c));
            }
            Ok((entries, exhausted))
        });
        match read {
            Ok((entries, exhausted)) => {
                self.forward = forward;
                if entries.is_empty() {
                    self.leave(if forward { Place::End } else { Place::Rend });
                    return Ok(false);
                }
                self.ahead = entries;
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
    fn here<R>(&self, f: impl for<'a> FnOnce(&sa::Cursor<'a>) -> Result<R>) -> Result<R> {
        let root = self.tree.root();
        let key = &self.ahead[self.at].key;
        self.tree.core.read(|alloc| {
            let mut c = sa::Tree::at(alloc, root).cursor();
            if !c.find(key)? {
                return Err(Error::corrupt(
                    "a cursor's key is no longer in the tree the cursor holds",
                ));
            }
            f(&c)
        })
    }

    pub fn seek_begin(&mut self) -> Result<bool> {
        self.seek(true, |c| c.seek_begin())
    }
    pub fn seek_last(&mut self) -> Result<bool> {
        self.seek(false, |c| c.seek_last())
    }
    /// The first key `>= key`.
    pub fn lower_bound(&mut self, key: &[u8]) -> Result<bool> {
        self.seek(true, |c| c.lower_bound(key))
    }
    /// The last key `<= key` (a floor lookup, not `std::map::upper_bound`).
    pub fn upper_bound(&mut self, key: &[u8]) -> Result<bool> {
        self.seek(false, |c| c.upper_bound(key))
    }
    /// Moves forward; false, and the cursor at the end, after the last key.
    /// From before the first key this is `seek_begin`; at the end it stays
    /// there.
    // The C++ name; fallible and lending, so it cannot be `Iterator::next`.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<bool> {
        match self.place {
            Place::End => Ok(false),
            Place::Rend => self.seek_begin(),
            Place::Valid => self.advance(true),
        }
    }
    /// Moves backward; false, and the cursor before the first key, at the
    /// first. From the end this is `seek_last`.
    pub fn prev(&mut self) -> Result<bool> {
        match self.place {
            Place::Rend => Ok(false),
            Place::End => self.seek_last(),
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
            Place::Valid => &self.ahead[self.at].key,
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
        if self.place != Place::Valid {
            return Ok(false);
        }
        if let Some(value) = &self.ahead[self.at].value {
            callback(adb::value_slice(value, offset, length));
            return Ok(true);
        }
        self.here(|c| {
            let value = if offset == 0 && length == READ_ALL {
                c.value()?
            } else {
                c.value_range(offset, length)?
            };
            Ok(match value {
                Some(bytes) => {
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
        if self.place != Place::Valid {
            return Ok(None);
        }
        if let Some(value) = &self.ahead[self.at].value {
            return Ok(Some(value.len() as u64));
        }
        self.here(|c| c.value_size())
    }
    /// Whether the entry the cursor is on is a nested tree.
    pub fn is_subtree(&mut self) -> Result<bool> {
        if self.place != Place::Valid || self.ahead[self.at].value.is_some() {
            return Ok(false);
        }
        self.here(|c| c.is_subtree())
    }
    /// C++ `subtree_shared()` / the tree of `subtree_cursor()`: the nested
    /// tree at the current position, held. `None` when the entry is not one.
    pub fn subtree(&mut self) -> Result<Option<Tree>> {
        if self.place != Place::Valid || self.ahead[self.at].value.is_some() {
            return Ok(None);
        }
        let found = self.here(|c| Ok(c.subtree()?.map(|sub| sub.root_address())))?;
        found.map(|sub| Tree::hold(&self.tree.core, sub)).transpose()
    }
    /// C++ `subtree_cursor()`: a cursor over the nested tree at the current
    /// position.
    pub fn subtree_cursor(&mut self) -> Result<Option<Cursor>> {
        match self.subtree()? {
            Some(tree) => Ok(Some(tree.snapshot_cursor()?)),
            None => Ok(None),
        }
    }
    /// C++ `share()`: the tree the cursor reads.
    pub fn share(&self) -> SharedTree {
        Tree {
            inner: Some(self.tree.clone()),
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
        read_range(&self.tree.core, self.tree.root(), key, callback, offset, length)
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

/// C++ `big_engine::write_session`: where transactions and trees come from. A
/// handle on the database's one session (see the module documentation).
#[derive(Clone)]
pub struct WriteSession {
    core: Rc<Core>,
}

impl WriteSession {
    /// C++ `start_transaction(root)`: a transaction on root `root`
    /// (0..=1023), working on the tree as committed.
    pub fn start_transaction(&self, root: u32) -> Result<Transaction> {
        self.core.claim_root(root)?;
        match self.core.write(|ws| ws.begin_detached(root)) {
            Ok(tx) => Ok(Transaction {
                core: self.core.clone(),
                roots: vec![HeldRoot { index: root, tx }],
            }),
            Err(e) => {
                self.core.unclaim_root(root);
                Err(e)
            }
        }
    }
    /// C++ `get_root(root)`: the committed tree of root `root`, held: a frozen
    /// snapshot.
    pub fn get_root(&self, root: u32) -> Result<Tree> {
        let snapshot = self.core.write(|ws| ws.get_root(root))?;
        Ok(Tree::held(&self.core, snapshot))
    }
    /// C++ `create_temporary_tree()`: an empty tree in no root.
    pub fn create_temporary_tree(&self) -> Result<Tree> {
        let snapshot = self.core.write(|ws| Ok(ws.empty_snapshot()))?;
        Ok(Tree::held(&self.core, snapshot))
    }
    /// C++ `start_write_transaction(tree)`: an editor of a tree that is in no
    /// root. The tree given is not changed for anyone else who holds it; the
    /// editor's first write to a shared node copies it.
    pub fn start_write_transaction(&self, base: Tree) -> Result<WriteTransaction> {
        let tx = self.core.write(|ws| {
            let snapshot = match &base.inner {
                None => ws.empty_snapshot(),
                Some(tree) => {
                    same_database(&self.core, tree)?;
                    match tree.snapshot() {
                        Some(snapshot) => ws.clone_snapshot(snapshot)?,
                        None => ws.empty_snapshot(),
                    }
                }
            };
            ws.edit_detached(snapshot)
        })?;
        // `base` is dropped here: if it was the only holder, the editor is.
        drop(base);
        self.core.open_editors.set(self.core.open_editors.get() + 1);
        Ok(WriteTransaction {
            core: self.core.clone(),
            tx: Some(tx),
        })
    }
    /// C++ `set_root(index, tree)`: publishes `tree` as root `index` in one
    /// step, without a flush (`sync_type::none`, the C++ default).
    pub fn set_root(&self, index: u32, tree: &Tree) -> Result<()> {
        self.set_root_synced(index, tree, SyncMode::None)
    }
    /// C++ `set_root(index, tree, sync)`.
    pub fn set_root_synced(&self, index: u32, tree: &Tree, sync: SyncMode) -> Result<()> {
        if self.core.open_roots.borrow().contains(&index) {
            return Err(Error::InvalidArgument(format!(
                "root {index} has a transaction open: publishing it would wait for that writer"
            )));
        }
        self.core.write(|ws| match &tree.inner {
            None => {
                let empty = ws.empty_snapshot();
                let published = ws.publish_root(index, &empty, sync);
                ws.release_snapshot(empty)?;
                published
            }
            Some(held) => {
                same_database(&self.core, held)?;
                match held.snapshot() {
                    Some(snapshot) => ws.publish_root(index, snapshot, sync),
                    None => Err(closed()),
                }
            }
        })
    }
    /// C++ `adopt(shared_tree)`: a session's tree from a store's.
    pub fn adopt(&self, shared: &SharedTree) -> Tree {
        shared.clone()
    }
    /// C++ `share(tree)`: a store's tree from a session's.
    pub fn share(&self, tree: Tree) -> SharedTree {
        tree
    }
}

fn same_database(core: &Rc<Core>, tree: &TreeRef) -> Result<()> {
    if Rc::ptr_eq(core, &tree.core) {
        Ok(())
    } else {
        Err(Error::InvalidArgument(
            "the tree belongs to another database".into(),
        ))
    }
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
/// from.
#[derive(Clone)]
pub struct ReadSession {
    core: Rc<Core>,
}

impl ReadSession {
    /// C++ `get_root(root)`: the committed tree of root `root`, held.
    pub fn get_root(&self, root: u32) -> Result<Tree> {
        if self.core.read_only {
            let address = self.core.read(|alloc| alloc.get_root(root))?;
            return Ok(Tree {
                inner: Some(Rc::new(TreeRef {
                    core: self.core.clone(),
                    held: Held::Address(address),
                })),
            });
        }
        let snapshot = self.core.write(|ws| ws.get_root(root))?;
        Ok(Tree::held(&self.core, snapshot))
    }
    /// C++ `create_cursor(root)`: a cursor over root `root` as committed now.
    pub fn create_cursor(&self, root: u32) -> Result<Cursor> {
        self.get_root(root)?.snapshot_cursor()
    }
    /// C++ `borrow_cursor(shared_tree)`: a cursor over a tree of the store.
    pub fn borrow_cursor(&self, tree: &SharedTree) -> Result<Cursor> {
        tree.snapshot_cursor()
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

fn edit<R>(
    core: &Core,
    tx: &mut DetachedTransaction,
    f: impl for<'s> FnOnce(&mut sa::Transaction<'s, 'static>) -> Result<R>,
) -> Result<R> {
    core.write(|ws| ws.with_transaction(tx, f))
}
fn edit_remove(core: &Core, tx: &mut DetachedTransaction, key: &[u8]) -> Result<i32> {
    // "Reading or removing such a key is an ordinary miss" (docs/api/reference.md);
    // `sal_art_ref`'s remove refuses a key over the limit as an invalid argument.
    if key.len() > crate::MAX_KEY_SIZE {
        return Ok(-1);
    }
    Ok(if edit(core, tx, |t| t.remove(key))? { 0 } else { -1 })
}
fn edit_cursor(core: &Rc<Core>, tx: &DetachedTransaction) -> Result<Cursor> {
    let snapshot = core.write(|ws| ws.snapshot_of(tx))?;
    Tree::held(core, snapshot).snapshot_cursor()
}
fn edit_subtree(core: &Rc<Core>, tx: &mut DetachedTransaction, key: &[u8], tree: &Tree) -> Result<()> {
    core.write(|ws| match &tree.inner {
        None => {
            let empty = ws.empty_snapshot();
            let stored = ws.upsert_subtree(tx, key, &empty);
            ws.release_snapshot(empty)?;
            stored
        }
        Some(held) => {
            same_database(core, held)?;
            match held.snapshot() {
                Some(snapshot) => ws.upsert_subtree(tx, key, snapshot),
                None => Err(closed()),
            }
        }
    })
}
fn edit_set_root(core: &Rc<Core>, tx: &mut DetachedTransaction, tree: Tree) -> Result<Tree> {
    let displaced = core.write(|ws| {
        let new = match &tree.inner {
            None => ws.empty_snapshot(),
            Some(held) => {
                same_database(core, held)?;
                match held.snapshot() {
                    Some(snapshot) => ws.clone_snapshot(snapshot)?,
                    None => return Err(closed()),
                }
            }
        };
        ws.exchange_root(tx, new)
    })?;
    Ok(Tree::held(core, displaced))
}

// ── the engine's own transaction ───────────────────────────────────────────────

struct HeldRoot {
    index: u32,
    tx: DetachedTransaction,
}

/// C++ `big_engine::transaction`: the one writer of a root, from
/// `start_transaction` to `commit` or `abort`. It changes a private copy of
/// the tree as it goes and publishes it on commit. Dropping it aborts.
///
/// Reads see the transaction's own writes. A write that needs storage the
/// store cannot take fails with [`Error::StorageFull`] before it has changed
/// anything; a write that fails after it had begun leaves a transaction that
/// can only be aborted ([`Transaction::must_abort`]).
pub struct Transaction {
    core: Rc<Core>,
    /// The roots held: the primary first, then those opened with `open_root`.
    /// Emptied when the transaction ends.
    roots: Vec<HeldRoot>,
}

impl Transaction {
    fn primary_tx(&self) -> Result<&DetachedTransaction> {
        self.roots.first().map(|r| &r.tx).ok_or_else(ended)
    }
    fn primary_tx_mut(&mut self) -> Result<&mut DetachedTransaction> {
        self.roots.first_mut().map(|r| &mut r.tx).ok_or_else(ended)
    }
    /// The root this transaction was started on.
    pub fn root_index(&self) -> u32 {
        self.roots.first().map_or(0, |r| r.index)
    }
    /// Whether a write failed after it had begun: the working tree may be half
    /// changed, `commit` is refused and the transaction can only be aborted.
    pub fn must_abort(&self) -> bool {
        self.roots.iter().any(|r| r.tx.must_abort())
    }

    /// C++ `upsert(key, value)`. Keys are at most 1,024 bytes; values below
    /// 4 GiB.
    pub fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        let core = self.core.clone();
        edit(&core, self.primary_tx_mut()?, |t| t.upsert(key, value))
    }
    /// C++ `remove(key)`: 0 if the key was there, -1 if not.
    pub fn remove(&mut self, key: &[u8]) -> Result<i32> {
        let core = self.core.clone();
        edit_remove(&core, self.primary_tx_mut()?, key)
    }
    /// C++ `remove_range_counted(lower, upper)`: removes every key in
    /// `[lower, upper)` and returns how many.
    pub fn remove_range_counted(&mut self, lower: &[u8], upper: &[u8]) -> Result<u64> {
        let core = self.core.clone();
        edit(&core, self.primary_tx_mut()?, |t| t.remove_range_counted(lower, upper))
    }
    /// C++ `upsert_subtree(key, tree)`: stores a share of `tree` under `key`
    /// as a nested tree.
    pub fn upsert_subtree(&mut self, key: &[u8], tree: &Tree) -> Result<()> {
        let core = self.core.clone();
        edit_subtree(&core, self.primary_tx_mut()?, key, tree)
    }
    /// C++ `upsert_typed(key, type_number, token)`: stores a typed value. The
    /// bytes are kept as they are; the type's retain and release hooks do not
    /// exist in this port.
    pub fn upsert_typed(&mut self, key: &[u8], typenum: u16, token: &[u8]) -> Result<()> {
        let core = self.core.clone();
        edit(&core, self.primary_tx_mut()?, |t| t.upsert_typed(key, typenum, token))
    }

    /// C++ `get(key, callback, offset, length)`.
    pub fn get_range_with(
        &self,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool> {
        let root = self.primary_tx()?.root_address();
        read_range(&self.core, root, key, callback, offset, length)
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
    /// C++ `get_any(key)`.
    pub fn get_any(&self, key: &[u8]) -> Result<Option<AnyValue>> {
        let root = self.primary_tx()?.root_address();
        read_any(&self.core, root, key)
    }
    /// C++ `snapshot_cursor()`: a cursor on the root as this transaction has
    /// changed it so far; a snapshot, like any cursor.
    pub fn snapshot_cursor(&self) -> Result<Cursor> {
        edit_cursor(&self.core, self.primary_tx()?)
    }

    /// C++ `primary()`: the editor of the root the transaction was started on.
    pub fn primary(&mut self) -> RootEditor<'_> {
        RootEditor { tx: self, slot: 0 }
    }
    /// C++ `open_root(index)`: the editor of another root, held by this
    /// transaction until it ends. Asking again for a root the transaction
    /// holds gives its editor.
    pub fn open_root(&mut self, index: u32) -> Result<RootEditor<'_>> {
        if self.roots.is_empty() {
            return Err(ended());
        }
        let slot = match self.roots.iter().position(|r| r.index == index) {
            Some(slot) => slot,
            None => {
                self.core.claim_root(index)?;
                match self.core.write(|ws| ws.begin_detached(index)) {
                    Ok(tx) => self.roots.push(HeldRoot { index, tx }),
                    Err(e) => {
                        self.core.unclaim_root(index);
                        return Err(e);
                    }
                }
                self.roots.len() - 1
            }
        };
        Ok(RootEditor { tx: self, slot })
    }

    /// C++ `commit()`: publishes the working tree as the root, synced as the
    /// database's `sync_mode` says. With further roots open, they are
    /// published one after another in ascending index order; that is not
    /// atomic across roots (`docs/api/reference.md`).
    pub fn commit(mut self) -> Result<()> {
        if self.roots.is_empty() {
            return Err(ended());
        }
        if self.must_abort() {
            // (dropping `self` aborts)
            return Err(Error::InvalidArgument(
                "a write of this transaction failed after it had begun; it can only be aborted"
                    .into(),
            ));
        }
        let mut roots = std::mem::take(&mut self.roots);
        roots.sort_by_key(|r| r.index);
        let mut first: Result<()> = Ok(());
        for root in roots {
            let index = root.index;
            let mut tx = Some(root.tx);
            let done = if first.is_ok() {
                self.core
                    .write(|ws| ws.commit_detached(tx.take().expect("taken once")))
            } else {
                // a root after one that failed is not published
                self.core
                    .write(|ws| ws.abort_detached(tx.take().expect("taken once")))
            };
            if let Some(tx) = tx {
                // the store was in use (a commit from inside a read's callback):
                // nothing was published; the working tree is given up later
                self.core.abort(tx);
            }
            self.core.unclaim_root(index);
            if first.is_ok() {
                first = done;
            }
        }
        first
    }
    /// C++ `abort()`: gives the working trees up; the roots are as they were.
    pub fn abort(mut self) -> Result<()> {
        self.abort_impl()
    }
    fn abort_impl(&mut self) -> Result<()> {
        let mut first: Result<()> = Ok(());
        for root in std::mem::take(&mut self.roots) {
            let index = root.index;
            let mut tx = Some(root.tx);
            let done = self
                .core
                .write(|ws| ws.abort_detached(tx.take().expect("taken once")));
            if let Some(tx) = tx {
                // the store was in use (or is closed): later, if at all
                self.core.abort(tx);
            }
            self.core.unclaim_root(index);
            if first.is_ok() && !matches!(&done, Err(e) if is_closed(e)) {
                first = done;
            }
        }
        first
    }
}

fn ended() -> Error {
    Error::InvalidArgument("the transaction has ended".into())
}
fn is_closed(error: &Error) -> bool {
    matches!(error, Error::InvalidArgument(what) if what == "the database has been closed")
}

impl Drop for Transaction {
    fn drop(&mut self) {
        if !self.roots.is_empty() && !std::thread::panicking() {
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
    slot: usize,
}

impl RootEditor<'_> {
    fn held(&self) -> Result<&DetachedTransaction> {
        self.tx.roots.get(self.slot).map(|r| &r.tx).ok_or_else(ended)
    }
    fn held_mut(&mut self) -> Result<(Rc<Core>, &mut DetachedTransaction)> {
        let core = self.tx.core.clone();
        let tx = self.tx.roots.get_mut(self.slot).map(|r| &mut r.tx).ok_or_else(ended)?;
        Ok((core, tx))
    }
    pub fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        let (core, tx) = self.held_mut()?;
        edit(&core, tx, |t| t.upsert(key, value))
    }
    /// 0 if the key was there, -1 if not.
    pub fn remove(&mut self, key: &[u8]) -> Result<i32> {
        let (core, tx) = self.held_mut()?;
        edit_remove(&core, tx, key)
    }
    pub fn remove_range_counted(&mut self, lower: &[u8], upper: &[u8]) -> Result<u64> {
        let (core, tx) = self.held_mut()?;
        edit(&core, tx, |t| t.remove_range_counted(lower, upper))
    }
    pub fn upsert_subtree(&mut self, key: &[u8], tree: &Tree) -> Result<()> {
        let (core, tx) = self.held_mut()?;
        edit_subtree(&core, tx, key, tree)
    }
    /// C++ `set_root(tree)`: the exchange. The root's working tree becomes
    /// `tree` (`Tree::default()`: empty) and what it was is returned, held.
    pub fn set_root(&mut self, tree: Tree) -> Result<Tree> {
        let (core, tx) = self.held_mut()?;
        edit_set_root(&core, tx, tree)
    }
    pub fn get_range_with(
        &self,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool> {
        let root = self.held()?.root_address();
        read_range(&self.tx.core, root, key, callback, offset, length)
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
    /// A cursor on this root as the transaction has changed it so far.
    pub fn snapshot_cursor(&self) -> Result<Cursor> {
        edit_cursor(&self.tx.core, self.held()?)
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

/// C++ `write_transaction`: an editor of a detached tree
/// (`start_write_transaction(create_temporary_tree())`, or of a copy of a tree
/// someone holds). Reads reflect its writes; [`WriteTransaction::get_tree`]
/// hands the result off, to be stored under a key (`upsert_subtree`), assigned
/// to a root (`set_root`) or just kept. Nothing is published by it. Dropping
/// it gives the tree up.
pub struct WriteTransaction {
    core: Rc<Core>,
    tx: Option<DetachedTransaction>,
}

impl WriteTransaction {
    fn tx(&self) -> Result<&DetachedTransaction> {
        self.tx.as_ref().ok_or_else(ended)
    }
    fn parts(&mut self) -> Result<(Rc<Core>, &mut DetachedTransaction)> {
        let core = self.core.clone();
        Ok((core, self.tx.as_mut().ok_or_else(ended)?))
    }
    pub fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        let (core, tx) = self.parts()?;
        edit(&core, tx, |t| t.upsert(key, value))
    }
    /// 0 if the key was there, -1 if not.
    pub fn remove(&mut self, key: &[u8]) -> Result<i32> {
        let (core, tx) = self.parts()?;
        edit_remove(&core, tx, key)
    }
    pub fn remove_range_counted(&mut self, lower: &[u8], upper: &[u8]) -> Result<u64> {
        let (core, tx) = self.parts()?;
        edit(&core, tx, |t| t.remove_range_counted(lower, upper))
    }
    /// C++ `upsert_subtree(key, tree)`.
    pub fn upsert_subtree(&mut self, key: &[u8], tree: &Tree) -> Result<()> {
        let (core, tx) = self.parts()?;
        edit_subtree(&core, tx, key, tree)
    }
    pub fn upsert_typed(&mut self, key: &[u8], typenum: u16, token: &[u8]) -> Result<()> {
        let (core, tx) = self.parts()?;
        edit(&core, tx, |t| t.upsert_typed(key, typenum, token))
    }
    pub fn get_range_with(
        &self,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
        offset: u64,
        length: u64,
    ) -> Result<bool> {
        read_range(&self.core, self.tx()?.root_address(), key, callback, offset, length)
    }
    pub fn get_with(&self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<bool> {
        self.get_range_with(key, callback, 0, READ_ALL)
    }
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut result = None;
        self.get_with(key, |v| result = Some(v.to_vec()))?;
        Ok(result)
    }
    /// A cursor on the tree as edited so far.
    pub fn snapshot_cursor(&self) -> Result<Cursor> {
        edit_cursor(&self.core, self.tx()?)
    }
    /// C++ `get_tree()`: ends the editor and hands its tree over.
    pub fn get_tree(mut self) -> Result<Tree> {
        let mut tx = Some(self.tx.take().ok_or_else(ended)?);
        self.core.open_editors.set(self.core.open_editors.get() - 1);
        let snapshot = self.core.write(|ws| {
            let tx = tx.take().expect("taken once");
            if tx.must_abort() {
                ws.abort_detached(tx)?;
                return Err(Error::InvalidArgument(
                    "a write of this editor failed after it had begun; its tree was given up"
                        .into(),
                ));
            }
            Ok(ws.into_snapshot(tx))
        });
        if let Some(tx) = tx {
            self.core.abort(tx);
        }
        Ok(Tree::held(&self.core, snapshot?))
    }
}

impl Drop for WriteTransaction {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            self.core.open_editors.set(self.core.open_editors.get() - 1);
            if !std::thread::panicking() {
                self.core.abort(tx);
            }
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
