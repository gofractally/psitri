//! `sal_art_ref/radix_engine.hpp`, the write side of the page model: opening a
//! database for writing, write sessions, transactions, and the mutating descents
//! (`page_upsert_step`, `page_remove_step`, `remove_range_counted_step`, the
//! divider radix's `divider_insert` / `divider_remove`, page splits, large
//! values). [`crate::radix_engine`] is the read side.
//!
//! # Ownership of nodes (the C++ discipline, kept)
//!
//! A slot of a router, a record of a page, a root record and a transaction's
//! working root each own one reference to what they name. A descent returns the
//! address its subtree now has:
//!
//! * the same address: the subtree was changed in place, or not at all;
//! * another address: a new node, with one reference that is the caller's to
//!   store. The old node is untouched and still owned by whoever owned it; the
//!   caller gives up its own reference to it when it has stored the new one
//!   (a router does so as it repoints its slot, the transaction as it replaces
//!   its working root).
//!
//! A node may be changed in place only when nothing else can reach it: its own
//! reference count is 1 and so is every ancestor's on the path (`shared`, the
//! C++ `upsert_mode`), and, under a dense node of the C++ with share counters,
//! the counter of the child's range is 1. Otherwise it is copied, and the copy
//! takes a reference of its own on every child it shares with the original.
//! In place means: where the object is, if its segment is this session's and the
//! pages are not yet synced; else moved to the active segment under the same
//! address ([`sal::AllocatorSession::modify`]). After a commit everything is
//! synced, so the first change to a unique page moves it, and its parents are not
//! touched.
//!
//! # A write that fails
//!
//! Room is asked for before a write changes anything
//! ([`sal::AllocatorSession::ensure_write_space`], with the C++'s
//! `write_path_budget`): a full store answers there, with
//! [`sal::Error::StorageFull`], and the transaction goes on with the tree it
//! had. An error after that point (which admission is there to rule out) may
//! leave the working tree half changed: the transaction is marked and can only be
//! aborted ([`Transaction::must_abort`]).

use crate::inline_value::{
    external_value, inline_payload, VT_BYTES, VT_EXTERN, VT_EXTERN_VAL, VT_SUBTREE, VT_TYPED,
};
use crate::key_val_node::{KeyValNode, MAX_KEY_LEN};
use crate::large_value::{CHUNK_CAPACITY, MAX_VALUE_SIZE, MINIMUM_TAIL, SPLIT_THRESHOLD};
use crate::leaf_page::LeafPage;
use crate::leaf_page_mut::{self as lp, InsertOp, KeyResolver, UpdateOp, PAGE_BYTES};
use crate::radix_engine::{open_router, Cursor, Database, Snapshot, Snapshots, Tree};
use crate::radix_node::{range_of, RANGE_COUNT};
use crate::radix_nodes::RouterOps;
use crate::radix_nodes_mut::{self as rn, RouterImage, DIVIDER_PREFIX_CAP};
use crate::radix_type_ids::{self, kind_of, RadixKind};
use sal::allocator_session::FRESH_ALLOCATION_CAPACITY;
use sal::{
    Allocator, AllocatorSession, DestroyContext, Error, Object, ObjectTypeOps, OpenMode,
    PtrAddress, Reader, RecoveryContext, Result, RootWriter, RuntimeConfig, SyncType,
    NULL_PTR_ADDRESS,
};
use std::borrow::Cow;
use std::cell::Cell;
use std::path::Path;
use std::sync::Arc;

// Additions for the public interface (rust/psitri); see the module's own text.
mod handles;
pub use handles::{DetachedSavepoint, DetachedTransaction};

/// `radix_tree::write_path_budget`: what one write may allocate besides its
/// value. A bound, not an estimate (see the C++ for the arithmetic).
pub const WRITE_PATH_BUDGET: u64 = 8 * 1024 * 1024;
/// `sal_art_ref::radix::max_key`: one byte longer than the longest key, all 0xFF.
/// No key is above it; as the end of a range it means "to the end".
pub const ABOVE_EVERY_KEY: &[u8] = &[0xFF; MAX_KEY_LEN + 1];
/// `max_typed_token_size` (`value_hooks.hpp`).
pub const MAX_TYPED_TOKEN_SIZE: usize = 0xFFFF;

const KEY_VAL_HEADER: usize = 29;
const VALUE_CHUNK_HEADER: usize = 20;
const CHUNK_ENTRY: usize = 8;

fn corrupt(what: &'static str) -> Error {
    Error::corrupt(what)
}

/// `sal_art_ref::radix::runtime_config`: SAL's defaults with the Large Engine's
/// two changes (`write_protect_on_commit` and `enable_read_cache` off).
pub fn default_config() -> RuntimeConfig {
    RuntimeConfig {
        write_protect_on_commit: 0,
        enable_read_cache: 0,
        ..RuntimeConfig::default()
    }
}

// ── what the engine's objects own (SAL's destroy hook) ─────────────────────────

/// The Large Engine's `object_type_ops`: `destroy` for every object kind of the
/// page model. Typed values have no release hook here (see the notes).
struct LargeEngineOps;

impl ObjectTypeOps for LargeEngineOps {
    fn registered_types(&self) -> u128 {
        // what radix_tree's constructor registers: every kind but the reserved bitset1
        radix_type_ids::KNOWN_TYPES & !(1u128 << radix_type_ids::BITSET1.0)
    }
    fn destroy(&self, obj: Object<'_>, ctx: &mut DestroyContext<'_>) -> Result<()> {
        let bytes = obj.bytes();
        let Some(kind) = kind_of(obj.header_type()) else {
            return Err(corrupt(
                "an object of a type the engine does not know was released",
            ));
        };
        match kind {
            RadixKind::Page => {
                LeafPage::new(bytes)?;
                lp::for_each_child(bytes, |c| ctx.release(c));
                Ok(())
            }
            RadixKind::KeyVal => {
                let kv = KeyValNode::open(obj)?;
                if kv.is_subtree() {
                    if let Some(root) = kv.subtree_root().filter(|r| !r.is_null()) {
                        ctx.release(root);
                    }
                }
                for i in 0..kv.continuation_count() {
                    if let Some(entry) = kv.chunk(i) {
                        let child = entry.child;
                        if !child.is_null() {
                            ctx.release(child);
                        }
                    }
                }
                Ok(())
            }
            RadixKind::ValueChunk => Ok(()),
            _ => {
                let image = rn::decode(kind, bytes)?;
                match image.counters {
                    // large_radix::destroy: the term is held directly; each range's
                    // branches go when this version was the range's last owner
                    Some(counters) => {
                        if !image.term.is_null() {
                            ctx.release(image.term);
                        }
                        for (r, &counter) in counters.iter().enumerate() {
                            if ctx.rr_release(counter)? {
                                rn::for_each_in_range(&image, r, |c| ctx.release(c));
                            }
                        }
                    }
                    None => rn::for_each_child(&image, |c| ctx.release(c)),
                }
                Ok(())
            }
        }
    }

    /// `leaf_page::compact_size`: a page is rebuilt without its dead bytes and
    /// with room for exactly its entries. Every other kind is copied as it is
    /// (the routers of the page model have fixed sizes; a `key_val_node` and a
    /// `value_chunk` are written at their size).
    ///
    /// A page whose rebuild fails (its bytes are not what a writer leaves: the
    /// page code stops by panicking, as the C++ aborts) is copied as it is: the
    /// compactor moves bytes, it does not judge them.
    fn compact_size(&self, obj: Object<'_>) -> u32 {
        if obj.header_type() == radix_type_ids::LEAF_PAGE {
            let bytes = obj.bytes();
            if let Ok(Some(size)) = std::panic::catch_unwind(|| lp::compact_size(bytes)) {
                return size;
            }
        }
        obj.size() as u32
    }
    /// `leaf_page::compact_to`, else a copy.
    fn compact_to(&self, obj: Object<'_>, dst: &mut [u8]) -> bool {
        let src = obj.bytes();
        if dst.len() == src.len() {
            dst[16..].copy_from_slice(&src[16..]);
            return true;
        }
        if obj.header_type() != radix_type_ids::LEAF_PAGE || dst.len() > src.len() {
            return false;
        }
        let mut scratch = std::panic::AssertUnwindSafe(dst);
        std::panic::catch_unwind(move || lp::compact_to(src, &mut scratch)).unwrap_or(false)
    }

    /// The recovery walk: every reference the object owns, once. A dense node
    /// of the C++ whose ranges have share counters holds its term directly and
    /// each range's branches once per counter (`recovery_walk_dense`): the
    /// counter is tallied per node and the branches followed on first sight.
    fn recovery_walk(&self, obj: Object<'_>, ctx: &mut RecoveryContext<'_>) -> Result<()> {
        let bytes = obj.bytes();
        let Some(kind) = kind_of(obj.header_type()) else {
            return Err(corrupt(
                "an object of a type the engine does not know is reachable",
            ));
        };
        match kind {
            RadixKind::Page => {
                LeafPage::new(bytes)?;
                lp::for_each_child(bytes, |c| ctx.retain(c));
                Ok(())
            }
            RadixKind::KeyVal => {
                let kv = KeyValNode::open(obj)?;
                if kv.is_subtree() {
                    if let Some(root) = kv.subtree_root().filter(|r| !r.is_null()) {
                        ctx.retain(root);
                    }
                }
                for i in 0..kv.continuation_count() {
                    if let Some(entry) = kv.chunk(i) {
                        let child = entry.child;
                        if !child.is_null() {
                            ctx.retain(child);
                        }
                    }
                }
                Ok(())
            }
            RadixKind::ValueChunk => Ok(()),
            _ => {
                let image = rn::decode(kind, bytes)?;
                match image.counters {
                    Some(counters) => {
                        if !image.term.is_null() {
                            ctx.retain(image.term);
                        }
                        for (r, &counter) in counters.iter().enumerate() {
                            if ctx.rr_retain(counter)? {
                                rn::for_each_in_range(&image, r, |c| ctx.retain(c));
                            }
                        }
                    }
                    None => rn::for_each_child(&image, |c| ctx.retain(c)),
                }
                Ok(())
            }
        }
    }
}

// ── the database, opened for writing ───────────────────────────────────────────

/// `sal::recovery_mode`: what an open does about a store its last owner did not
/// close.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum RecoveryMode {
    /// Decide from the store's `shutdown` record: nothing after a clean close;
    /// after an unclean one [`RecoveryMode::PowerLoss`] when the machine stopped
    /// and the store syncs its commits (`sync_mode` fsync or stronger), else
    /// [`RecoveryMode::AppCrash`].
    #[default]
    None,
    /// Leave the reference counts as they are: stale counts only over-count (a
    /// leak, never a dangling reference). Nothing is walked.
    DeferredCleanup,
    /// The operating system was fine, the process died: the control blocks are
    /// what the process left in the page cache. Reference counts are reset and
    /// counted again from the roots; what no root reaches is freed.
    AppCrash,
    /// The machine stopped: only what a commit flushed is trusted. Sync headers
    /// are validated, unflushed tails cut, roots taken from the newest commit
    /// known, control blocks rebuilt from the segments.
    PowerLoss,
    /// Control blocks rebuilt from the segments, and every reachable object that
    /// carries a checksum checked against it; a mismatch fails the open before
    /// anything is freed.
    FullVerify,
}

/// How a database is opened for writing, beyond its [`RuntimeConfig`].
#[derive(Clone, Copy, Debug)]
pub struct OpenOptions {
    /// What to do about an unclean shutdown ([`RecoveryMode::None`]: decide from
    /// the `shutdown` record).
    pub recovery: RecoveryMode,
    /// Whether the compactor thread runs. Without it the store only grows
    /// (dead space is counted and left where it is), as it did before the
    /// compactor was ported; a tool that wants to compact at a chosen moment
    /// calls [`Database::compact_now`].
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

impl Database {
    /// Opens the database in `dir` for writing (C++ `database::open` with
    /// `create_or_open`, `create_only` or `open_existing`), with the Large
    /// Engine's default configuration.
    pub fn open(dir: impl AsRef<Path>, mode: OpenMode) -> Result<Database> {
        Self::open_with(dir, mode, default_config())
    }
    /// As [`Database::open`], with a configuration (`sync_mode`,
    /// `max_database_size`, `min_free_disk_space`, the checksum switches).
    pub fn open_with(
        dir: impl AsRef<Path>,
        mode: OpenMode,
        cfg: RuntimeConfig,
    ) -> Result<Database> {
        Self::open_with_options(dir, mode, cfg, OpenOptions::default())
    }
    /// As [`Database::open_with`], with the choice of recovery and of whether
    /// the compactor runs.
    ///
    /// A store that its last read-write owner did not close is recovered before
    /// it is used (C++ `recover_before_use`); [`Database::recovery_performed`]
    /// says how.
    pub fn open_with_options(
        dir: impl AsRef<Path>,
        mode: OpenMode,
        cfg: RuntimeConfig,
        options: OpenOptions,
    ) -> Result<Database> {
        let dir = dir.as_ref();
        let sync = SyncType::from_raw(cfg.sync_mode)
            .ok_or_else(|| Error::InvalidArgument("unknown sync_mode".into()))?;
        // prior_shutdown: a store that does not exist yet has no history
        let prior = if dir.join("roots").is_file() {
            sal::shutdown_record::read_state(dir)
        } else {
            sal::shutdown_record::PriorShutdown::Clean
        };
        let mut alloc = Allocator::open_read_write(dir, cfg, mode, Box::new(LargeEngineOps))?;
        // for the health figures: the record says "open" from here on
        alloc.set_prior_shutdown(prior);
        let recovered = recover_before_use(&mut alloc, dir, sync, prior, options.recovery)?;
        // Durable before the first mutation: from here on, a stop without the
        // matching clean record is detected by the next open.
        sal::shutdown_record::mark_open(dir, sync)?;
        let alloc = Arc::new(alloc);
        let threads = if options.compactor {
            Some(Allocator::start_background_threads(&alloc)?)
        } else {
            None
        };
        Ok(Database::from_writer(alloc, threads, sync, recovered))
    }
    /// The recovery this open ran ([`RecoveryMode::None`] when it ran none).
    pub fn recovery_performed(&self) -> RecoveryMode {
        self.recovered
    }

    /// C++ `start_write_session`. Any number of sessions may exist, one per
    /// thread that writes; each root has one writer at a time
    /// ([`WriteSession::start_transaction`]).
    pub fn start_write_session(&self) -> Result<WriteSession<'_>> {
        self.start_session_for(sal::SessionKind::Write)
    }
    /// A session as [`Database::start_write_session`] makes it, that the
    /// store's health figures count as one for `kind`
    /// ([`AllocatorSession::new_of_kind`]): the public interface reads
    /// through sessions of this type too, and has one of its own.
    pub fn start_session_for(&self, kind: sal::SessionKind) -> Result<WriteSession<'_>> {
        let sync = self
            .writer_sync()
            .ok_or_else(|| Error::InvalidArgument("the database is open read-only".into()))?;
        Ok(WriteSession {
            ses: AllocatorSession::new_of_kind(&self.alloc, kind)?,
            sync,
            snapshots: Snapshots::default(),
            scratch: None,
        })
    }

    /// Compacts, on the calling thread, every segment that holds at least
    /// `min_freed` bytes of dead space (0: every segment no session is writing),
    /// and makes the emptied segments reusable. The compactor thread does this
    /// by itself by the configured thresholds; this is for tools and tests.
    pub fn compact_now(&self, min_freed: u32) -> Result<sal::CompactStats> {
        if self.writer_sync().is_none() {
            return Err(Error::InvalidArgument(
                "the database is not open for writing".into(),
            ));
        }
        self.alloc.compact_now(min_freed)
    }

    /// Closes the database: the compactor is stopped, the allocator flushes and
    /// closes its files, then the clean `shutdown` record is written (C++
    /// `clean_close`). Dropping the database does the same and cannot report an
    /// error.
    pub fn close(mut self) -> Result<()> {
        self.close_writer()
    }
}

/// C++ `recover_before_use`: decides from the `shutdown` record and the
/// configuration which recovery to run, and runs it. Nothing else has touched
/// the store yet (no session, no thread).
fn recover_before_use(
    alloc: &mut Allocator,
    dir: &Path,
    sync: SyncType,
    prior: sal::shutdown_record::PriorShutdown,
    requested: RecoveryMode,
) -> Result<RecoveryMode> {
    use sal::shutdown_record::PriorShutdown;
    let durable = sync >= SyncType::Fsync;
    let mut mode = requested;
    if mode == RecoveryMode::None {
        mode = match prior {
            PriorShutdown::Clean => RecoveryMode::None,
            PriorShutdown::SystemStopped if durable => RecoveryMode::PowerLoss,
            _ => RecoveryMode::AppCrash,
        };
    }
    let hooks = sal::RecoveryHooks {
        rebuild_segment_metadata: true,
        fail_on_unresolved: true,
        truncate_unsynced_tails: durable,
    };
    if !matches!(mode, RecoveryMode::None | RecoveryMode::DeferredCleanup) {
        // A recovery rewrites the control blocks. One that fails, or is
        // interrupted, must not leave them half rebuilt behind a record that
        // says "clean" (a full verification asked for on a store that was closed
        // cleanly): the store is marked open before the recovery starts. (The
        // C++ writes the record after the recovery.)
        sal::shutdown_record::mark_open(dir, sync)?;
    }
    match mode {
        RecoveryMode::None | RecoveryMode::DeferredCleanup => {}
        RecoveryMode::AppCrash => {
            if let Err(e) = alloc.reset_reference_counts(&hooks) {
                // The control blocks do not describe the roots, so the page cache
                // was not intact after all. Rebuild from what was flushed instead.
                if requested != RecoveryMode::None || !matches!(e, Error::Recovery(_)) {
                    return Err(e);
                }
                mode = RecoveryMode::PowerLoss;
                alloc.recover_from_power_loss(&hooks)?;
            }
        }
        RecoveryMode::PowerLoss => {
            alloc.recover_from_power_loss(&hooks)?;
        }
        RecoveryMode::FullVerify => {
            alloc.recover(&hooks)?;
        }
    }
    Ok(mode)
}

// ── sessions, snapshots, transactions ──────────────────────────────────────────

/// C++ `write_session`: where transactions come from. One per writing thread
/// (`Send`, not `Sync`).
///
/// What is read through the session (trees, cursors, keys and values) is
/// borrowed from it: it is valid while the session's read lock is held, which
/// the session gives back only in calls that take it mutably.
pub struct WriteSession<'db> {
    ses: AllocatorSession<'db>,
    sync: SyncType,
    /// Roots the live snapshots hold a reference to.
    snapshots: Snapshots,
    /// The root [`WriteSession::tree`] last showed, held until the next call.
    scratch: Option<PtrAddress>,
}

impl<'db> WriteSession<'db> {
    /// The store (limits, statistics).
    pub fn allocator(&self) -> &Allocator {
        self.ses.allocator()
    }
    /// The allocator session (statistics, storage admission by hand).
    pub fn allocator_session(&self) -> &AllocatorSession<'db> {
        &self.ses
    }
    /// Counts `count` operations of kind `op` in this session's row of
    /// `session_ops.bin` ([`AllocatorSession::count_operation`]). The types of
    /// this crate count nothing by themselves: the public interface built on
    /// them (`psitri::engines::big`) says what one of its operations is.
    #[inline(always)]
    pub fn count_operation(&self, op: sal::SessionOperation, count: u64) {
        self.ses.count_operation(op, count);
    }
    /// Counts `bytes` of keys and values handed to the caller of the public
    /// interface in this session's I/O counters
    /// ([`AllocatorSession::count_user_read`]). As with `count_operation`,
    /// the types of this crate count nothing by themselves.
    #[inline(always)]
    pub fn count_user_read(&self, bytes: u64) {
        self.ses.count_user_read(bytes);
    }
    /// Counts `bytes` of keys and values the caller of the public interface
    /// gave in a write that succeeded
    /// ([`AllocatorSession::count_user_write`]).
    #[inline(always)]
    pub fn count_user_write(&self, bytes: u64) {
        self.ses.count_user_write(bytes);
    }

    /// C++ `start_transaction(root)`: a transaction on root `index`, working on
    /// the tree as committed. A root has one transaction at a time: while
    /// another session's transaction is the root's writer this **waits**, as the
    /// C++ does, and starts from what that one published. It is refused
    /// instead ([`Error::InvalidArgument`]) when the root's writer was started
    /// by the calling thread (through another session): that wait would never
    /// end. See [`sal::AllocatorSession::start_transaction`].
    pub fn start_transaction(&mut self, index: u32) -> Result<Transaction<'_, 'db>> {
        self.ses.refresh_read_lock();
        let (root, writer) = self.ses.start_transaction(index)?;
        Ok(Transaction {
            ws: self,
            index,
            root,
            writer: Some(writer),
            failed_inside: false,
            done: false,
        })
    }
    /// [`WriteSession::start_transaction`] without the wait: `Ok(None)` when
    /// another thread's transaction is the root's writer.
    pub fn try_start_transaction(&mut self, index: u32) -> Result<Option<Transaction<'_, 'db>>> {
        self.ses.refresh_read_lock();
        let Some((root, writer)) = self.ses.try_start_transaction(index)? else {
            return Ok(None);
        };
        Ok(Some(Transaction {
            ws: self,
            index,
            root,
            writer: Some(writer),
            failed_inside: false,
            done: false,
        }))
    }

    /// C++ `get_root(index)`: the committed tree of root `index`, held: it reads
    /// the same whatever is written and committed afterwards.
    pub fn get_root(&mut self, index: u32) -> Result<Snapshot> {
        let root = self.ses.get_root(index)?;
        Ok(self.snapshots.register(root))
    }
    /// The tree of a snapshot, for reading (borrowed from the session: readers
    /// end before the next write begins).
    pub fn snapshot_tree(&self, snapshot: &Snapshot) -> Result<Tree<'_>> {
        if !self.snapshots.holds(snapshot) {
            return Err(Error::InvalidArgument(
                "the snapshot is not one of this session's".into(),
            ));
        }
        Ok(Tree::new(self.ses.reader(), snapshot.root_address()))
    }
    /// Gives a snapshot back. When it held the last reference to its tree, the
    /// tree's objects that nothing else reaches are destroyed.
    pub fn release_snapshot(&mut self, snapshot: Snapshot) -> Result<()> {
        self.ses.refresh_read_lock();
        self.snapshots.release(&mut self.ses, snapshot)
    }
    /// The committed tree of root `index`, for reading. It is held (like a
    /// snapshot) until the next call of this function or the end of the session.
    pub fn tree(&mut self, index: u32) -> Result<Tree<'_>> {
        if let Some(old) = self.scratch.take() {
            if !old.is_null() {
                self.ses.release(old)?;
            }
        }
        let root = self.ses.get_root(index)?;
        self.scratch = Some(root);
        Ok(Tree::new(self.ses.reader(), root))
    }
    /// Control blocks in use (`get_total_allocated_objects`).
    pub fn total_allocated_objects(&self) -> u64 {
        self.ses.total_allocated_objects()
    }

    /// Ends the session: releases the snapshots still held and hands the
    /// session's segments over (see [`AllocatorSession::finish`]).
    pub fn finish(mut self) -> Result<()> {
        self.release_all_snapshots()?;
        self.ses.finish_in_place()
    }
    fn release_all_snapshots(&mut self) -> Result<()> {
        let scratch = match self.scratch.take() {
            Some(root) if !root.is_null() => self.ses.release(root),
            _ => Ok(()),
        };
        scratch.and(self.snapshots.release_all(&mut self.ses))
    }
}
impl Drop for WriteSession<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = self.release_all_snapshots();
        }
    }
}

/// C++ `transaction`: the one writer of a root, from `start_transaction` to
/// `commit` or `abort`. Dropping it aborts.
pub struct Transaction<'s, 'db> {
    ws: &'s mut WriteSession<'db>,
    index: u32,
    /// The working root: this transaction owns one reference to it.
    root: PtrAddress,
    /// The root's write mutex (`_write_mutex`), until commit or abort.
    writer: Option<RootWriter<'db>>,
    failed_inside: bool,
    done: bool,
}

impl<'s, 'db> Transaction<'s, 'db> {
    /// The root this transaction writes.
    pub fn root_index(&self) -> u32 {
        self.index
    }
    /// The working tree, for reading (borrowed: readers end before the next write).
    pub fn tree(&self) -> Tree<'_> {
        Tree::new(self.ws.ses.reader(), self.root)
    }
    /// A cursor over the working tree.
    pub fn cursor(&self) -> Cursor<'_> {
        self.tree().cursor()
    }
    /// The value of `key` in the working tree (`None` if absent or a subtree).
    pub fn get(&self, key: &[u8]) -> Result<Option<Cow<'_, [u8]>>> {
        self.tree().get(key)
    }
    /// Whether a write of this transaction failed after it had begun: the
    /// working tree may be half changed and the transaction can only be aborted.
    pub fn must_abort(&self) -> bool {
        self.failed_inside
    }
    /// The working tree as it is now, held like a [`Snapshot`] of a root.
    pub fn snapshot(&mut self) -> Result<Snapshot> {
        if !self.root.is_null() {
            self.ws.ses.retain(self.root)?;
        }
        Ok(self.ws.snapshots.register(self.root))
    }

    /// Runs `op` on the working root under the root-transition discipline
    /// (`mutate_root`): `op` borrows the pre-image and returns the post-image;
    /// when they differ the transaction adopts the new root and gives up its
    /// reference to the old one.
    fn mutate_root(
        &mut self,
        op: impl FnOnce(&mut Writer<'_, 'db>, PtrAddress) -> Result<PtrAddress>,
    ) -> Result<()> {
        if self.failed_inside {
            return Err(Error::InvalidArgument(
                "a write of this transaction failed after it had begun; it can only be aborted"
                    .into(),
            ));
        }
        let pre = self.root;
        // Nothing read before this call is still borrowed (`&mut self`): move
        // the read lock up, so that what the compactor emptied can be reused.
        self.ws.ses.refresh_read_lock();
        let mut w = Writer {
            ses: &mut self.ws.ses,
            descending: false,
        };
        match op(&mut w, pre) {
            Ok(post) => {
                if post != pre {
                    self.root = post;
                    if !pre.is_null() {
                        self.ws.ses.release(pre)?;
                    }
                }
                Ok(())
            }
            Err(e) => {
                self.failed_inside |= w.descending;
                Err(e)
            }
        }
    }

    /// C++ `upsert(key, value)`: stores `value` under `key`, replacing what was
    /// there. Keys are at most 1,024 bytes; values below 4 GiB.
    pub fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.mutate_root(|w, pre| w.upsert_step(pre, key, value, VT_BYTES))
    }
    /// C++ `upsert_typed(key, typenum, token)`: stores a typed value. The bytes
    /// are kept as they are; the type's retain and release hooks do not exist in
    /// this port.
    pub fn upsert_typed(&mut self, key: &[u8], typenum: u16, token: &[u8]) -> Result<()> {
        if token.len() > MAX_TYPED_TOKEN_SIZE {
            return Err(Error::InvalidArgument(format!(
                "a typed value's token is at most {MAX_TYPED_TOKEN_SIZE} bytes"
            )));
        }
        let mut stored = Vec::with_capacity(2 + token.len());
        stored.extend_from_slice(&typenum.to_le_bytes());
        stored.extend_from_slice(token);
        self.mutate_root(|w, pre| w.upsert_step(pre, key, &stored, VT_TYPED))
    }
    /// Stores a nested tree under `key`, built by `fill` (C++ `create_subtree`
    /// followed by upserts into it; the subtree is attached when `fill` returns).
    pub fn create_subtree(
        &mut self,
        key: &[u8],
        fill: impl FnOnce(&mut SubtreeWriter<'_, '_, 'db>) -> Result<()>,
    ) -> Result<()> {
        self.mutate_root(|w, pre| {
            let mut sub = SubtreeWriter {
                w: &mut *w,
                root: NULL_PTR_ADDRESS,
            };
            let filled = fill(&mut sub);
            let sub_root = sub.root;
            let attach = filled.and_then(|()| {
                // the record owns the reference this builder held
                w.upsert_step(pre, key, &sub_root.0.to_le_bytes(), VT_SUBTREE)
            });
            if attach.is_err() && !sub_root.is_null() {
                let _ = w.ses.release(sub_root);
            }
            attach
        })
    }
    /// C++ `remove(key)`: removes `key`. `Ok(true)` if it was there. A key
    /// over 1,024 bytes is an ordinary miss, as a read of one is.
    pub fn remove(&mut self, key: &[u8]) -> Result<bool> {
        let mut removed = false;
        self.mutate_root(|w, pre| {
            let (post, r) = w.remove_step(pre, key)?;
            removed = r;
            Ok(post)
        })?;
        Ok(removed)
    }
    /// C++ `remove_range_counted(lower, upper)`: removes every key in
    /// `[lower, upper)` and returns how many. `upper ==` [`ABOVE_EVERY_KEY`]
    /// means "to the end"; an empty or inverted range removes nothing. All of the
    /// range goes or none of it: when a remove is refused for lack of room the
    /// tree is as it was before the call.
    pub fn remove_range_counted(&mut self, lower: &[u8], upper: &[u8]) -> Result<u64> {
        if self.root.is_null() {
            return Ok(0);
        }
        let unbounded = upper == ABOVE_EVERY_KEY;
        if lower >= upper && !unbounded {
            return Ok(0);
        }
        let mut count = 0u64;
        self.mutate_root(|w, pre| {
            // on_a_copy: the removes are made on a copy of the tree
            w.ses.retain(pre)?;
            let mut cur = pre;
            let result = loop {
                let victim = {
                    let mut c = Tree::new(w.ses.reader(), cur).cursor();
                    let found = if lower.is_empty() {
                        c.seek_begin()
                    } else {
                        c.lower_bound(lower)
                    };
                    match found {
                        Err(e) => break Err(e),
                        Ok(false) => break Ok(()),
                        Ok(true) if !unbounded && c.key() >= upper => break Ok(()),
                        Ok(true) => c.key().to_vec(),
                    }
                };
                match w.remove_step(cur, &victim) {
                    Err(e) => break Err(e),
                    Ok((_, false)) => break Ok(()), // (defensive: the key was just seen)
                    Ok((next, true)) => {
                        if next != cur && cur != pre && !cur.is_null() {
                            if let Err(e) = w.ses.release(cur) {
                                break Err(e);
                            }
                        }
                        cur = next;
                        count += 1;
                        if cur.is_null() {
                            break Ok(());
                        }
                    }
                }
            };
            match result {
                Ok(()) => {
                    w.ses.release(pre)?; // on_a_copy's reference
                    Ok(cur)
                }
                Err(e) => {
                    // What was built so far is this loop's alone; the pre-image
                    // was not touched (it was held): the transaction goes on.
                    if cur != pre && !cur.is_null() {
                        let _ = w.ses.release(cur);
                    }
                    let _ = w.ses.release(pre);
                    w.descending = false;
                    count = 0;
                    Err(e)
                }
            }
        })?;
        Ok(count)
    }

    /// C++ `commit()`: publishes the working tree as the root. What the session
    /// wrote is synced as the database's `sync_mode` says, then the root record is
    /// exchanged.
    pub fn commit(self) -> Result<()> {
        self.commit_versioned().map(|_| ())
    }
    /// [`Transaction::commit`], returning the number of the commit: what
    /// [`crate::ReadSession::snapshot_versioned`] reports for a snapshot of the
    /// root this commit published.
    pub fn commit_versioned(self) -> Result<u64> {
        let sync = self.ws.sync;
        self.commit_versioned_synced(sync)
    }
    /// [`Transaction::commit_versioned`] synced as `sync` says and not as the
    /// database's `sync_mode` does: `SyncType::None` publishes the root with
    /// no flush at all. Such a commit survives the death of the process, not
    /// a power loss, and a later commit that flushes does not make it durable
    /// (C++ `sal/config.hpp`: durability is that of the level each commit was
    /// made with).
    pub fn commit_versioned_synced(mut self, sync: SyncType) -> Result<u64> {
        if self.failed_inside {
            return Err(Error::InvalidArgument(
                "a write of this transaction failed after it had begun; it can only be aborted"
                    .into(),
            ));
        }
        let Some(writer) = self.writer.take() else {
            return Err(Error::InvalidArgument("the transaction has ended".into()));
        };
        self.done = true;
        let (old, version) = self.ws.ses.transaction_commit(writer, self.root, sync)?;
        let released = if old.is_null() {
            Ok(())
        } else {
            self.ws.ses.release(old)
        };
        self.ws.ses.release_read_lock();
        released.map(|()| version)
    }
    /// C++ `abort()`: gives the working tree up; the root is as it was.
    pub fn abort(mut self) -> Result<()> {
        self.abort_impl()
    }
    fn abort_impl(&mut self) -> Result<()> {
        if self.done {
            return Ok(());
        }
        self.done = true;
        let released = if self.root.is_null() {
            Ok(())
        } else {
            self.ws.ses.release(self.root)
        };
        self.writer = None; // transaction_abort: the root's write mutex
        self.ws.ses.release_read_lock();
        released
    }
}
impl Drop for Transaction<'_, '_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = self.abort_impl();
        }
    }
}

/// A nested tree being built ([`Transaction::create_subtree`]).
pub struct SubtreeWriter<'w, 'a, 'db> {
    w: &'w mut Writer<'a, 'db>,
    root: PtrAddress,
}
impl SubtreeWriter<'_, '_, '_> {
    pub fn upsert(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        let pre = self.root;
        let post = self.w.upsert_step(pre, key, value, VT_BYTES)?;
        if post != pre {
            self.root = post;
            if !pre.is_null() {
                self.w.ses.release(pre)?;
            }
        }
        Ok(())
    }
}

// ── the mutating descents ──────────────────────────────────────────────────────

/// The full key of a `key_val_node`, for page compares (C++ `kvres`). A node that
/// cannot be read makes the compare see an empty key and is reported afterwards.
struct KvRes<'a> {
    alloc: Reader<'a>,
    failed: Cell<bool>,
}
impl<'a> KvRes<'a> {
    fn new(alloc: Reader<'a>) -> Self {
        KvRes {
            alloc,
            failed: Cell::new(false),
        }
    }
    fn check(&self) -> Result<()> {
        if self.failed.get() {
            Err(corrupt("an external record's key_val_node cannot be read"))
        } else {
            Ok(())
        }
    }
}
impl KeyResolver for KvRes<'_> {
    fn full_key(&self, addr: PtrAddress) -> &[u8] {
        match self.alloc.resolve(addr).and_then(KeyValNode::open) {
            Ok(kv) => kv.key(),
            Err(_) => {
                self.failed.set(true);
                &[]
            }
        }
    }
}

fn page_bytes<'r>(alloc: Reader<'r>, addr: PtrAddress) -> Result<&'r [u8]> {
    let obj = alloc.resolve(addr)?;
    if obj.header_type() != radix_type_ids::LEAF_PAGE {
        return Err(corrupt("a page was expected where another object is"));
    }
    LeafPage::new(obj.bytes())?;
    if obj.size() > PAGE_BYTES {
        // (a compacted page is smaller, which every copy here allows for)
        return Err(Error::Unsupported(format!(
            "a leaf page of {} bytes: this writer builds pages of {PAGE_BYTES} \
             (the store was written with a larger HEART_PAGE_BYTES)",
            obj.size()
        )));
    }
    Ok(obj.bytes())
}
fn router_image(alloc: Reader<'_>, addr: PtrAddress) -> Result<RouterImage> {
    let obj = alloc.resolve(addr)?;
    let kind = kind_of(obj.header_type())
        .ok_or_else(|| corrupt("an object in the tree is not a node the engine can route"))?;
    rn::decode(kind, obj.bytes())
}

/// `rr_count`, for a caller that holds the allocator borrowed from the session.
fn alloc_rr_count(_: Reader<'_>, ses: &AllocatorSession<'_>, counter: PtrAddress) -> Result<u8> {
    ses.rr_count(counter)
}

/// What a page said to an upsert.
enum PageUpsert {
    /// Stored: the page's address now (the same, or a new page).
    Done(PtrAddress),
    /// The page cannot take the entry even rebuilt. `edge`: halving it would not
    /// help (the key lies outside the page's common prefix, or the page is
    /// empty): the key gets a page of its own.
    Split { edge: bool },
}
struct PageRemove {
    page: PtrAddress,
    removed: bool,
    /// The removed entry was the page's last.
    emptied: bool,
}

/// The engine's write state for one operation: the allocator session, and whether
/// the operation has begun to change things.
struct Writer<'a, 'db> {
    ses: &'a mut AllocatorSession<'db>,
    /// False until admission has returned (`_descending`).
    descending: bool,
}

impl<'a, 'db> Writer<'a, 'db> {
    fn is_page(&self, addr: PtrAddress) -> Result<bool> {
        Ok(self.ses.resolve(addr)?.header_type() == radix_type_ids::LEAF_PAGE)
    }
    fn alloc_router(&mut self, image: &RouterImage, hint: &[PtrAddress]) -> Result<PtrAddress> {
        let addr = self.ses.alloc(
            image.tier.header_type(),
            image.tier.alloc_size(),
            hint,
            |bytes, _| rn::encode(image, bytes),
        )?;
        self.stamp(addr, image)?;
        Ok(addr)
    }
    /// `stamp<N>(a)`: the node's dispatch shape goes into the control block's
    /// user bits (`radix_base::stamp_shape`: how the branch bytes are divided
    /// across cachelines, so that a reader can route without the header line;
    /// a node with a prefix is `r1`, "read the header"). The C++ page model's
    /// lookup does not read the hint; its byte-radix lookup does.
    fn stamp(&mut self, addr: PtrAddress, image: &RouterImage) -> Result<()> {
        let shape = if !image.prefix.is_empty() {
            0 // dispatch_shape::r1
        } else {
            match image.tier {
                rn::Tier::Setlist | rn::Tier::C1(_) => 0,
                rn::Tier::R2 => 1,
                rn::Tier::R4 => 2,
                rn::Tier::Full => 3,
            }
        };
        self.ses.set_cb_type(addr, shape)
    }
    /// A new page built by `build`. The page is an empty page before `build`
    /// runs, so that one `build` gives up on (an error, or a compare that could
    /// not read an external key) is still a page, and is released.
    fn alloc_page(
        &mut self,
        build: impl FnOnce(&mut [u8], Reader<'_>) -> Result<()>,
    ) -> Result<PtrAddress> {
        let mut built = Ok(());
        let page = self
            .ses
            .alloc(radix_type_ids::LEAF_PAGE, PAGE_BYTES, &[], |bytes, rd| {
                lp::build_empty(bytes, &[]);
                built = build(bytes, rd);
                if built.is_err() {
                    lp::build_empty(bytes, &[]);
                }
            })?;
        if let Err(e) = built {
            self.release_quietly(page);
            return Err(e);
        }
        Ok(page)
    }
    fn release_quietly(&mut self, addr: PtrAddress) {
        if !addr.is_null() {
            let _ = self.ses.release(addr);
        }
    }

    // ── values in records of their own ─────────────────────────────────────────

    /// `large_value_detail::plan`: how much of the value goes into the head and
    /// how many continuations follow. (`first_size`, `continuations`, `start_fresh`)
    fn large_value_plan(value_size: u64, key_size: usize, space: u32) -> (u64, usize, bool) {
        fn layout(value_size: u64, key_size: usize, space: u64) -> (u64, usize) {
            let header = (KEY_VAL_HEADER + key_size) as u64;
            if space <= header {
                return (0, 0);
            }
            let available = space - header;
            if value_size <= available {
                return (value_size, 0);
            }
            let net = CHUNK_CAPACITY - CHUNK_ENTRY as u64;
            let count = (value_size - available).div_ceil(net);
            let directory = count * CHUNK_ENTRY as u64;
            if directory >= available {
                return (0, 0);
            }
            (available - directory, count as usize)
        }
        let tail = layout(value_size, key_size, space as u64);
        if tail.0 == value_size && space as usize >= KEY_VAL_HEADER + key_size {
            return (tail.0, tail.1, false);
        }
        let fresh = layout(value_size, key_size, FRESH_ALLOCATION_CAPACITY as u64);
        if tail.0 < MINIMUM_TAIL as u64 {
            return (fresh.0, fresh.1, true);
        }
        if value_size <= SPLIT_THRESHOLD as u64 {
            return (tail.0, tail.1, false);
        }
        if fresh.1 == 0 {
            return (fresh.0, fresh.1, true);
        }
        let score = |p: (u64, usize), skipped: u64| {
            let rest = value_size - p.0;
            let large = (p.0 > SPLIT_THRESHOLD as u64) as u64
                + rest / CHUNK_CAPACITY
                + (rest % CHUNK_CAPACITY > SPLIT_THRESHOLD as u64) as u64;
            (large, p.1 as u64 + 1, skipped)
        };
        if score(fresh, space as u64) < score(tail, 0) {
            (fresh.0, fresh.1, true)
        } else {
            (tail.0, tail.1, false)
        }
    }

    /// `large_value_detail::allocate`: a `key_val_node` holding `key` (empty for a
    /// value-only record) and `value`, in one allocation when it fits what the
    /// active segment has left or a fresh segment, else a head and continuation
    /// chunks. Returns it with one reference, the caller's.
    fn allocate_external(&mut self, key: &[u8], value: &[u8], vtype: u8) -> Result<PtrAddress> {
        if key.len() > MAX_KEY_LEN || value.len() as u64 > MAX_VALUE_SIZE {
            return Err(Error::InvalidArgument(
                "value or key exceeds the external-record limit".into(),
            ));
        }
        let (first_size, continuations, start_fresh) = Self::large_value_plan(
            value.len() as u64,
            key.len(),
            self.ses.current_allocation_capacity(),
        );
        let first_size = first_size as usize;
        if continuations != 0 && vtype != VT_BYTES {
            return Err(corrupt(
                "a typed value or a subtree record cannot be chunked",
            ));
        }
        if continuations > u16::MAX as usize {
            return Err(Error::InvalidArgument(
                "the value has too many chunks".into(),
            ));
        }
        // the directory: where each continuation's bytes begin
        let mut starts = Vec::with_capacity(continuations);
        let mut offset = first_size;
        for _ in 0..continuations {
            starts.push(offset);
            offset += (value.len() - offset).min(CHUNK_CAPACITY as usize);
        }
        if continuations != 0 && offset != value.len() {
            return Err(corrupt("a large value's plan does not cover it"));
        }
        if continuations != 0 && start_fresh {
            self.ses.next_allocation_segment();
        }
        let directory = continuations * CHUNK_ENTRY;
        let size = KEY_VAL_HEADER + key.len() + directory + first_size;
        let head = self.ses.alloc(radix_type_ids::KEY_VAL, size, &[], |b, _| {
            b[16..20].copy_from_slice(&u32::MAX.to_le_bytes()); // _version_history: none
            b[20..24].copy_from_slice(&(value.len() as u32).to_le_bytes());
            b[24..26].copy_from_slice(&(key.len() as u16).to_le_bytes());
            b[26..28].copy_from_slice(&(continuations as u16).to_le_bytes());
            b[28] = vtype;
            let mut at = KEY_VAL_HEADER;
            b[at..at + key.len()].copy_from_slice(key);
            at += key.len();
            for &start in &starts {
                b[at..at + 4].copy_from_slice(&(start as u32).to_le_bytes());
                b[at + 4..at + 8].copy_from_slice(&u32::MAX.to_le_bytes()); // no child yet
                at += CHUNK_ENTRY;
            }
            b[at..at + first_size].copy_from_slice(&value[..first_size]);
        })?;
        // No sync happens until the head is complete, so it stays modifiable where
        // it is while its chunks are allocated (a rollover only finalizes).
        for (i, &start) in starts.iter().enumerate() {
            let end = starts.get(i + 1).copied().unwrap_or(value.len());
            let part = &value[start..end];
            let linked = self
                .ses
                .alloc(
                    radix_type_ids::VALUE_CHUNK,
                    VALUE_CHUNK_HEADER + part.len(),
                    &[],
                    |b, _| {
                        b[16..20].copy_from_slice(&(part.len() as u32).to_le_bytes());
                        b[20..20 + part.len()].copy_from_slice(part);
                    },
                )
                .and_then(|chunk| {
                    let at = KEY_VAL_HEADER + key.len() + i * CHUNK_ENTRY + 4;
                    self.ses.modify(head, |b, _| {
                        b[at..at + 4].copy_from_slice(&chunk.0.to_le_bytes())
                    })
                });
            if let Err(e) = linked {
                self.release_quietly(head);
                return Err(e);
            }
        }
        Ok(head)
    }

    // ── pages ──────────────────────────────────────────────────────────────────

    /// `retain_page_children`: a copy of `page` shares its children; each gets one
    /// more owner, except the record at `skip`.
    fn retain_page_children(&mut self, page: PtrAddress, skip: Option<usize>) -> Result<()> {
        let mut children = Vec::new();
        {
            let p = page_bytes(self.ses.reader(), page)?;
            for i in 0..lp::num_keys(p) {
                if Some(i) == skip {
                    continue;
                }
                let rec = lp::record(p, i);
                if external_value(rec.value_type) {
                    children.push(lp::decode_extern(p, &rec));
                } else if rec.is_subtree() && !rec.subtree_root(p).is_null() {
                    children.push(rec.subtree_root(p));
                }
            }
        }
        for c in children {
            self.ses.retain(c)?;
        }
        Ok(())
    }
    /// Every child of the page `addr` gets one more owner (a page just built from
    /// another's records).
    fn retain_all_children(&mut self, addr: PtrAddress) -> Result<()> {
        self.retain_page_children(addr, None)
    }

    /// `page_apply_upsert`: stores (`key`, `value`) in `page`. In place when the
    /// page is this writer's alone and has room; a verbatim copy with the one
    /// change when it is shared; a rebuild when only a rebuild fits. A value too
    /// large for the page (suffix and value over 128 bytes) goes into a record of
    /// its own, and the key with it when its suffix does not fit the page record.
    fn page_apply_upsert(
        &mut self,
        page: PtrAddress,
        parent_shared: bool,
        key: &[u8],
        value: &[u8],
        vtype: u8,
    ) -> Result<PageUpsert> {
        let shared = parent_shared || self.ses.ref_count(page) > 1;
        // what the page says, before anything is allocated
        let mut ins = InsertOp {
            key,
            value,
            vtype,
            ext: NULL_PTR_ADDRESS,
        };
        let (idx, nkeys, outside_prefix, needs_record, value_only);
        {
            let alloc = self.ses.reader();
            let p = page_bytes(alloc, page)?;
            let res = KvRes::new(alloc);
            let cp = lp::common_prefix(p);
            let ncp = cp.iter().zip(key).take_while(|(a, b)| a == b).count();
            let slen = key.len() - ncp;
            let pay0 = if inline_payload(vtype) {
                value.len()
            } else {
                4
            };
            idx = lp::find(p, key, &res);
            nkeys = lp::num_keys(p);
            outside_prefix = ncp < cp.len();
            let old_type = idx.map(|i| lp::record(p, i).value_type);
            // once external, stays external; a record whose full key is in its
            // node keeps a full-key node
            let old_ext = old_type.is_some_and(external_value);
            let old_full_key = old_type == Some(VT_EXTERN);
            needs_record = old_ext || slen + pay0 > lp::MAX_INLINE_ENTRY;
            value_only = slen <= lp::MAX_SUFFIX_LEN && !old_full_key;
            if needs_record {
                ins.vtype = if value_only { VT_EXTERN_VAL } else { VT_EXTERN };
                ins.value = &[];
                // whether this page has room for the entry is settled before the
                // value is copied, for any address its record may get
                let fits = match idx {
                    Some(i) => {
                        let upd = UpdateOp {
                            index: i,
                            value: &[],
                            vtype: ins.vtype,
                            ext: NULL_PTR_ADDRESS,
                        };
                        lp::can_apply_update(p, &upd, true) || lp::rebuilt_fits_update(p, &upd)
                    }
                    None => lp::can_apply_insert(p, &ins, true) || lp::rebuilt_fits_insert(p, &ins),
                };
                res.check()?;
                if !fits {
                    return Ok(PageUpsert::Split {
                        edge: idx.is_none() && (nkeys == 0 || outside_prefix),
                    });
                }
            }
            res.check()?;
        }
        if needs_record {
            ins.ext = self.allocate_external(if value_only { &[] } else { key }, value, vtype)?;
        }
        let ext = ins.ext;
        let done = self.page_store(page, shared, idx, &ins, nkeys, outside_prefix);
        match done {
            Ok(PageUpsert::Done(p)) => Ok(PageUpsert::Done(p)),
            other => {
                // no page adopted the record that was built for it
                if !ext.is_null() {
                    // (a subtree record must not give up the subtree's root, which
                    // is still the caller's: it dies as plain bytes)
                    if vtype == VT_SUBTREE {
                        let _ = self.ses.modify(ext, |b, _| b[28] = VT_BYTES);
                    }
                    self.release_quietly(ext);
                    if other.is_ok() {
                        return Err(corrupt(
                            "a page found to have room for an external record has none",
                        ));
                    }
                }
                other
            }
        }
    }

    /// The second half of `page_apply_upsert`: the entry (with its record, if it
    /// has one) goes into the page or a successor of it.
    fn page_store(
        &mut self,
        page: PtrAddress,
        shared: bool,
        idx: Option<usize>,
        ins: &InsertOp,
        nkeys: usize,
        outside_prefix: bool,
    ) -> Result<PageUpsert> {
        enum How {
            InPlace,
            Rebuild,
            No,
        }
        match idx {
            Some(i) => {
                let upd = UpdateOp {
                    index: i,
                    value: ins.value,
                    vtype: ins.vtype,
                    ext: ins.ext,
                };
                let (how, old_child) = {
                    let p = page_bytes(self.ses.reader(), page)?;
                    let old = lp::record(p, i);
                    let old_child = if external_value(old.value_type) {
                        lp::decode_extern(p, &old)
                    } else if old.is_subtree() {
                        old.subtree_root(p)
                    } else {
                        NULL_PTR_ADDRESS
                    };
                    let how = if lp::can_apply_update(p, &upd, false) {
                        How::InPlace
                    } else if lp::rebuilt_fits_update(p, &upd) {
                        How::Rebuild
                    } else {
                        How::No
                    };
                    (how, old_child)
                };
                match how {
                    How::InPlace if !shared => {
                        self.ses.modify(page, |b, _| lp::apply_update(b, &upd))?;
                        if !old_child.is_null() {
                            self.ses.release(old_child)?; // the replaced child
                        }
                        Ok(PageUpsert::Done(page))
                    }
                    How::InPlace => {
                        // a verbatim copy and the one change; the old child stays
                        // owned by the page that is left behind
                        let np = self.alloc_page(|b, rd| {
                            lp::build_clone(b, page_bytes(rd, page)?);
                            lp::apply_update(b, &upd);
                            Ok(())
                        })?;
                        self.retain_page_children(page, Some(i))?;
                        Ok(PageUpsert::Done(np))
                    }
                    How::Rebuild => {
                        let np = self.alloc_page(|b, rd| {
                            let res = KvRes::new(rd);
                            lp::build_clone_update(b, page_bytes(rd, page)?, &upd, &res);
                            res.check()
                        })?;
                        self.retain_page_children(page, Some(i))?;
                        Ok(PageUpsert::Done(np))
                    }
                    How::No => Ok(PageUpsert::Split { edge: false }),
                }
            }
            None => {
                let how = {
                    let p = page_bytes(self.ses.reader(), page)?;
                    if lp::can_apply_insert(p, ins, false) {
                        How::InPlace
                    } else if lp::rebuilt_fits_insert(p, ins) {
                        How::Rebuild
                    } else {
                        How::No
                    }
                };
                match how {
                    How::InPlace if !shared => {
                        self.ses.modify(page, |b, rd| {
                            let res = KvRes::new(rd);
                            lp::apply_insert(b, ins, &res);
                            res.check()
                        })??;
                        Ok(PageUpsert::Done(page))
                    }
                    How::InPlace => {
                        let np = self.alloc_page(|b, rd| {
                            let res = KvRes::new(rd);
                            lp::build_clone(b, page_bytes(rd, page)?);
                            lp::apply_insert(b, ins, &res);
                            res.check()
                        })?;
                        self.retain_page_children(page, None)?;
                        Ok(PageUpsert::Done(np))
                    }
                    How::Rebuild => {
                        let np = self.alloc_page(|b, rd| {
                            let res = KvRes::new(rd);
                            lp::build_clone_insert(b, page_bytes(rd, page)?, ins, &res);
                            res.check()
                        })?;
                        self.retain_page_children(page, None)?;
                        Ok(PageUpsert::Done(np))
                    }
                    // A key outside the page's common prefix sorts before or after
                    // everything the page holds, and halving the page does not
                    // help it in. So does a key for an empty page whose old prefix
                    // and divider leave it no room.
                    How::No => Ok(PageUpsert::Split {
                        edge: nkeys == 0 || outside_prefix,
                    }),
                }
            }
        }
    }

    /// `page_apply_remove`. The page's last entry is only reported (`emptied`),
    /// the page left as it is, unless `force_empty`: the caller then drops the
    /// page with its divider. The leftmost page is never dropped, so there the
    /// removal is applied and an empty page stays.
    fn page_apply_remove(
        &mut self,
        page: PtrAddress,
        parent_shared: bool,
        key: &[u8],
        force_empty: bool,
    ) -> Result<PageRemove> {
        let (idx, old_child, emptied) = {
            let alloc = self.ses.reader();
            let p = page_bytes(alloc, page)?;
            let res = KvRes::new(alloc);
            let idx = lp::find(p, key, &res);
            res.check()?;
            let Some(idx) = idx else {
                return Ok(PageRemove {
                    page,
                    removed: false,
                    emptied: false,
                });
            };
            let old = lp::record(p, idx);
            let old_child = if external_value(old.value_type) {
                lp::decode_extern(p, &old)
            } else if old.is_subtree() {
                old.subtree_root(p)
            } else {
                NULL_PTR_ADDRESS
            };
            (idx, old_child, lp::num_keys(p) == 1)
        };
        if emptied && !force_empty {
            return Ok(PageRemove {
                page,
                removed: true,
                emptied,
            });
        }
        let shared = parent_shared || self.ses.ref_count(page) > 1;
        if !shared {
            self.ses.modify(page, |b, _| lp::apply_remove(b, idx))?;
            if !old_child.is_null() {
                self.ses.release(old_child)?;
            }
            return Ok(PageRemove {
                page,
                removed: true,
                emptied,
            });
        }
        // a copy without the entry; the removed entry's child stays owned by the
        // page that is left behind
        let np = self.alloc_page(|b, rd| {
            lp::build_clone(b, page_bytes(rd, page)?);
            lp::apply_remove(b, idx);
            Ok(())
        })?;
        self.retain_page_children(page, Some(idx))?;
        Ok(PageRemove {
            page: np,
            removed: true,
            emptied,
        })
    }

    // ── routers ────────────────────────────────────────────────────────────────

    /// Whether the child under branch `b` of the dense node `image` is shared
    /// with another version of the node (`range_shared`).
    fn range_shared(&self, image: &RouterImage, b: u8) -> Result<bool> {
        match &image.counters {
            Some(counters) => Ok(self.ses.rr_count(counters[range_of(b)])? > 1),
            None => Ok(false),
        }
    }

    /// Makes `new` the content of the router at `addr`, whose content was `old`.
    ///
    /// The caller gives one reference for every child `new` has in a slot where
    /// `old` had another child or none. In place (the router is this writer's
    /// alone, keeps its encoding and has no share counters): the node no longer
    /// names the children `old` had in changed slots, and their references are
    /// released here, or left to the caller when `keep_removed`. Otherwise a new
    /// node is built, which takes a reference of its own on every child it shares
    /// with the old one; the old node keeps all of its references (the caller's
    /// slot swap releases the old node), and with `keep_removed` the caller gets
    /// a reference to each child the new node no longer names.
    ///
    /// Returns the router's address: `addr`, or the new node's.
    fn router_store(
        &mut self,
        addr: PtrAddress,
        shared: bool,
        old: &RouterImage,
        new: &RouterImage,
        keep_removed: bool,
    ) -> Result<PtrAddress> {
        let removed: Vec<PtrAddress> = old
            .slots()
            .filter(|&(slot, child)| new.slot(slot) != Some(child))
            .map(|(_, child)| child)
            .collect();
        let in_place = !shared
            && old.counters.is_none()
            && new.tier == old.tier
            && self.ses.ref_count(addr) == 1;
        if in_place {
            self.ses.modify(addr, |bytes, _| rn::encode(new, bytes))?;
            self.stamp(addr, new)?; // (the prefix may have changed)
            if !keep_removed {
                for c in removed {
                    self.ses.release(c)?;
                }
            }
            return Ok(addr);
        }
        let kept: Vec<PtrAddress> = new
            .slots()
            .filter(|&(slot, child)| old.slot(slot) == Some(child))
            .map(|(_, child)| child)
            .collect();
        for (i, &c) in kept.iter().enumerate() {
            if let Err(e) = self.ses.retain(c) {
                for &undo in &kept[..i] {
                    self.release_quietly(undo);
                }
                return Err(e);
            }
        }
        let na = match self.alloc_router(new, &old.hint()) {
            Ok(na) => na,
            Err(e) => {
                for &undo in &kept {
                    self.release_quietly(undo);
                }
                return Err(e);
            }
        };
        if keep_removed {
            for c in removed {
                self.ses.retain(c)?;
            }
        }
        Ok(na)
    }

    /// Points one existing slot of the router at `addr` to `child` (a reference
    /// the caller gives). The common step of a path copy.
    fn router_repoint(
        &mut self,
        addr: PtrAddress,
        shared: bool,
        old: &RouterImage,
        slot: Option<u8>,
        child: PtrAddress,
    ) -> Result<PtrAddress> {
        let Some(previous) = old.slot(slot) else {
            return Err(corrupt("a divider's path does not exist in the radix"));
        };
        let in_place = !shared && old.counters.is_none() && self.ses.ref_count(addr) == 1;
        if in_place {
            let kind = kind_of(old.tier.header_type()).ok_or_else(|| corrupt("router kind"))?;
            let ok = self
                .ses
                .modify(addr, |bytes, _| rn::repoint(kind, bytes, slot, child))?;
            if !ok {
                return Err(corrupt("a router lost the slot it was read with"));
            }
            self.ses.release(previous)?;
            return Ok(addr);
        }
        let mut new = old.clone();
        new.counters = None;
        match slot {
            None => new.term = child,
            Some(b) => new.set(b, child),
        }
        self.router_store(addr, true, old, &new, false)
    }

    /// `page_path_mut`: follows the divider path `d` from the router `addr` to its
    /// page and runs `op(page, shared)` there. When `op` returns another page, the
    /// slot that named the page is repointed, copying the routers above it that
    /// are shared.
    ///
    /// This is the path of every write, so a router is only looked at here (its
    /// prefix, one slot, its share counter); it is decoded in full only when it
    /// has to be copied.
    fn page_path_mut(
        &mut self,
        addr: PtrAddress,
        d: &[u8],
        depth: usize,
        parent_shared: bool,
        op: &mut dyn FnMut(&mut Self, PtrAddress, bool) -> Result<PtrAddress>,
    ) -> Result<PtrAddress> {
        let shared = parent_shared || self.ses.ref_count(addr) > 1;
        // the slot the path leaves this router by, the child there, and whether a
        // share counter of the C++ covers the slot's range (and is above 1)
        let (kind, slot, child, countered, range_shared) = {
            let alloc = self.ses.reader();
            let (kind, r) = open_router(alloc, addr)?.ok_or_else(|| {
                corrupt("an object in the tree is not a node the engine can route")
            })?;
            let pfx = r.prefix();
            if d.len() < depth + pfx.len() || d[depth..depth + pfx.len()] != *pfx {
                return Err(corrupt(
                    "a divider's path does not match its router's prefix",
                ));
            }
            let depth = depth + pfx.len();
            let counters = match kind {
                RadixKind::BitsetR2 | RadixKind::BitsetR4 | RadixKind::Full => {
                    rn::range_counters(kind, alloc.resolve(addr)?.bytes())
                }
                _ => None,
            };
            if depth == d.len() {
                // the divider's page is this node's term
                let term = r.term();
                if !term.is_pointer() {
                    return Err(corrupt("a divider's path ends at a router without a term"));
                }
                (kind, None, term.as_pointer(), counters.is_some(), false)
            } else {
                let b = d[depth];
                let li = r.lower(b);
                if !(r.valid(li) && r.cell(li) == b as u32 && r.branch(li).is_pointer()) {
                    return Err(corrupt("a divider's path does not exist in the radix"));
                }
                let range_shared = match counters {
                    Some(c) => alloc_rr_count(alloc, self.ses, c[range_of(b)])? > 1,
                    None => false,
                };
                (
                    kind,
                    Some((b, depth)),
                    r.branch(li).as_pointer(),
                    counters.is_some(),
                    range_shared,
                )
            }
        };
        let new_child = match slot {
            None => op(self, child, shared)?,
            Some((_, depth)) => {
                let child_shared = shared || range_shared;
                if self.is_page(child)? {
                    op(self, child, child_shared)?
                } else {
                    self.page_path_mut(child, d, depth + 1, child_shared, op)?
                }
            }
        };
        if new_child == child {
            return Ok(addr);
        }
        let slot = slot.map(|(b, _)| b);
        let repointed = if !shared && !countered && self.ses.ref_count(addr) == 1 {
            // this writer's alone: the slot is overwritten where it is
            self.ses
                .modify(addr, |bytes, _| rn::repoint(kind, bytes, slot, new_child))
                .and_then(|ok| {
                    if ok {
                        self.ses.release(child).map(|()| addr)
                    } else {
                        Err(corrupt("a router lost the slot it was read with"))
                    }
                })
        } else {
            router_image(self.ses.reader(), addr)
                .and_then(|image| self.router_repoint(addr, true, &image, slot, new_child))
        };
        if repointed.is_err() {
            self.release_quietly(new_child);
        }
        repointed
    }

    /// `make_prefix_chain`: single-branch setlists that spell `seg` and end by
    /// branching into `tail` (`seg`'s last byte is the branch byte), each with a
    /// prefix no longer than [`DIVIDER_PREFIX_CAP`]. Takes the caller's reference
    /// to `tail`.
    fn make_prefix_chain(&mut self, seg: &[u8], tail: PtrAddress) -> Result<PtrAddress> {
        let mut node = tail;
        let mut hi = seg.len();
        while hi > 0 {
            let bpos = hi - 1;
            let s = bpos.saturating_sub(DIVIDER_PREFIX_CAP);
            let mut up = RouterImage::setlist(&seg[s..bpos]);
            up.set(seg[bpos], node);
            node = match self.alloc_router(&up, &[]) {
                Ok(a) => a,
                Err(e) => {
                    self.release_quietly(node);
                    return Err(e);
                }
            };
            hi = s;
        }
        Ok(node)
    }

    /// `divider_insert`: adds the divider `d` (all of it spelled from the router
    /// `addr` at `depth`) leading to `page`, whose reference the caller gives.
    /// Returns the router's address after the insert.
    fn divider_insert(
        &mut self,
        addr: PtrAddress,
        d: &[u8],
        depth: usize,
        parent_shared: bool,
        page: PtrAddress,
    ) -> Result<PtrAddress> {
        let shared = parent_shared || self.ses.ref_count(addr) > 1;
        let old = router_image(self.ses.reader(), addr)?;
        let pfx = old.prefix.clone();
        let maxp = pfx.len().min(d.len() - depth);
        let p = d[depth..depth + maxp]
            .iter()
            .zip(&pfx)
            .take_while(|(a, b)| a == b)
            .count();
        if p < pfx.len() {
            return self.divider_prefix_split(addr, shared, &old, d, depth, p, page);
        }
        let depth = depth + pfx.len();
        if depth == d.len() {
            // the divider is this path: the node's term
            if !old.term.is_null() {
                return Err(corrupt("a divider that is inserted is already present"));
            }
            let mut new = old.clone();
            new.term = page;
            return self.router_store(addr, shared, &old, &new, false);
        }
        let b = d[depth];
        let Some(child) = old.find(b) else {
            // a new slot: the page hangs directly under its byte and carries the
            // rest of its divider itself
            let mut new = old.clone();
            new.set(b, page);
            new.retier_after_insert()?;
            return self.router_store(addr, shared, &old, &new, false);
        };
        if self.is_page(child)? {
            // The slot holds a page P with a divider of its own. The new divider
            // shares [path][b] with it and leaves it further on: a router np for
            // the bytes both share, P under the byte where its divider goes on
            // (or as np's term if it ends there), the new page likewise.
            let pdv = lp::divider(page_bytes(self.ses.reader(), child)?).to_vec();
            let ptail = pdv.get(depth + 1..).unwrap_or(&[]);
            let ntail = &d[depth + 1..];
            let cpl = ptail.iter().zip(ntail).take_while(|(a, b)| a == b).count();
            let np_pfx_len = cpl.min(DIVIDER_PREFIX_CAP);
            let np_from = depth + 1 + cpl - np_pfx_len;
            let mut np = RouterImage::setlist(&d[np_from..np_from + np_pfx_len]);
            if cpl == ptail.len() {
                np.term = child;
            } else {
                np.set(ptail[cpl], child);
            }
            let d2 = depth + 1 + cpl;
            if d2 == d.len() {
                if cpl == ptail.len() {
                    return Err(corrupt("a divider that is inserted is already present"));
                }
                np.term = page;
            } else {
                if np.find(d[d2]).is_some() {
                    return Err(corrupt(
                        "two dividers leave their shared prefix by one byte",
                    ));
                }
                np.set(d[d2], page);
            }
            // np names P with a reference of its own; the slot's reference is
            // given up (or stays with the node left behind) when the slot is
            // repointed below
            self.ses.retain(child)?;
            let hint = old.hint();
            let npa = match self.alloc_router(&np, &hint) {
                Ok(a) => a,
                Err(e) => {
                    self.release_quietly(child);
                    return Err(e);
                }
            };
            let drop_np = |w: &mut Self, top: PtrAddress| {
                // (np holds `page`, which stays the caller's when this fails)
                if w.ses.retain(page).is_ok() {
                    w.release_quietly(top);
                }
            };
            let nmid = if cpl > DIVIDER_PREFIX_CAP {
                match self.make_prefix_chain(&d[depth + 1..np_from], npa) {
                    Ok(a) => a,
                    Err(e) => {
                        // (make_prefix_chain released what it had built, np included)
                        let _ = self.ses.retain(page);
                        return Err(e);
                    }
                }
            } else {
                npa
            };
            let mut new = old.clone();
            new.set(b, nmid);
            return match self.router_store(addr, shared, &old, &new, false) {
                Ok(a) => Ok(a),
                Err(e) => {
                    drop_np(self, nmid);
                    Err(e)
                }
            };
        }
        // a router below: the divider goes on there
        let child_shared = shared || self.range_shared(&old, b)?;
        let nc = self.divider_insert(child, d, depth + 1, child_shared, page)?;
        if nc == child {
            return Ok(addr);
        }
        match self.router_repoint(addr, shared, &old, Some(b), nc) {
            Ok(a) => Ok(a),
            Err(e) => {
                // (nc holds `page`, which stays the caller's when this fails)
                if self.ses.retain(page).is_ok() {
                    self.release_quietly(nc);
                }
                Err(e)
            }
        }
    }

    /// `divider_prefix_split`: the divider leaves the router's prefix at byte `p`.
    /// A new parent takes the bytes they share; the router, its prefix shortened,
    /// hangs under the byte where its prefix went on, and the divider's page under
    /// its own byte (or as the parent's term).
    #[allow(clippy::too_many_arguments)]
    fn divider_prefix_split(
        &mut self,
        addr: PtrAddress,
        shared: bool,
        old: &RouterImage,
        d: &[u8],
        depth: usize,
        p: usize,
        page: PtrAddress,
    ) -> Result<PtrAddress> {
        let ob = old.prefix[p];
        let mut demoted = old.clone();
        demoted.prefix = old.prefix[p + 1..].to_vec();
        let dnode = self.router_store(addr, shared, old, &demoted, false)?;
        let np_pfx_len = p.min(DIVIDER_PREFIX_CAP);
        let np_pfx_from = depth + p - np_pfx_len;
        let mut np = RouterImage::setlist(&d[np_pfx_from..np_pfx_from + np_pfx_len]);
        np.set(ob, dnode);
        let d2 = depth + p;
        if d2 == d.len() {
            np.term = page;
        } else {
            np.set(d[d2], page);
        }
        if dnode == addr {
            // demoted in place: np is a second parent until the caller has
            // released its slot's reference to `addr`
            self.ses.retain(dnode)?;
        }
        let npa = match self.alloc_router(&np, &[]) {
            Ok(a) => a,
            Err(e) => {
                self.release_quietly(dnode);
                return Err(e);
            }
        };
        if p <= DIVIDER_PREFIX_CAP {
            return Ok(npa);
        }
        // the shared bytes that did not fit np: a chain above it
        match self.make_prefix_chain(&d[depth..np_pfx_from], npa) {
            Ok(a) => Ok(a),
            Err(e) => {
                let _ = self.ses.retain(page);
                Err(e)
            }
        }
    }

    /// `divider_remove`: takes the divider path `d` and its page out of the radix
    /// under the router `addr`. Returns the router's address after, and whether
    /// the router would be left with neither a branch nor a term: such a router
    /// is not changed; its parent drops it (and with it the page).
    fn divider_remove(
        &mut self,
        addr: PtrAddress,
        d: &[u8],
        depth: usize,
        parent_shared: bool,
    ) -> Result<(PtrAddress, bool)> {
        let shared = parent_shared || self.ses.ref_count(addr) > 1;
        let old = router_image(self.ses.reader(), addr)?;
        if d.len() < depth + old.prefix.len() {
            return Err(corrupt(
                "a divider's path does not match its router's prefix",
            ));
        }
        let depth = depth + old.prefix.len();
        let mut new = old.clone();
        if depth == d.len() {
            if old.term.is_null() {
                return Err(corrupt("a divider's path ends at a router without a term"));
            }
            new.term = NULL_PTR_ADDRESS;
        } else {
            let b = d[depth];
            let child = old
                .find(b)
                .ok_or_else(|| corrupt("a divider's path does not exist in the radix"))?;
            if self.is_page(child)? {
                new.remove(b);
            } else {
                let child_shared = shared || self.range_shared(&old, b)?;
                let (nc, child_emptied) = self.divider_remove(child, d, depth + 1, child_shared)?;
                if child_emptied {
                    new.remove(b);
                } else if nc != child {
                    return match self.router_repoint(addr, shared, &old, Some(b), nc) {
                        Ok(a) => Ok((a, false)),
                        Err(e) => {
                            self.release_quietly(nc);
                            Err(e)
                        }
                    };
                } else {
                    return Ok((addr, false));
                }
            }
        }
        if new.branches.is_empty() && new.term.is_null() {
            return Ok((addr, true));
        }
        new.retier_after_remove();
        Ok((self.router_store(addr, shared, &old, &new, false)?, false))
    }

    /// The divider path of the page that owns `key` under the router `root`
    /// (`route_to_page`'s captured divider): node prefixes and branch bytes, as
    /// far as the routers spell them.
    fn route_path(&self, root: PtrAddress, key: &[u8]) -> Result<Vec<u8>> {
        crate::radix_engine::route_divider(self.ses.reader(), root, key)
    }

    /// `page_split_and_attach`: the page `p` (reached by path `d` under `cur`)
    /// becomes two; the left half takes its slot, the right half is attached at
    /// the split's divider. Returns the working root after.
    fn page_split_and_attach(
        &mut self,
        cur: PtrAddress,
        p: PtrAddress,
        d: &[u8],
    ) -> Result<PtrAddress> {
        // where to cut, each half known to fit before either is built
        let (index, nkeys, left_cp, left_w, right_cp, right_w, divider, own_divider) = {
            let alloc = self.ses.reader();
            let pg = page_bytes(alloc, p)?;
            let n = lp::num_keys(pg);
            if n < 2 {
                return Err(Error::corrupt(format!(
                    "split invariant violated: a page of {n} key(s) cannot take an entry"
                )));
            }
            let res = KvRes::new(alloc);
            let plan = lp::plan_split(pg, &res);
            res.check()?;
            if !plan.ok {
                return Err(Error::corrupt(format!(
                    "no split of a page of {n} keys fits two pages"
                )));
            }
            (
                plan.pos.index,
                n,
                plan.left_cp,
                plan.left_w,
                plan.right_cp,
                plan.right_w,
                plan.pos.divider().to_vec(),
                lp::divider(pg).to_vec(),
            )
        };
        let l = self.alloc_page(|b, rd| {
            let res = KvRes::new(rd);
            let src = page_bytes(rd, p)?;
            lp::build_split(b, src, 0, index, left_cp, left_w, &own_divider, &res);
            res.check()
        })?;
        self.retain_all_children(l)?;
        let r = match self.alloc_page(|b, rd| {
            let res = KvRes::new(rd);
            let src = page_bytes(rd, p)?;
            lp::build_split(b, src, index, nkeys, right_cp, right_w, &divider, &res);
            res.check()
        }) {
            Ok(r) => r,
            Err(e) => {
                self.release_quietly(l);
                return Err(e);
            }
        };
        self.retain_all_children(r)?;
        if cur == p {
            // the root is the page: a radix grows above it, the left half under ""
            let mut top = RouterImage::setlist(&[]);
            top.term = l;
            let top_addr = self.alloc_router(&top, &[])?;
            let nr = self.divider_insert(top_addr, &divider, 0, false, r)?;
            if nr != top_addr {
                self.ses.release(top_addr)?;
            }
            return Ok(nr);
        }
        // (a) the page's slot takes the left half, (b) the new divider the right
        let mut left = Some(l);
        let c2 = self.page_path_mut(cur, d, 0, false, &mut |_, pgp, _| {
            if pgp != p {
                return Err(corrupt("the page to split is not where its path leads"));
            }
            left.take()
                .ok_or_else(|| corrupt("a split's left half was stored twice"))
        })?;
        let c3 = self.divider_insert(c2, &divider, 0, false, r)?;
        if c3 != c2 && c2 != cur {
            self.ses.release(c2)?; // the generation step (a) made
        }
        Ok(c3)
    }

    /// `page_edge_split`: the key gets a page of its own. Above the page: the new
    /// page is attached at the shortest separator between the page's last key and
    /// the key. Below: the new page takes the page's slot and divider, and the
    /// page is rebuilt under a new divider and attached there. An empty page is
    /// replaced. Returns the working root with the key stored.
    #[allow(clippy::too_many_arguments)]
    fn page_edge_split(
        &mut self,
        cur: PtrAddress,
        p: PtrAddress,
        d: &[u8],
        key: &[u8],
        value: &[u8],
        vtype: u8,
    ) -> Result<PtrAddress> {
        #[derive(PartialEq)]
        enum Side {
            Empty,
            Above,
            Below,
        }
        let (side, sp_divider, own_divider) = {
            let alloc = self.ses.reader();
            let pg = page_bytes(alloc, p)?;
            let own = lp::divider(pg).to_vec();
            if lp::num_keys(pg) == 0 {
                (Side::Empty, Vec::new(), own)
            } else {
                let cp = lp::common_prefix(pg);
                let ncp = cp.iter().zip(key).take_while(|(a, b)| a == b).count();
                if ncp >= cp.len() {
                    return Err(corrupt(
                        "a key inside its page's prefix was sent to a page of its own",
                    ));
                }
                let res = KvRes::new(alloc);
                let above = ncp < key.len() && key[ncp] > cp[ncp];
                let sp = if above {
                    lp::divider_above(pg, key, &res)
                } else {
                    lp::divider_below(pg, key, &res)
                };
                res.check()?;
                if !above && !lp::redivided_fits(pg, sp.divider()) {
                    return Err(corrupt("a page does not fit under its new divider"));
                }
                (
                    if above { Side::Above } else { Side::Below },
                    sp.divider().to_vec(),
                    own,
                )
            }
        };
        // the key's page: empty, reached through its divider, then the insert
        let fresh_div: &[u8] = if side == Side::Above {
            &sp_divider
        } else {
            &own_divider
        };
        let fresh = self.alloc_page(|b, _| {
            lp::build_empty(b, fresh_div);
            Ok(())
        })?;
        match self.page_apply_upsert(fresh, false, key, value, vtype) {
            Ok(PageUpsert::Done(a)) if a == fresh => {}
            Ok(_) => {
                self.release_quietly(fresh);
                return Err(Error::corrupt(format!(
                    "a key of {} bytes does not fit a page of its own",
                    key.len()
                )));
            }
            Err(e) => {
                self.release_quietly(fresh);
                return Err(e);
            }
        }
        // below: the page again, under its new divider; it shares the children
        let mut moved = NULL_PTR_ADDRESS;
        if side == Side::Below {
            moved = self.alloc_page(|b, rd| {
                lp::build_redivide(b, page_bytes(rd, p)?, &sp_divider);
                Ok(())
            })?;
            self.retain_all_children(moved)?;
        }
        let in_slot = if side == Side::Above { p } else { fresh };
        let attached = match side {
            Side::Above => fresh,
            Side::Below => moved,
            Side::Empty => NULL_PTR_ADDRESS,
        };
        if cur == p {
            if side == Side::Empty {
                return Ok(fresh);
            }
            // a radix above: the "" divider leads to the slot's page
            if side == Side::Above {
                self.ses.retain(p)?; // the new root holds the page itself
            }
            let mut top = RouterImage::setlist(&[]);
            top.term = in_slot;
            let top_addr = self.alloc_router(&top, &[])?;
            let nr = self.divider_insert(top_addr, &sp_divider, 0, false, attached)?;
            if nr != top_addr {
                self.ses.release(top_addr)?;
            }
            return Ok(nr);
        }
        let mut c2 = cur;
        if side != Side::Above {
            // the key's page takes the old page's slot
            let mut give = Some(fresh);
            c2 = self.page_path_mut(cur, d, 0, false, &mut |_, pgp, _| {
                if pgp != p {
                    return Err(corrupt("the page to replace is not where its path leads"));
                }
                give.take()
                    .ok_or_else(|| corrupt("a page was stored twice"))
            })?;
            if side == Side::Empty {
                return Ok(c2);
            }
        }
        let c3 = self.divider_insert(c2, &sp_divider, 0, false, attached)?;
        if c3 != c2 && c2 != cur {
            self.ses.release(c2)?;
        }
        Ok(c3)
    }

    /// `upsert_step` / `page_upsert_step`: the tree under `root` with
    /// (`key`, `value`) stored. Borrows `root` (the caller owns the pre-image)
    /// and returns the post-image root.
    fn upsert_step(
        &mut self,
        root: PtrAddress,
        key: &[u8],
        value: &[u8],
        vtype: u8,
    ) -> Result<PtrAddress> {
        self.descending = false;
        if value.len() as u64 > MAX_VALUE_SIZE {
            return Err(Error::InvalidArgument(
                "the value exceeds the maximum value size".into(),
            ));
        }
        if key.len() > MAX_KEY_LEN {
            return Err(Error::InvalidArgument(format!(
                "key exceeds max_key_len ({MAX_KEY_LEN} bytes)"
            )));
        }
        // before anything is changed: or storage_full
        self.ses
            .ensure_write_space(WRITE_PATH_BUDGET + value.len() as u64)?;
        self.descending = true;
        if root.is_null() {
            // the first write: the tree is one page
            let page = self.alloc_page(|_, _| Ok(()))?;
            return match self.page_apply_upsert(page, false, key, value, vtype) {
                Ok(PageUpsert::Done(a)) => {
                    if a != page {
                        self.ses.release(page)?;
                    }
                    Ok(a)
                }
                Ok(PageUpsert::Split { .. }) => {
                    self.release_quietly(page);
                    Err(corrupt("a fresh page does not fit one entry"))
                }
                Err(e) => {
                    self.release_quietly(page);
                    Err(e)
                }
            };
        }
        let mut cur = root; // borrowed; a generation a split pass made is this loop's
        for _pass in 0..512 {
            let mut split: Option<(PtrAddress, bool)> = None;
            let mut d = Vec::new();
            let nxt = if self.is_page(cur)? {
                match self.page_apply_upsert(cur, false, key, value, vtype)? {
                    PageUpsert::Done(a) => a,
                    PageUpsert::Split { edge } => {
                        split = Some((cur, edge));
                        cur
                    }
                }
            } else {
                d = self.route_path(cur, key)?;
                self.page_path_mut(cur, &d, 0, false, &mut |w, pg, sh| match w
                    .page_apply_upsert(pg, sh, key, value, vtype)?
                {
                    PageUpsert::Done(a) => Ok(a),
                    PageUpsert::Split { edge } => {
                        split = Some((pg, edge));
                        Ok(pg)
                    }
                })?
            };
            let next = match split {
                None => {
                    if nxt != cur && cur != root {
                        self.ses.release(cur)?; // the generation the insert replaced
                    }
                    return Ok(nxt);
                }
                Some((p, true)) => {
                    let done = self.page_edge_split(cur, p, &d, key, value, vtype)?;
                    if done != cur && cur != root {
                        self.ses.release(cur)?;
                    }
                    return Ok(done);
                }
                Some((p, false)) => self.page_split_and_attach(cur, p, &d)?,
            };
            if next != cur && cur != root {
                self.ses.release(cur)?;
            }
            cur = next;
        }
        if cur != root {
            self.release_quietly(cur);
        }
        Err(Error::corrupt(format!(
            "page split did not converge after 512 passes (key {} bytes)",
            key.len()
        )))
    }

    /// `page_collapse_root`: a root router that holds nothing but its "" term is
    /// the tree of one page; an empty page is the empty tree.
    fn page_collapse_root(&mut self, cur: PtrAddress, borrowed: PtrAddress) -> Result<PtrAddress> {
        if cur.is_null() || self.is_page(cur)? {
            return Ok(cur);
        }
        let image = router_image(self.ses.reader(), cur)?;
        if image.term.is_null() || !image.branches.is_empty() {
            return Ok(cur);
        }
        let page = image.term;
        self.ses.retain(page)?; // the root slot's claim; the dying router's balances
        if cur != borrowed {
            self.ses.release(cur)?;
        }
        if lp::num_keys(page_bytes(self.ses.reader(), page)?) == 0 {
            self.ses.release(page)?;
            return Ok(NULL_PTR_ADDRESS);
        }
        Ok(page)
    }

    /// `remove_step` / `page_remove_step`: the tree under `root` without `key`,
    /// and whether the key was there. An emptied page drops out of the radix with
    /// its divider; the leftmost page stays, empty, while other pages remain.
    fn remove_step(&mut self, root: PtrAddress, key: &[u8]) -> Result<(PtrAddress, bool)> {
        self.descending = false;
        // "reading or removing such a key is an ordinary miss"
        // (docs/api/reference.md): no key over the limit is ever stored
        if key.len() > MAX_KEY_LEN || root.is_null() {
            return Ok((root, false));
        }
        // a remove may use the part of the reserve kept for removes
        self.ses.use_reserve(true);
        let admitted = self.ses.ensure_write_space(WRITE_PATH_BUDGET);
        self.ses.use_reserve(false);
        admitted?;
        self.descending = true;
        if self.is_page(root)? {
            let r = self.page_apply_remove(root, false, key, false)?;
            if !r.removed {
                return Ok((root, false));
            }
            if r.emptied {
                return Ok((NULL_PTR_ADDRESS, true)); // the caller releases the pre-image
            }
            return Ok((r.page, true));
        }
        let d = self.route_path(root, key)?;
        let leftmost = d.is_empty();
        let mut removed = false;
        let mut emptied = false;
        let nr = self.page_path_mut(root, &d, 0, false, &mut |w, pg, sh| {
            let r = w.page_apply_remove(pg, sh, key, leftmost)?;
            removed = r.removed;
            emptied = r.emptied;
            Ok(r.page)
        })?;
        if !removed || !emptied {
            return Ok((nr, removed));
        }
        if leftmost {
            return Ok((self.page_collapse_root(nr, root)?, true));
        }
        // a page that is not the leftmost was left as it is: its divider goes
        let (n2, root_emptied) = self.divider_remove(nr, &d, 0, false)?;
        if root_emptied {
            return Err(corrupt("the radix root lost its \"\" term"));
        }
        if n2 != nr && nr != root {
            self.ses.release(nr)?;
        }
        Ok((self.page_collapse_root(n2, root)?, true))
    }
}

// (used by the range bookkeeping of dense nodes; kept for the constant's sake)
const _: () = assert!(RANGE_COUNT == 16);
