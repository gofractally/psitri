# Rust port: notes for review

Kept while the port is worked on unattended (from 2026-12-02). Newest
decisions and open points first within each section. The plan is
`rust_port_plan.md`.

The port was made in three passes, and each section below is in three layers, newest
first: **the third pass** (the two lines of work merged, the public interface put on
threads, the gaps the node listed closed), **the second pass** in two worktrees at once
("Steps 4 and 7 and recovery": threads, the compactor and recovery in `rust/sal` and
`rust/sal_art_ref`; "Steps 3 and 8": the engine traits, `rust/psitri` and the
transaction layer, on the single-threaded engine), and **the first** (the reader, then
the writer). An older layer is left as it was written; where a newer one changed what
it says, the older one says so at its head. For the state now, read the first block of
each section, the status table, and the last two sections (what the psibase node calls,
and what the node crates must change).

## Decisions made without you (please check)

The merge, threads in the public interface, and the node's gaps (2026-12-02, third
pass). `origin/main` (`5b3c56cf`: `rust/adb`, `rust/psitri`, written against the
single-threaded engine) was merged into `rust-port` (`000b5514`: sessions on threads,
the compactor, recovery), and `rust/psitri` was put on the threaded engine. The two
blocks below this one are those two worktrees' own, left as they wrote them; where this
pass changed what they say, it is said here and marked there.

- **The merge commit builds and holds the port** (`d6cb1310`): the three textual
  conflicts (this file: both sides kept, then made one document in the last commit;
  the generator: both sets of modes; `sal_art_ref/src/lib.rs`: both sets of
  re-exports) and, in the same commit, what `main` added ported to the interfaces of
  the threaded engine, because a merge that does not compile is of no use to anyone
  bisecting. The tests and the smaller items are the commit after it.
- **Every handle of `psitri::big` holds an `Arc`; each session owns one `sal_art_ref`
  session, behind a mutex.** `Database`, `WriteSession`, `ReadSession`, `Tree`,
  `SharedTree`, `Cursor` and `WriteTransaction` are `Send + Sync` (asserted at compile
  time in `engines/big.rs` and by doc tests on `psitri::Engine`). The mutex is not
  there to make sessions shareable for speed (one thread at a time is inside a
  session, as in C++); it is what lets a session's handles be `Send` at all: a tree, a
  cursor and a transaction of one session are separate values that all reach the
  session, and Rust cannot know that they travel together. The price is one
  uncontended lock per call. The table "Threads" at the top of `engines/big.rs` gives
  the Rust form of each sharing pattern of `psitriStorage.cpp`; in short: share or
  clone the `Database`; one `WriteSession` per writing thread (it can be made on one
  thread and used on another); one `ReadSession` per reading thread; `SharedTree`
  between threads; `SerializedNativeAccess` is not needed for safety (a session
  serializes its own calls), only where a *sequence* of calls must not be interleaved.
- **A `Transaction` is not `Send`.** It holds its root's write lock from
  `start_transaction` to `commit`, and the lock remembers the thread that took it, so
  that a thread that asks for a root it is writing is refused instead of waiting for
  itself. The C++ transaction is bound to its thread too, silently (it locks a
  `std::mutex`, which must be unlocked by the thread that locked it).
  `DeltaTransaction<BigEngine>` holds one and is therefore not `Send` either;
  `WriteTransaction` (the editor of a tree in no root) holds no lock and is.
- **A second writer on a root waits, as in the C++; `try_` refuses.**
  `WriteSession::start_transaction`, `Transaction::open_root` and
  `WriteSession::set_root` wait while a transaction of *another thread* is the root's
  writer; `try_start_transaction` and `try_open_root` answer
  `Error::InvalidArgument` instead. **The rule that keeps one thread from waiting for
  itself silently:** when the root's writer is a transaction the calling thread
  started (through any session), the call fails at once, also the waiting form. What
  is left to the caller, as in C++: two threads that each hold one root and ask for
  the other's (open additional roots in ascending order). While it waits a call holds
  nothing: not its session, not a read lock (it sleeps on a counter of "a root's
  writer has ended", with a bound of 50 ms on each sleep, so that a missed wake-up
  would be a delay and not a hang).
- **For that, `sal`'s per-root write lock is no longer a `std::sync::Mutex`**
  (`RootWriteLock`: the holder's thread under a mutex, and a condition variable).
  `RootWriter` is not a lock guard and is `Send`, which is what lets a session that
  has transactions open move between threads. `AllocatorSession::start_transaction`
  and `sal_art_ref::WriteSession::start_transaction` **wait now** (the second pass
  decided "refused"; the node relies on the wait), with the same exception for the
  calling thread; `try_start_transaction` is the old behaviour and returns
  `Ok(None)` for "busy".
- **`unsafe` in `psitri`: one expression** (`engines/owned_session.rs`, 125 lines with
  its comments; the crate is `#![deny(unsafe_code)]` with that module allowed). A
  session borrows its database, and so does a transaction kept between calls (it
  holds the root's lock, which borrows the allocator); a handle without a lifetime
  has to own both. The module keeps the database in an `Arc` beside the session,
  makes the `&'static Database` the session borrows from it, and gives access to the
  session only through `with(|state| ..)` whose closure must work for every lifetime:
  nothing that borrows the database can be returned or stored outside. The
  alternative was to give `sal::AllocatorSession` an `Arc<Allocator>`, which would
  have changed every signature of `rust/sal` that the other two crates' tests use.
  `sal_art_ref` is still `#![forbid(unsafe_code)]`.
- **A tree owns one reference to its root on the control block; the database, not a
  session, remembers it.** A `Tree` is that reference plus the session it reads
  through; a `SharedTree` is the reference alone, so it is copied, moved and dropped
  on any thread with no session (the C++ `shared_tree`). Copies share the one
  reference (an `Arc`; the C++ takes a reference per copy). The last copy dropped
  gives the reference back **on the dropping thread**: through its own session when
  it is a tree or a cursor of a session that is free at that moment (the usual case,
  a reader dropping what it read), and otherwise (a `SharedTree`, which has no
  session, or a session that is in a call) through an auxiliary session the database
  owns, under a mutex. The C++ posts it to its release thread; there is none here,
  so a thread that drops the last copy of a large tree destroys it itself, and
  threads that drop last copies of shared trees take turns. `close()` gives back
  every reference that is still held, which is why the database keeps a list of
  them (in 16 parts by thread, so that readers that take and drop a root per read do
  not meet at one lock; the numbers are in the status table).
  For this `sal_art_ref/radix_engine_mut/handles.rs` now deals in references the
  caller owns (`root_held`, `retain_root`, `release_root`, a root read through any
  session's `reader()`), where the first version registered a `Snapshot` in the one
  session: see that file's documentation for what a caller must keep to.
- **`Tree` and `SharedTree` are two types** (in `main` the second was an alias of the
  first). Had they stayed one, a tree kept by the node for a long time would keep the
  *session* it came from, and so one of the allocator's 64 session slots, for as long.
  It costs the node three one-line changes (the list is at the end of this file).
- **Reads go through the handle's session and hold its read lock for the length of
  one call**, as a C++ call does. Nothing read outlives the call (values are copied,
  or lent to a callback), so an idle session, tree or cursor holds no lock and does
  not delay the compactor's reuse of segments: the caveat of the second pass ("a
  cursor that is kept keeps the lock") is about `sal_art_ref`'s own cursors and does
  not reach the public interface. A `Cursor` is still a tree and a key with entries
  read ahead (now in one buffer, see the status table for what that bought).
- **Inside a read's callback**: a write through the same session is refused with an
  error (the C++ says "do not"); a read through it is served by the auxiliary session;
  a read of a *transaction* of that session is refused (it needs the session); one
  level deeper everything is refused. Handles may be dropped anywhere: a tree's
  reference goes back at once or with the next release, a transaction dropped inside
  a callback of its own session is aborted by the session's next call.
- **`Database::close()`** ends every session (a call that is under way on another
  thread finishes first), gives up every tree still held, stops and joins the
  compactor, closes, and writes the clean record; handles still about answer with an
  error. It is refused while a transaction or an editor is open. Dropping the last
  handle of any kind does the same without the report.
- **Recovery is `Database::open`'s, with the C++ default.** A read-write open of a
  store its last owner did not close recovers it as `recover_before_use` decides
  (`app_crash` when the process stopped, `power_loss` when the machine stopped and
  commits are synced); `Database::open_with(dir, mode, &config, OpenOptions {
  recovery, compactor })` is the C++ fourth argument (`RecoveryMode::{None,
  DeferredCleanup, AppCrash, PowerLoss, FullVerify}`); `recovery_performed()` reports.
  A read-only open of such a store is refused, as in C++.
- **`checksum_on_commit` is passed through** (it worked in `rust/sal` since the
  second pass; `main` could not reach it).
- **`storage_full` is `Error::StorageFull(Box<StorageFull>)`** with the C++ fields
  (`what`, `which`, `limit_bytes`, `size_bytes`, `disk_free_bytes`,
  `disk_margin_bytes`, `os_error`); `Error::storage_full()` gives them,
  `psitri::is_storage_full` is unchanged. The message and the numbers are built as
  `throw_storage_full` builds them. A refusal for control blocks (their files cannot
  grow) has `which = DiskSpace` and zeros, as the C++ `colo_alloc` throws it.
- **`usage()` is `sal::StorageUsage` with the C++ `storage_usage` fields**, on a
  database opened read-only too. Two are always 0 (`refusals_inside_writes`,
  `background_deferrals`: not counted here). Four are not in the C++ struct and were
  kept because code uses them: `configured_bytes`, `free_segments` (the first names of
  `min(max_database_size, address space)` and `available_segments`), `room_segments`
  (what admission counts as growable: the reserve may use as much of the disk margin
  as it is large; `growable_segments` is the C++ `(limit - size) / segment`), and
  `allocated_objects`. **A read-only open reports the limits its opener gave**, not
  the stored ones, and the address space a writer with those limits would reserve:
  that is what the C++ does, found by asking it (`--usage <db> ro`).
- **The compactor runs under `psitri::big`**, started by `open` and stopped and joined
  by `close` or the last handle's drop (`OpenOptions::compactor: false` for tools and
  for tests that want exact sizes; `Database::compact_now`). **The threshold follows
  the pinned-cache configuration**: `compact_pinned_unused_threshold_mb` (4 MiB) when
  `max_pinned_cache_size_mb` is not 0, `compact_unpinned_unused_threshold_mb` (16
  MiB) when it is 0. The second pass applied the pinned threshold to everything; but
  the C++ pins nothing when the cache is configured to 0 (`max_count > 0` in
  `provider_prepare_segment`), and that is the node's configuration. `enable_read_cache`,
  `read_cache_window_sec` and the size of the pinned cache are stored in the header
  for a C++ owner and otherwise do nothing: nothing is `mlock`ed or promoted here.
- **A read session takes its allocator session at its first read**, not when it is
  made (the node keeps a pool of 32; the store has 64 slots, of which the database's
  auxiliary session and the compactor's take one each).
- **`sal_art_ref::Transaction::remove` of a key over 1,024 bytes is a miss** now
  (`docs/api/reference.md`); `psitri::big` no longer answers for it.
- **`DeltaTransaction::try_commit(&mut self)`**: a commit whose writes are refused for
  a full store leaves the transaction as it was, to be committed again, changed or
  aborted, as the C++ `commit()` that throws does. `commit(self)` still ends the
  transaction either way.
- **Commit numbers are visible in the public interface** (not in the C++ one):
  `Transaction::commit_versioned`, `WriteSession::set_root_versioned`,
  `get_root_versioned` on both sessions. The stress test needs them to say which
  commit a reader is looking at.
- **The compactor's copy is made behind the allocation position and published whole**
  (`AllocatorSession::reserve_for_copy`, `publish_reserved`), where the C++, and this
  port until now, write the copy's header and advance the position first and the
  content afterwards. The header carries the live object's address and sequence; a
  process that dies before the content is there leaves it in front of bytes that are
  not the object, in the newest segment. An app-crash recovery keeps the control
  blocks (which point at the original) and does not look at segments, so everything
  reads correctly; a later rebuild of the control blocks from the segments
  (`full_verify`) takes, of two copies of one sequence, the one in the newer segment.
  This is how the kill test of the public interface failed once in about 330 kills
  (the C++ `--verify` read a page of zeros after its `full_verify`, on a store both
  had read correctly before it). See the mismatches for what this says about the C++.
- **The tests' generator runner tries again when the generator cannot lock a file**,
  for up to three seconds, on exactly that failure. A store this process has just
  closed can be locked for an instant longer: see the mismatches.
- **The generator grew two modes**, in functions of their own after `recover_foreign`:
  `--fill` (write a store until a write is refused; print the `storage_full` fields)
  and `--usage` (open and print `usage()`).
- **No new dependency. Stable Rust only.** ThreadSanitizer was not run: no nightly
  toolchain is installed (`rustup toolchain list`: `stable-aarch64-apple-darwin`,
  `1.100.0-aarch64-apple-darwin`) and none was installed.
- **The node crates were tried in a copy** (`/tmp/psitri-node-check`: the node's
  `rust/` without `target/`, the path of the `psitri` dependency changed to this
  worktree, the sibling directories it refers to linked). Nothing under
  `/Users/dlarimer/psibase-rust-node` or `/Users/dlarimer/psitri-rust-api` was
  changed. What the node side has to change is the last section of this file.


Steps 4 and 7, and the recovery half of step 5 (2026-12-02, second pass): readers
beside a writer, the compactor, crash recovery. (Changed by the third pass, above, and
left as written: "`start_transaction` does not wait for the root's writer as the C++
does: it is refused" (it waits now); "A transaction is not `Send` (it holds the root's
write mutex)" (the engine's is `Send` now, the public interface's is not, by choice);
"The compactor applies the pinned threshold to every segment" (only when a pinned cache
is configured); in the API entry, the signatures of `handles.rs`, which did not exist
in this worktree.)

- **The allocator is shared by reference; a session belongs to a thread.**
  `sal::Allocator` is `Sync`; `AllocatorSession<'a>` holds `&'a Allocator` and is
  `Send` but not `Sync` (its read-lock state is a `Cell`). The engine's `Database`
  is `Sync` and holds the allocator in an `Arc` whose only other owner is the
  compactor thread; `close` stops the thread and then has the allocator
  exclusively (`Arc::get_mut`). Sessions borrow the database, so the borrow
  checker rules out a session that outlives `close`. A transaction is not `Send`
  (it holds the root's write mutex). The claims are compile-time assertions in
  `sal/src/lib.rs` and `sal_art_ref/src/radix_engine.rs`.
- **Keys and values are not copied: the caller holds the read lock by holding the
  borrow.** A session takes its read lock at the first read after it was given
  back (`AllocatorSession::reader()`, a `&self` call) and gives it back only in
  calls that take the session mutably (`release_read_lock`, `refresh_read_lock`,
  the end of the session; in the engine: `ReadSession::snapshot`,
  `release_snapshot`, `refresh`, every write of a transaction, `commit`, `abort`).
  Everything read (objects, trees, cursors, keys, values) borrows the session
  shared, so none of it is alive when the lock goes. The C++ takes and gives the
  lock per operation; here **a cursor or a value that is kept keeps the lock**,
  and a session that sits on its lock delays the reuse of segments the compactor
  has emptied (not the compaction). A long scan should call `refresh` between
  steps where it holds nothing; a read-only transaction that only calls `get`
  never does. Not measured how long that takes to matter (the queue of emptied
  segments holds 1,024, 32 GiB).
- **Reading goes through `sal::Reader`, and `Reader::resolve` is a safe function
  whose soundness rests on the engine's reference protocol.** A `Reader` is
  `&Allocator` plus the permission to dereference: given by a session (with the
  lock) or by a store opened read-only. The read lock covers "the segment is
  reused under the slice". It does not cover "another session changes the object
  in place": that cannot happen for an address read from a tree the session holds
  a reference to (an object is changed in place only by its single owner on a
  path only it holds), but an address made up from a number may name an object
  another session is building. Making `resolve` `unsafe` would have moved every
  read of `sal_art_ref` into `unsafe` blocks; it is `#![forbid(unsafe_code)]`
  still. The rule is written at `Reader::resolve`. **This is the one place where
  safe code can cause a data race**, by passing an address it did not read from
  the tree.
- **API changes this forced** (the other worker's crates will meet them):
  `Allocator::resolve` is gone (`Reader::resolve`; `Allocator::read_only_reader()`
  for a store opened read-only); node code takes `Reader<'a>` where it took
  `&'a Allocator`; `Database::root()` works only on a database opened read-only;
  `Database::start_write_session` takes `&self`; `WriteSession::snapshot_tree`
  returns `Result` (a snapshot of another session is refused, not read);
  `WriteSession::tree` takes `&mut self` and holds a reference to what it shows
  until its next call; `Snapshot` moved to `radix_engine`; `ReadSession` is no
  longer `Copy` and, on a database opened for writing, has `snapshot`,
  `snapshot_versioned`, `snapshot_tree`, `release_snapshot`, `refresh`, `finish`
  (its allocator session is taken at the first snapshot, which is where "all 64
  sessions are in use" is reported). New: `Transaction::commit_versioned`,
  `Database::open_with_options` (`OpenOptions { recovery, compactor }`),
  `Database::recovery_performed`, `Database::compact_now`, `RecoveryMode`.
- **Root publication is the C++'s: two process-local locks per root.**
  `get_root` loads the record and retains what it names under the root's
  reader-writer lock, shared (`_root_object_mutex`); a commit exchanges the
  record under it, exclusive; so the exchange cannot come between the load and
  the retain. A root has one transaction at a time (`_write_mutex`).
  **`start_transaction` does not wait for the root's writer as the C++ does: it
  is refused** (`Error::InvalidArgument`), so that a thread that starts a second
  transaction on a root it is writing gets an error and not a wait for itself.
- **Four atomic operations are SeqCst where the C++ has weaker orders**: the
  reader's lock (`fetch_add`), the load of a control block, the compactor's
  `cas_move`, and the provider's load of the read locks. A reader stores its lock
  and then loads the control block; the compactor stores the control block and
  later the provider loads the locks. With release/acquire only, both loads can
  miss the other side's store on arm64 (store buffering); with all four in one
  order they cannot. The loads are the same instructions as before (`ldar` on
  arm64, `mov` on x86-64); the lock's add is `ldaddal` where it was `ldaddl`.
  In the C++ the distance between the move and the pop is long (the rest of the
  segment, a sync, a queue), so this is a difference in the argument, not an
  observed failure.
- **A snapshot released on a reader thread destroys what it was the last owner
  of on that thread**, before `release_snapshot` returns. The C++ marks read
  sessions `defer_destroy` and hands such releases to its release thread; there
  is no release thread here. The last reference is dropped with the read lock
  held, as in C++ (`AllocatorSession::release`).
- **No provider thread: segments are prepared when they are asked for, under a
  mutex.** A session that needs a segment takes the free one of the lowest
  number, or grows the file, in `Allocator::take_segment`; the same call (and the
  compactor, between segments) takes segments back from the read-lock queue once
  no session that held its lock when they were queued still holds it
  (`available_to_pop`, as in C++). The free set stays in process memory; in the
  files a free segment is still "state word free, footer says nothing allocated".
  Promises exist now (`claim_segments` / `_seg_promised`): the segments a write
  was admitted for are not taken by the compactor or another session.
- **No hole is punched.** A recycled segment keeps its blocks (what the C++ does
  on a store that cannot grow) and is the next to be reused; the file shrinks
  only at close, by its free tail. Recovery's `rebuild_segment_metadata` does not
  punch either.
- **The compactor applies the pinned threshold to every segment.** Nothing is
  `mlock`ed here, so no segment is "pinned"; the C++ uses that flag to choose
  between `compact_pinned_unused_threshold_mb` (4 MiB) and
  `compact_unpinned_unused_threshold_mb` (16 MiB), and its writers allocate into
  pinned segments by default. Using 4 MiB for all is what a C++ owner does to
  what its writers wrote, and is what makes the size comparison come out
  (status table). `compact_deadest_segments` (a store that cannot grow) is
  ported; `compactor_promote_rcache_data` is not.
- **One compaction at a time** (a mutex): the compactor thread and
  `Database::compact_now` (for tools and tests: every segment with at least so
  much dead space, on the calling thread) cannot walk the same segment.
- **A compacted page is measured, not predicted.** `leaf_page::compact_size`
  predicts the size of the rebuilt page from its counts; here the page is rebuilt
  into a scratch buffer and its size taken, and `compact_to` copies that image
  (one rebuild per page). The content is `init_from`'s, as the C++'s; the size
  can be smaller than the C++'s prediction, never larger than the page. A page
  whose rebuild panics (the page code stops that way where the C++ aborts) is
  copied as it is.
- **The compactor writes checksums**, as the C++ with its default configuration:
  the object checksum into every copy (`update_checksum_on_compact`), the sync
  header's checksum over what it wrote (`checksum_on_compact`); it verifies an
  object that has one before it moves it (`validate_checksum_on_compact`) and on
  a mismatch leaves the object, does not recycle its segment and makes
  `start_transaction` refuse (`corruption_detected`). So stores the Rust owned
  now carry checksums on what was compacted. A writer's commit writes the sync
  checksum when `checksum_on_commit` is set. `update_checksum_on_upsert` and
  `update_checksum_on_modify` are accepted and do nothing (the C++ reads neither).
- **XXH3 comes from `xxhash-rust` 0.8.21, pinned (`=0.8.21`), feature `xxh3` only,
  no default features.** Reason: the two checksums of the format are
  `XXH3_64bits`; the C++ `--verify` (full_verify) and `--verify-power-loss`
  accept what the Rust wrote with it, and refuse a flipped bit. `libc` and this
  are the only dependencies.
- **The dispatch hint in the control block is set by the engine**, where the C++
  sets it (`stamp<N>`: at node construction and when a node is re-encoded in
  place): 0 for setlists, window routers and any node with a prefix, 1/2/3 for
  `bitset_r2`/`bitset_r4`/`full_radix` without one. Not at allocation or
  compaction in SAL: the C++ does not either (a move keeps the bits; recovery
  zeroes them, there and here). The C++ page-model lookup does not read the
  hint; its byte-radix lookup does.
- **`sync_mode` fsync now calls `fsync(2)`**, as the C++ `durable_fsync`. Until
  this pass it called `File::sync_all`, which on macOS is `F_FULLFSYNC`: stronger
  than the mode promises, and at a few commits a second. `sync_type::full` is
  `F_FULLFSYNC` as before. **This makes a Rust `fsync` commit on macOS as weak as
  a C++ one** (the drive's cache is not flushed).
- **Recovery is the C++'s three, chosen as it chooses** (`recover_before_use`):
  from the `shutdown` record and the boot session, `app_crash` when the process
  stopped and the system did not, `power_loss` when the system stopped and the
  store syncs its commits (else `app_crash`), or what `OpenOptions::recovery`
  asks. Hooks as the Large Engine sets them: segment metadata rebuilt, failure on
  an unresolved reference, unsynced tails cut when the store is durable. The walk
  is a loop over a work list (the C++ recurses); what an object owns is the
  engine's `ObjectTypeOps::recovery_walk`, which tallies a dense C++ node's share
  counters as `recovery_walk_dense` does.
- **Two things recovery does that the C++ does not.** (1) The store is marked
  open *before* a recovery starts, so that one that fails or is interrupted
  (a `full_verify` asked for on a cleanly closed store that finds a bad checksum)
  does not leave half-rebuilt control blocks behind a record that says clean.
  (2) `app_crash` makes a root record whole whose exchange was interrupted (the
  number and check word of the next commit, the tree of the last): it gets the
  last commit's number back, so that the number a reader is told is the number
  of the commit that published the tree it gets.
- **The generator grew two modes**, in functions of their own after
  `bench_write`: `--crash-writer` (the deterministic crash workload, each commit
  acknowledged in a log with `fsync`, until killed) and `--recover` (open
  read-write with a named recovery, check against an expected file, close).
- **Three changes for speed** (profile and numbers in the status table): a write
  whose session already holds the promise of the segments it may need asks
  nothing more (before, every write made in the last quarter of a segment asked
  the filesystem how full it is: a `statvfs` per insert); the clock that ages
  allocations is read once in 64 allocations (the C++ reads a counter a thread
  advances each millisecond); the compactor rebuilds a page once, not twice. No
  bounds check on data read from the mapping was removed.

Steps 3 and 8 (2026-12-02): the engine traits (`rust/adb`), the public interface with the
Large Engine behind it (`rust/psitri`), and the transaction layer. Written in a second
worktree (branch `rust-port-api`) while threads, the compactor and recovery were worked on
in another; the blocks headed "Steps 3 and 8" in the sections below are this worktree's.
(Replaced by the third pass, above, and left as written: "Handles are owned and
reference-counted ... its one `sal_art_ref` write session" and what follows from it (one
thread, `Rc`); "One `unsafe` block pair" (it is one expression now, and does something
else); "A second transaction on a root that has one open is an error, not a wait"; "The
store closes when the last handle of any kind is dropped" (still so, but `close()` now
also ends other threads' sessions); "`shared_tree` is `Tree`"; "A `commit` that fails ends
the transaction" (`try_commit` keeps it); "`psitri::Error` is `sal::Error` ... the C++
fields are not there"; "Removing a key over 1,024 bytes is a miss in `psitri::big`" (in
the engine now); "Tests that the C++ runs on a second thread run on the same thread".
What it says of the cursor, of the traits, of `DeltaStore`, `MergedCursor` and the
transactions, of range reads and of the generator stands.)

- **Handles are owned and reference-counted; a database opened for writing owns its one
  `sal_art_ref` write session.** `sal_art_ref` gives a session that borrows the database
  mutably, a transaction that borrows the session, and trees and cursors that borrow
  whichever they read. The C++ interface and the node hold all of these side by side
  (`delta_transaction` keeps the engine's transaction *and* a snapshot of the root as
  committed; a cursor stays valid while its transaction is written to; the node keeps
  trees in long-lived structures). A lifetime-borrowed trait surface cannot express the
  first of these at all, so `psitri::big::{Database, WriteSession, ReadSession,
  Transaction, WriteTransaction, Tree, Cursor}` are handles on one shared core (`Rc`),
  like the C++ `shared_ptr`s. Every "write session" is a handle on the same underlying
  session; a transaction keeps its working root apart from the session between calls
  (the new `sal_art_ref::DetachedTransaction`). The consequences you may not want: **one
  thread** (nothing is `Send`), and see the next two points. This is the part to redo
  when `sal_art_ref` has sessions that can be shared and cursors that can be held beside
  a writer; the traits have no lifetimes in them, so an `Arc`-based engine fits them
  unchanged.
- **One `unsafe` block pair in `psitri`** (`engines/owned_session.rs`, 94 lines; the
  crate is `#![deny(unsafe_code)]` with that module allowed): the database is kept in a
  heap allocation behind a raw pointer, the session borrows it for as long as the pair
  lives, and the allocation is freed only after the session has ended. It relies on
  nothing but `WriteSession<'db>` borrowing `&'db mut Database`. The alternative without
  `unsafe` was a self-referencing-struct crate (a dependency) or the lifetime-borrowed
  surface above.
- **A cursor is a tree and a key, with read-ahead.** `big::Cursor` holds a reference to
  its tree's root (so it is a snapshot, as the contract says) and the key it is on, not
  a place in a page: that is what makes it safe to hold while the store is written,
  without reader locks. A seek is one descent and takes the entry's value along when it
  is at most 512 bytes; a run of `next` or `prev` finds the key again and reads a batch
  of entries ahead (4, doubling to 64). The first version found its key on every step
  and scanned at about 70 times the cost of `sal_art_ref`'s cursor; with read-ahead it
  is about twice (the smoke numbers are under "How to run"). A value longer than 512
  bytes read at a cursor's position costs a second descent. A value read lends the
  bytes to a callback straight from the mapping (no copy when the value or the range
  lies in one allocation and was not taken along).
- **A second transaction on a root that has one open is an error, not a wait**
  (`Error::InvalidArgument`): on one thread the wait would never end
  (`docs/api/operations.md` says as much). Transactions on different roots can be open
  together. A write from inside a read's callback is refused the same way (the C++
  says "do not"); a handle dropped inside a callback is released at the next write.
- **The store closes when the last handle of any kind is dropped**, or at
  `Database::close()`, which reports errors and is refused while a transaction is
  open; handles that are still about answer with an error afterwards. (The C++:
  sessions keep the store open, trees and cursors must be destroyed first.)
- **Copies of a `big::Tree` share one reference to the root** (the C++ takes one per
  copy, and throws at the reference ceiling when copying). `Tree::default()` is the
  unattached empty tree of `set_root({})`.
- **`shared_tree` is `Tree`** (a type alias; `adopt` and `share` convert in name only)
  until there are threads to hand it between.
- **Multi-root transactions are made in the interface**: `open_root(i)` starts a second
  detached transaction, and `commit` publishes the roots one after another in ascending
  order. That is the C++ contract ("not promised atomic"), but here a failure at the
  second root leaves the first published.
- **The traits (`rust/adb`).** One trait per C++ concept, C++ names; what changed shape
  is tabulated in the crate documentation. The calls that were mine to make:
  - errors are an associated `Error` type per role, tied together by `KvEngine`;
  - the concepts that only add requirements (`openable_engine`, `range_engine`,
    `shared_snapshot`, `tree_snapshots`, `psitri::engine`, `psitri::range_engine`) are
    traits with a blanket implementation, so they are *satisfied*, like a concept, and
    `ConfigFor<E>` / `SnapshotFor<E>` are projections like the C++ aliases;
  - `get(key)` / `get_with(key, callback)`, `value()` / `get_value(callback)`, and
    `get_range`, `get_range_with`, `value_range`, `get_value_range` for the overloads
    with offset and length;
  - `commit(self)` and `abort(self)` consume the transaction;
  - `KvWriter` (`upsert`, `remove`) has no C++ concept: it is the unconstrained `Target`
    of `apply_to`;
  - `RangeReader` (`&self`: transactions, snapshots, editors) and `RangeCursor`
    (`&mut self`) are separate, where C++ `range_cursor` refines `range_reader`,
    because a cursor's point read may move it;
  - `MultiRootTransaction` names the tree type its handles exchange;
  - typed values have their traits (`StorableType`, `AnyValue`, `TypedValues`), which
    nothing implements yet (no hooks in `sal_art_ref`).
- **`DeltaStore` is a different data structure from the C++ `delta_store`**: a
  persistent AVL tree with reference-counted nodes instead of an adaptive radix tree in
  one arena. Same operations, same order, same results (held to a model, and to the
  C++ by the differential test); a write changes a node in place when nothing else can
  reach it and copies it otherwise, which is the C++ copy-on-write sequence number
  decided per node. What differs: a view or a mark *owns* what it shows (valid after
  `clear`, where the C++ forbids use; `Send + Sync`), a `Mark` is a handle and not two
  integers (the node's `delta::mark {root, size}` has to hold one), `bytes()` is a count
  of what was allocated since the last `clear` and `bytes_held()` its high-water mark
  (there is no region), the 4 GiB limit per store is gone, and the pool
  (`PooledDeltaStore`) saves next to nothing. No ART was ported and no dependency
  added. **Speed was not compared with the C++.**
- **`MergedCursor`, `TransientTransaction`, `DeltaTransaction` are ports member by
  member** (the private names are the C++ ones), including `remove_range`'s two paths
  and the reset of the cached reader before the engine's range removal (`bbd3c41c`).
  Their own refusals are `TxError::{KeyTooLong, ValueTooLarge, SavepointOrder}` beside
  `TxError::Engine(e)`; reads and cursors fail only with the engine's error.
- **A `commit` that fails ends the transaction** (it was consumed). In C++ a
  `delta_transaction::commit()` that throws `storage_full` while applying leaves a
  transaction that can be aborted or committed again; here it is aborted. Nothing is
  published either way.
- **`psitri::Error` is `sal::Error`**, so `storage_full` is `Error::StorageFull { what }`
  (`psitri::is_storage_full`): the C++ fields (`which`, `limit_bytes`, `size_bytes`,
  `disk_free_bytes`, `disk_margin_bytes`) are not there, because `sal` does not carry
  them and `rust/sal` was not mine to change.
- **`psitri::OpenMode` is its own enum** (`sal::OpenMode` has no `ReadOnly`);
  `big::Config` wraps `sal::RuntimeConfig` with the Large Engine's defaults and
  dereferences to it.
- **Removing a key over 1,024 bytes is a miss in `psitri::big`** (`docs/api/reference.md`:
  "reading or removing such a key is an ordinary miss"); see the mismatch below.
- **Range reads were added to `sal_art_ref`** (`Tree::get_range`, `Cursor::value_range`,
  `Cursor::get_range`, `value_size`): a range in one allocation is borrowed, a range
  that crosses allocations is assembled, exactly its bytes, and only the chunks it
  intersects are read (the directory is searched).
- **Additions to existing files of `sal_art_ref` are four lines each in two files plus
  the re-exports**; the code is in two new child modules (which is what lets it reach
  the private fields without making anything `pub(crate)`). The full list is under
  "How to run".
- **The generator's new mode is in a file of its own** (`rust/interop/cpp/delta_script.hpp`);
  `psitri_interop_gen.cpp` gained an include, one `if` in `main` and four lines of the
  usage comment. `build.sh` gained the `art` include directory (which
  `<psitri/transactions.hpp>` needs) and rebuilds the generator's object when that
  header is newer.
- **Tests that the C++ runs on a second thread run on the same thread** (a read session
  checking the root while a delta transaction is open; four "parallel" transient
  transactions run one after another). Listed per case at the top of each test file.
- **No new dependencies.**

Steps 5 and 6 without the compactor and without recovery (2026-12-02): the writer.
(Replaced by the pass above, and left as written: "One session at a time",
"The control block's 6 user bits are left 0", "No checksums are written", "An
unclean store is refused for writing too", the "no promises" of "Admission",
the signatures in the API entry, and the list of files in "`unsafe` is in `sal`
only", to which `compactor.rs` (the copy's destination slice), `recovery.rs`
(the bytes a sync checksum covers) and `segment_thread.rs` (casts between
atomics of one size) are added.)

- **One session at a time, and it holds the allocator mutably.** `sal::AllocatorSession<'a>`
  owns `&'a mut Allocator`; `sal_art_ref::WriteSession<'db>` borrows the `Database`
  mutably. That is what makes handing out object bytes sound without reader locks:
  a read borrows the session shared (every slice is gone before the next write), a
  write hands its closure the bytes of exactly one object mutably
  (`alloc(type, size, hint, |bytes, reader|)`, `modify(address, |bytes, reader|)`)
  and a reader for all the others, which refuses the object being changed. The
  consequence you may not want: no reader beside the writer, in the same process or
  another (the exclusive `flock` keeps other processes out; that part is the C++'s
  own rule). Cursors and trees are borrowed from the session or transaction and
  cannot be held across a write. Snapshots are handles (`Snapshot`) that the session
  registers and that are read through it (`snapshot_tree`).
- **The atomics are kept anyway**, at the C++ addresses and with its bit layouts:
  control blocks (`fetch_add`/`fetch_sub`/CAS as in `control_block.hpp`), the free
  maps and counters of `ptrs/` and `iref/`, `segment_meta` (state word, freed
  space, age), the footers' `_alloc_pos` and `_first_writable_page`, the root
  records, the session's free-session bit and its read-lock word (taken around a
  release cascade, as in C++). Plain (unaligned) stores are used only where the
  C++ has plain members (the rest of the footer, the sync headers).
- **`unsafe` is in `sal` only** (`sal_art_ref` is still `#![forbid(unsafe_code)]`):
  `mapping.rs` (`MemRegion`: the one place that turns an offset of a mapping into
  an atomic, an unaligned load or store, or a slice; `MappingRw`), `block_allocator.rs`
  (`mmap`/`mprotect`/`msync`/`fcntl`), `allocator.rs` (the object slice of
  `resolve`, `statvfs`, `clock_gettime`), `allocator_session.rs` (the two `&mut [u8]`
  of `alloc` and `modify`, and `modify`'s copy), `control_block_alloc.rs` (the cast
  of an `AtomicU64` to the transparent `ControlBlock`), `shutdown_record.rs`
  (`sysctlbyname`), `segment.rs` (`sysconf`). Each has its safety comment. The
  invariant all of it rests on is written at `MemRegion`: the bookkeeping words are
  never covered by a slice; object bytes are only handed out under the borrow rule
  above.
- **Leaf pages are a transcription; routers are not.** `leaf_page_mut.rs` is
  `leaf_page.hpp`'s write half function by function (`init_from`, the in-place
  `apply`s, `can_apply`, `rebuilt_fits`, `plan_split`, `separator`,
  `divider_above`/`below`, `validate_invariants`), because the C++ applies its
  in-place operations to verbatim copies of pages the Rust built: capacity in
  fours, the prefix-width rule, the cacheline index, the 16-slot address block
  and the dead-byte count have to be exactly its own. Routers are decoded into a
  value (`RouterImage`: prefix, term, branches), changed, and encoded again
  (`radix_nodes_mut.rs`), in the same node when the encoding stays and into a new
  one when it changes; a slot that only changes its child is overwritten where it
  is. The encodings chosen follow `grow_and_set` and `maybe_downgrade` (setlist
  to the narrowest window that fits, else `bitset_r2`, `bitset_r4`, `full_radix`;
  from a window or `bitset_r2` to `bitset_r4` then `full_radix`; down at 14, 40
  and 87 branches), a window router keeps the base it was made with, and a prefix
  is never longer than 65 bytes (`divider_prefix_cap`).
- **Dense routers written here have no share counters** (`range_ctrs::region ==
  no_region`); they own each child with a reference, which the C++ supports
  everywhere (its "un-countered" fallback in `clone`, `destroy` and the recovery
  walk). The `iref/` pool is therefore only read and released: a C++ node with
  counters is destroyed by the C++ protocol (a share given back per range, the
  range's branches released by the last owner), a child under a range whose
  counter is above 1 is treated as shared, and when such a node needs a slot
  changed it is replaced by an un-countered copy that takes a reference on every
  child (the C++'s own path for a counter that is saturated). No counter is ever
  allocated by the Rust.
- **The control block's 6 user bits are left 0** on everything the Rust
  allocates: the C++ documents 0 (`dispatch_shape::r1`) as the safe default
  (read the header cacheline), and its recovery leaves the same. The C++ read
  path is correct on such nodes and skips its "route without reading the header"
  shortcut for them.
- **No checksums are written** (object checksum 0, sync checksum 0), which is
  the C++ default configuration (`checksum_on_commit` and
  `update_checksum_on_upsert` off). A session refuses to start when either is on.
  No XXH3 dependency was added; `libc` is still the only one. An object the C++
  compactor gave a checksum loses it when the Rust moves or changes it (the
  header's checksum is cleared, as `modify_guard` does).
- **The release cascade is a loop over a work list**, finished before `release`
  returns. The C++ recurses with a budget of 256 and hands the rest to its
  release thread; there is no such thread here, and a recursion as deep as a tree
  is not something to run on a caller's stack.
- **A control block is taken next to a hint if one is free there, else the next
  free one after the last one given** (the C++ picks a random cacheline of the
  emptiest zone, to keep threads apart). Addresses are denser; nothing depends on
  which address an object gets.
- **Admission is the C++ rule without its machinery.** `ensure_write_space(bytes)`
  asks for `write_path_budget` (8 MiB) plus the value, before anything is
  changed: the session's segment has the room, or `segments_for(bytes)` segments
  must exist or be addable while the reserve of the operation's role stays (4
  segments for a write, 2 for a remove, as `claim_segments`), and they are added
  to the file on the spot (`F_PREALLOCATE` / `fallocate`, so that "no space" is
  reported there). There are no promises, no provider thread to wait for, and the
  C++ `_grow_refused` state is replaced by asking the same arithmetic again. A
  segment opened for a remove out of the reserve is not used by ordinary writes
  while the store cannot give them one.
- **`storage_full` is an error value returned by the one reservation at the top
  of a mutation; beneath it the code has no "full" outcome**, as the plan
  proposed. Checked for every path: an upsert admits `write_path_budget` plus its
  value, which covers the path copies, the pages of up to 512 split passes, the
  external record and, for a value larger than a segment, every chunk
  (`segments_for`); a remove admits the budget as a remove. Nothing was found
  that can outgrow it. Three calls admit more than once, and each is whole or
  nothing all the same: `remove_range_counted` (once per key; the pre-image is
  held, so a refusal at the n-th key puts the tree back), `create_subtree` (once
  per key of the subtree, which is detached until it is attached; a refusal
  drops the subtree and leaves the transaction as it was) and the attach itself.
  This answers the plan's first open question for the Rust writer; it was not
  re-derived for the C++.
- **A write that fails after admission marks the transaction** (`must_abort`),
  as the C++ does; `commit` then refuses. `remove_range_counted` holds the
  pre-image for the length of the range (the C++ `on_a_copy`), so a refusal in
  the middle leaves the transaction as it was.
- **An unclean store is refused for writing too** (`Error::NotCleanlyClosed`):
  recovery is not ported. `Database::open` writes `state=open` before the first
  mutation and `state=clean` after the allocator has closed (also when the
  database is dropped; not when the thread is unwinding from a panic).
- **`Database::open` / `open_with` / `start_write_session` / `close`**,
  `WriteSession::{start_transaction, get_root, snapshot_tree, release_snapshot,
  tree, finish}`, `Transaction::{upsert, upsert_typed, create_subtree, remove,
  remove_range_counted, get, tree, cursor, snapshot, commit, abort, must_abort}`.
  `remove` returns whether the key was there (the C++ returns the old size or
  -1). `ABOVE_EVERY_KEY` is the C++ `max_key`.
- **The generator grew six modes** (`--verify`, `--verify-power-loss`,
  `--check`, `--continue`, `--bench-write`, `--fresh-header`); see "How to run".
  `--verify` is the definition of "the C++ accepts it" used everywhere below: the
  store read as written through a read-only open, read again after
  `recovery_mode::full_verify`, and the number of objects allocated before the
  recovery equal to the number reachable after it (no leak, no short count).

Steps 1 and 2 (2026-12-01):

- **Two crates, not a separate layout crate.** `rust/sal` and `rust/sal_art_ref`
  each hold their library's layouts and its read side, one module per C++ header
  (`alloc_header.rs`, `control_block.rs`, `leaf_page.rs`, `radix_nodes.rs`, ...).
  The plan's step 1 says "layout crate, no behaviour"; a third crate would have
  split each header's struct from its accessors. `adb` and `psitri` are not
  started (step 3).
- **Nodes are borrowed slices with checked accessors, not `&Struct` into the
  mapping.** Each fixed header exists as a `repr(C)` / `repr(C, packed)` struct
  with the C++ field names and compile-time size and offset assertions, but it
  is used only for `offset_of!` and unaligned copies. A node view
  (`LeafPage`, `SetlistU8`, `BitsetC1`, `BitsetRN`, `FullRadix`, `KeyValNode`)
  is the object's bytes plus what its constructor checked. Consequence:
  `sal_art_ref` is `#![forbid(unsafe_code)]`; all `unsafe` is in `sal`
  (`pod.rs`: one unaligned read; `mapping.rs`: `flock`, `mmap`, the slice over
  the mapping, `madvise`, `munmap`, `Send`/`Sync`; and the `unsafe impl Pod`
  of the integer types and of four all-integer structs).
- **Every address and offset is checked, on the hot path too.** `resolve`
  checks: the address has a control block, its reference count is not 0, the
  object's header is inside `segs`, its size is a non-zero multiple of 128 and
  ends inside its segment's object area, and the header carries the address
  asked for. Node constructors check that the columns, counts and tail strings
  lie inside the node; records are checked as they are read; a path longer than
  a key can be is an error (this also stops a cycle). Nothing was made a
  `debug_assert`: with the checks in, point reads are within noise of the C++
  on the smoke runs below, so there was nothing to buy back.
- **Only the stamp of the target's own cache-line layout is accepted**, as in
  C++ (128-byte lines on arm64, 64 on x86-64). Both `allocator_state` layouts
  are mirrored and every `SAL_PIN_LAYOUT` number is asserted for both on every
  target. The files the reader actually uses (`segs`, `ptrs/zone.bin`, `roots`)
  do not appear to depend on the line size, so reading the other layout is
  probably a one-line change; it was not tried (no such store to test with).
- **A read-only open refuses a store that was not closed cleanly**, by the
  `shutdown` record, as the C++ read-only open does. It also refuses a store
  whose `types.bin` names an object type that is not the Large Engine's.
- **Files are opened `O_RDONLY`, mapped `PROT_READ` + `MAP_SHARED`, with a shared
  `flock` on each** (`header`, `roots`, `segs`, `ptrs/header.bin`,
  `ptrs/zone.bin`, `ptrs/free_list.bin`). The C++ read-only open maps the control
  files copy-on-write because its readers still bump reference counts and lock
  slots; this reader takes no reference and no reader lock (the store is
  closed and the lock keeps writers out), so nothing is written anywhere.
  `iref/` and `session_ops.bin` are not opened.
- **Values and keys are borrowed from the mapping** for the lifetime of the
  `Database` (`Cow::Borrowed`); only a chunked value is assembled
  (`Cow::Owned`). That is sound only because nothing writes the store; with
  step 4 a value read has to hold a reader lock or copy.
- **API shape.** `Database::open_read_only(dir)`, `start_read_session()`,
  `ReadSession::create_cursor(root)` / `get_root(root)`, `Tree::get` /
  `get_any` / `is_subtree` / `get_subtree` / `cursor` / `stats`,
  `Cursor::seek_begin` / `seek_last` / `lower_bound` / `upper_bound` / `find` /
  `next` / `prev` / `key` / `value` / `value_any` / `subtree`. Positioning
  returns `Result<bool>` (true = on an entry). `upper_bound` is the C++ one: the
  last key `<=` the argument. `get` of a subtree is `None` and of a typed value
  is `Err(InvalidType)`, as in C++ (not found / `invalid_type`).
- **Dependencies: `libc` only** (`mmap`, `flock`, `madvise`). No `memmap2`, no
  SIMD: the page's fingerprint scan is an 8-bytes-at-a-time word trick in safe
  code and the prefix-column search is a binary search (the C++ uses its SIMD
  helpers and the page header's sample of the column; same results).
- **The descent is generic over a trait (`RouterOps`) and instantiated per node
  type**, the node type switched on once per hop (`with_router!`), as the plan
  proposes for `if constexpr` on the node type. The first version switched per
  call and was measurably slower.
- **The interop generator compiles the SAL sources itself**
  (`rust/interop/cpp/build.sh`, no CMake target): it needs only the `ucc`
  headers, whose location it takes from the CMake cache of
  `/Users/dlarimer/psitri-findings/build/asserts` or `$HOME/gofractally/ucc`.
  Nothing was built in or written to `psitri-findings`.

Earlier:

- **Only the Large Engine is being ported.** The C++ node uses
  `psitri::big_engine` with `psitri/transactions.hpp` (`delta_store`,
  `merged_cursor`) and nothing of the Small Engine
  (`psibase/native/src/psitriStorage.cpp`). The Small Engine, `start_ver`,
  `delta_art`, `psitrimdbx` and the legacy `libraries/psitri` nodes are left
  out. The engine traits are written so that another engine can be added.
- **Where the code is:** `rust/` in this repository, a cargo workspace whose
  crates mirror the C++ libraries: `sal` (allocator and mapped files),
  `sal_art_ref` (Large Engine), `adb` (engine traits), `psitri` (the public
  interface and the transaction types).
- **Pushed to `main` as each step passes its tests.** The Rust code is beside
  the C++ and no C++ build includes it.

## Things that did not match the C++ (behaviour, limits, layout)

Found in the third pass (the merge, threads in the public interface, limits). The first
two were found by tests that failed, once each; the next three are differences between
the two implementations that were measured and left; the rest are about the C++
interface as the node uses it.

- **A compactor that dies in the middle of a copy leaves a store that `full_verify`
  misreads, in the C++ as it was here.** `try_copy_node` calls `alloc_data_vage`, which
  writes the copy's `alloc_header` (the object's own address and sequence) into the
  destination segment and advances its allocation position, and only then
  `passive_compact_to` fills in the content (the crash points
  `compact:destination_allocated` and `compact:copied` are on either side). After a
  death in between, `reset_reference_counts` (`app_crash`) leaves the control blocks as
  they are, pointing at the original, and the store reads correctly. `recover()`
  (`full_verify`) rebuilds them from the segments, newest segment first, and
  `recovery_location_index::should_store` keeps the first copy of a sequence it sees:
  the torn one. Nothing reports it: the recovery succeeds and a page is zeros (the
  torn copy has no checksum yet, so the verification counts it as unchecked). **Shown
  for the C++ by planting such a header by hand** in a store the C++ generator wrote
  and closed: `--check` passes, `--verify` reads something else after its
  `full_verify`, three times of three
  (`logs/2026-12-02_rust-port-merge-threads/torn-copy_planted-in-a-cpp-store.txt`,
  `plant.py`). **Not shown**: a C++ process actually dying there (the C++ was not
  killed at its crash points, and its suite was not run). In the Rust it happened:
  the public interface's kill test, once in about 330 kills. The Rust compactor now
  completes the copy before it publishes it; the Rust recovery, like the C++ one,
  still takes such a copy if a C++ compactor left it. A power-loss recovery is not
  affected: it cuts each segment at its last sync header, and the torn copy is
  behind the compactor's.
  **Closed in both implementations (2026-12-02, branch `compactor-copy-order`,
  not pushed).** Three things were changed; the format was not.
  - *The C++ makes a copy behind the allocation position and publishes it whole*
    (`segment::reserve` / `publish_reserved`, `allocator_session::reserve_copy` /
    `publish_copy`), in the three places that copy a live object under its own
    address and sequence: `compact_segment`'s `try_copy_node`, the read-cache
    refresh (`compactor_promote_rcache_data`), and the writer's
    `allocator_session::copy_on_write` (`smart_ref::modify` of an object in the
    read-only part of a segment), which had the same order and the same exposure
    (the torn copy lies later in the writer's own segment, and `recover()` takes the
    later one of a segment). The header is still written first (a type's
    `compact_to` reads it: `value_node` constructs itself over it); the content
    and the checksum follow; the one store of the allocation position, which is as
    far as recovery scans, comes after them, and the control block is repointed
    after that as before. The same bytes in the same order, no pass and no sync
    added; a copy that is not wanted (`pending_releases.failed()`) is no longer
    given back with `unalloc`, it was never taken. `realloc` and `mvcc_realloc` were
    read and left: they construct the new object in place before the position
    moves (`segment::alloc`), so what recovery finds is what the constructor built.
    What a writer changes in place in the unsynced tail of its segment is not
    covered by any of this and never was.
  - *Recovery passes over a copy that is not whole, when there is another to take*
    (C++ `recovery_location_index::should_store`, Rust `LocationIndex::should_store`,
    both recoveries that rebuild from segments). Between two copies of one address
    AND one sequence the one written last still wins, unless
    `object_type_ops::could_be_whole` (Rust `ObjectTypeOps::could_be_whole`; default
    `copy_could_be_whole`) says it cannot be the object: it carries a checksum that
    does not match, or it carries none and every byte after its header is zero.
    The copy written before it is then taken (and counted:
    `allocator::recovery_passed_over()`, `RecoveryStats::passed_over`, a warning in
    the C++ log). A copy with no rival is not asked about, and a newer sequence wins
    without being asked about: those are the cases where there is nothing to fall
    back to. The question is asked only where two copies of a sequence meet, so a
    store without them pays nothing.
  - *The Rust* had the compactor's order already; its writer's copy-on-write
    (`AllocatorSession::modify`) copies before it advances the position and needed
    nothing.

  **What recovery cannot detect**, in a store an unfixed build left: a torn copy
  without a checksum whose bytes behind the header are not all zero. That is not
  a corner: the destination is often a recycled segment or the place of a copy the
  compactor had just given back, and then the bytes behind the header are another
  object's. Measured with the fix taken out of the C++ and the detection left in
  (the Large Engine case below, six real kills at `compact:destination_allocated`):
  four stores recovered correctly, two were refused by `full_verify` ("reachable
  reference(s) with no object behind them"); and in the first version of the sal
  test the copy came back holding a dead neighbour's content. So detection is a
  mitigation for old stores, and the order of the writes is the fix: a build with
  it leaves no such copy at a death at any instruction (the header and content
  are outside `[0, alloc_pos)` until one 32-bit store puts all of it inside). An
  old store also heals by itself where the compactor gets to it: the torn copy is
  not the live one, so the segment that holds it is emptied without it.
  Two things the detection costs, for the record: a copy whose checksum fails
  because the disk changed a bit, and which has an older copy of the same sequence
  that is whole, is now passed over for that older copy (counted and logged)
  where `full_verify` used to refuse the store, and after a writer's
  copy-on-write the older copy is the older content; and a type that could store
  an object whose bytes after the header are all zero would need a
  `could_be_whole` of its own (none of the Large Engine's does: `value_chunk`
  carries its length; not proven type by type for the rest). The checksum is 16
  bits: one torn copy in 65,536 that carries one matches by accident.

  **Shown**: (1) `libraries/sal/test/torn_copy_tests.cpp` (in `sal-tests`): the
  store's files are copied from inside the type's `compact_to` / `copy_to`, which
  is the instant between header and content, and the copy is recovered with
  `recover()`: the object's content is required, for the compactor thread and for
  `copy_on_write`; and copies are planted by hand (zeros in a newer segment and
  later in the same one, a checksum that does not match, a power-loss recovery
  that keeps unsynced tails, and the undetectable kind, which the test states as
  such). With the old order restored both image tests fail (content zero, or a
  neighbour's); with only the detection removed the planted ones fail. (2)
  `tests/api/large_engine_crash.cpp`, `[torn-copy]`: the compactor is killed at
  `compact:destination_allocated` (six deaths), each followed by a `full_verify`
  open that checks every root against the model: failed in each of five runs with the old
  order (wrong values after `full_verify`: the C++ dying there, which had not been
  shown), passes with the new. (3) Rust: `rust/sal/src/recovery.rs` unit tests
  (the index's decisions; a store with a planted copy, both recoveries), and
  `rust/sal_art_ref/tests/crash.rs`
  `full_verify_passes_over_a_copy_that_was_never_written`: a store the C++
  generator wrote and one the Rust wrote, a copy planted in each as the unfixed
  order leaves it (three objects each), read by the Rust `full_verify` and by the
  C++ `--verify`; fails with the detection taken out of either implementation.
  **Not shown**: the read-cache refresh path under a kill (it has no crash point
  and no test drives it; it uses the same two calls); the deprecated
  `libraries/psitri` engine's own tests (not built by the preset); a power-loss
  recovery of a store whose torn copy was later covered by a closing sync header
  (the statement above, that power-loss recovery cuts it off, holds for the
  recovery that follows the death directly).
  **Runs** (the `asserts` preset in this worktree, macOS): `sal-tests` 82 cases
  passed; `api-conformance-tests` 58 passed; `sal_art_ref-tests` 130 passed; the
  Rust workspace (`PSITRI_INTEROP_SEEDS=1`, generator built from this branch) 136
  tests passed, 2 ignored. `large-engine-crash-tests`, whole, once: 55 of 57 passed.
  The two that failed do not concern the copy: "segments a full store kept are
  usable after a restart on a full disk" (found 5 segments, wants 6) fails as often
  without this change (4 of 80 runs of that case on `e52df935`, 2 of 80 with it);
  and "death at every crash point" failed on its check that
  `close:queued_release_done` is never passed (it was, once), and passed when run
  again alone, as did `e52df935` (one run each; all 164 reachable points died at,
  `compact:destination_allocated`, `compact:copied` and `cow:copied` among them).
- **A store that was just closed can be found locked for an instant by the next
  opener, when the process that closed it is starting a child at that moment.** Every
  opener takes `flock(LOCK_NB)` on each file and fails if it cannot. A child process
  holds a copy of every descriptor its parent had open when it was created,
  close-on-exec ones included, until its `exec` has closed them; a `flock` belongs to
  the open file and lives as long as any copy of the descriptor. So: thread A closes
  the store; thread B of the same process was spawning a child (anything) a moment
  before; the next opener of the store, in any process, is refused. Measured in
  isolation (a C program: one thread spawning `/usr/bin/true`, another opening,
  locking and closing a file): 2,700 of 580,000 locks refused. It failed the engine's
  stress test once (two tests of one binary each run the generator when their ten
  seconds are over). At first nothing in the engine was changed (the tests' runner
  tries the generator again on that failure), and a node that spawns processes and
  hands its store to another process, or reopens it, could meet it. It came back on
  Linux as a reopen refused in `rust/psitri/tests/health.rs`, in 3 of 91 runs,
  beside the test of that file that starts a process. Both engines now give
  the lock up themselves, with `LOCK_UN`, when they give a file up: that releases it
  whatever copies of the descriptor exist (`rust/psitri/tests/unlock_at_close.rs`,
  `[lock]` in the sal tests). The price: a forked child that destroys a store it
  inherited open, instead of leaving by `exec` or `_exit`, now unlocks it for its
  parent as well.
- **At a configured size limit the C++ refuses earlier than the Rust, and its file is
  larger at that moment.** The same workload on both (`--fill`: values of 4 MiB into a
  store limited to 256 MiB, eight segments): the C++ refused the 20th value with a
  segment file of 256 MiB, the Rust the 27th with one of 128 MiB. Both keep four
  segments back from ordinary writes. The C++ provider thread adds segments ahead of
  the writer until the limit is reached and then counts the promise a session holds
  against what is left (`available_segments 4 promised_segments 1` at the refusal);
  the Rust adds a segment when a write is admitted for it and admits a write while
  four segments would remain. So the Rust writes into four of the eight segments, the
  C++ into three, and `size_bytes` in the error is the file's size at that moment in
  each (a number that depends on who prepares segments when). `which`, `limit_bytes`,
  `disk_margin_bytes` and `os_error` are equal. `tests/limits.rs` allows the count to
  differ by eight values (a segment and a little) and the size by four segments, and
  prints both.
- **`usage()` of a store opened for writing was not compared field by field**: the
  counts of free and promised segments are the provider's, which the two do
  differently (above). Opened read-only, every field that describes the store and its
  limits is equal between the two, on stores either wrote (17 fields; `disk_free_bytes`
  within what the disk moved between the two readings).
- **Copies of a C++ `shared_tree` each hold a reference; copies of the Rust one share
  one.** Nothing a caller can see, except at the ceiling of 262,080 references to one
  object, which the Rust cannot reach by copying a tree.
- **A C++ read-only open reports the limits of the configuration it was given**, not
  the stored one, and an address space of 64 GiB for a store limited to 256 MiB (what
  a writer would reserve: four times the limit, at least 64 GiB). The Rust did neither
  until it was asked side by side; it does both now.
- **A C++ `transaction` must be ended on the thread that started it, and nothing says
  so**: `start_transaction` locks `allocator::_write_mutex[root]`, a `std::mutex`, and
  `commit` or `abort` unlocks it. The node serializes its use of a session across
  threads (`SerializedNativeAccess`: "SAL's session contract permits serialized
  cross-thread use"); a transaction left open across two such uses on different
  threads would unlock a mutex its thread does not own. Whether the node ever does
  that was not looked up. The Rust `Transaction` is not `Send`.
- **A thread that starts a second transaction on a root it is writing deadlocks in the
  C++** (or worse: locking a `std::mutex` twice is undefined). `docs/api/operations.md`
  says the second writer waits; it does not say that the first writer's own thread is
  a second writer. The Rust refuses it.
- **A commit that fails in its sync leaves its working tree allocated** (the Rust;
  the C++ was not checked): `sal_art_ref::Transaction::commit` hands the tree to
  `transaction_commit`, and when that returns an error (an I/O error from `msync` or
  `fsync`) nothing knows any more whether the root record took the reference. It is
  a leak until the next recovery, never a dangling reference. Not reached by a test.


Found while porting sessions, the compactor and recovery (second pass of
2026-12-02). The first five are about the C++ itself; none was reproduced as a
failure of the C++, each is a place where its argument has a gap.

- **A reader's lock and the compactor's move are not ordered by the C++
  atomics.** A reader stores its lock (`fetch_add`, release) and then loads the
  control block (acquire); the compactor stores the control block (`cas_move`,
  seq_cst) and later the provider loads the locks (relaxed). Release and acquire
  do not order a store on one thread before a load of another location on the
  same thread against the mirror pair on another thread (store buffering): on
  arm64 both loads may miss the other side's store, and then a reader holds a
  pointer into a segment the provider hands out. What separates the two in
  practice is time: the rest of the segment's walk, a sync and the queue lie
  between the move and the pop. The Rust makes the four operations SeqCst.
- **`recover()` asked for on a cleanly closed store that fails leaves the store
  marked clean.** `recover_before_use` writes the `open` record after the
  recovery. A `full_verify` that throws (a checksum does not match) has by then
  cleared and half rebuilt the control blocks, with every reachable object one
  reference too high; the record still says `clean`, so the next open runs no
  recovery. The same for a process that dies inside a recovery it was asked for.
  The Rust marks the store open first.
- **A root record whose exchange was interrupted is left as it is by
  `reset_reference_counts`.** `root_object_record::exchange` stores the number,
  then the check word, then the tree. A writer killed in between leaves the next
  commit's number (and perhaps its check word) over the last commit's tree.
  `app_crash` recovery does not look; the next commit takes the number after the
  one stored, so a number is skipped; and a later power-loss recovery reads the
  record as "commit 0" (`version_for`), so that any sync header of that root
  overrides the roots file, including one older than the tree the file holds if
  the newer headers were compacted away. The crash tests see the record in this
  state after a kill (a commit number one above the tree's); the Rust's
  `app_crash` recovery repairs it.
- **The compactor compares a custom control block's value with a location.**
  `try_copy_node` takes the control block of the address an object header
  carries and asks whether it points at this object (`obj_ref.obj() != nh`). A
  custom control block (`alloc_custom_cb`) has a user value where the location
  is. If an address is freed, reused for a custom control block, and its value
  happens to be the cacheline of the dead object's bytes in the segment being
  compacted, the dead bytes are copied and the custom value is overwritten by
  `cas_move`. The Rust skips custom control blocks there. (The Large Engine
  allocates none today.)
- **`runtime_config::update_checksum_on_upsert` and `update_checksum_on_modify`
  are read nowhere** in `sal` or `sal_art_ref` (like `write_protect_on_commit`,
  noted before). Objects get a checksum only from the compactor
  (`update_checksum_on_compact`), so `full_verify` checks exactly the objects the
  compactor has moved since they were last written, and counts the rest as
  unchecked: on a store no compactor has touched it verifies no object.
- **`recovery_mode::deferred_cleanup` leaves a dead session's segments `active`
  with its number in their footers.** A new session that gets the same number
  passes `can_modify` for objects in the unsynced part of such a segment, and
  nothing ever syncs or finalizes it. Not run, in C++ or here (the Rust does the
  same as the C++: nothing).
- **`File::sync_all` is `F_FULLFSYNC` on macOS** (about the Rust, not the C++):
  the writer of the last pass called it for `sync_mode` fsync and so did a drive
  cache flush per commit where the C++ calls `fsync(2)`. Found because the crash
  tests' Rust writer made 20 commits a second and the C++ one thousands.
- **A cleanly closed store can have lost every sync header of its last commit.**
  Not a defect: the session's last segment becomes compactable at close, and the
  next owner's compactor may recycle it; the roots file is then the only record
  of the root, which is why power-loss recovery compares commit numbers instead
  of letting headers override the file. It bounds what a power-loss *simulation*
  may do to the roots file: the crash tests put the root record back to "never
  committed" only on a store whose writer was killed (its last header is in a
  segment that is still its session's).

Steps 3 and 8 (the public interface and the transaction layer). The first is about the
Rust writer, the rest about the C++ as it was ported.

- **`sal_art_ref::Transaction::remove` (Rust) refuses a key over 1,024 bytes** with
  `Error::InvalidArgument`; `docs/api/reference.md` says "reading or removing such a key
  is an ordinary miss". (Reading one is a miss in the Rust too. What the C++ engine's
  `remove` does with one was not looked up in its code.) `psitri::big` answers -1
  without asking the engine; the writer itself was left as it is, not being this
  worktree's file to change. (Third pass: the writer's `remove` answers a miss now.)
- **A range remove with both bounds, outside a savepoint, hands every change made so far
  to the engine's transaction even when the range is empty or inverted**
  (`delta_transaction::remove_range`: `apply_to`, `drop_contents`, then the engine
  returns 0). Seen from outside: `changed_keys()` drops to 0 after
  `remove_range("y", "b")`. Nothing is lost by it (no savepoint is open, so there is
  nothing to roll back to). Reproduced; the differential test compares
  `changed_keys()` after every kind of range remove.
- **`changed_keys()` is therefore "keys changed since the last range remove that went
  to the engine"**, not "keys this transaction has written or removed" as its comment
  says.
- **A new `merged_cursor` is before the first key** (`_where = before_first`: `is_rend()`
  is true and `next()` goes to the first key), while a new `sal_art_ref` cursor (the
  Rust one, which `big::Cursor` follows) is at the end (`next()` stays there). Both were
  kept as they are. Which of the two a new C++ engine cursor is was not checked;
  `docs/api/reference.md` only says "position it before calling `key()`".
- **`delta_store::bytes()` and `at()` are documented in terms of the region** ("rolling
  back does not lower it", "valid until the store is cleared"). The Rust store keeps the
  first as a count and makes the second unconditional; see the decisions.
- **A transient transaction's point reads go through one cursor on its base, made at the
  first point read and kept** (`_reader`); its cursors are made on the base each time.
  Over an owned snapshot the two agree. Over something that changes (the C++ test's
  `block_so_far`, cursors on an outer transaction) point reads keep seeing the outer
  transaction as it was at the first point read while `snapshot_cursor()` sees it as it
  is now. The C++ test never looks: it folds the inner transaction into the outer one
  and makes a new inner one. Reproduced as it is, and **not** covered by a test here
  either.

Found while porting the writer (steps 5 and 6). None of them is a defect of the
format; the first three are about the C++ itself.

- **`runtime_config::write_protect_on_commit` is read nowhere in SAL.**
  `segment::sync` protects the pages it synced whenever the sync type is not
  `none`, whatever the flag says, and never when it is `none`. The Large Engine's
  profile sets the flag to false, which changes nothing. The Rust does what the
  code does.
- **`key_val_node::destroy` releases `subtree_root()` without looking at it**,
  where `leaf_page::for_each_child` skips a null root. A subtree record in a
  node of its own (a subtree stored under a key whose suffix does not fit the page
  record) whose subtree is empty would release `null_ptr_address`. Not
  reproduced; the Rust's destroy skips a null root in both places.
- **`radix_base::_seg_presence` is documented as "the persistent truth for the
  bitset tiers" and is never written** (`set_seg_presence` has no caller); it is
  always 0. `leaf_page::_rsv0` is never initialised by `init_empty` (the page
  header carries one byte of whatever the segment held). The Rust writes 0 in
  both.
- **`segment::sync`'s comment allows 44 bytes of user data; the capacity is 27**
  (`sync_header_user_data_capacity`). A commit's `sync_root_info` is 24 bytes,
  four of them padding that the C++ copies from the stack; the Rust writes
  zeros there.
- **A window router (`bitset_c1_*`) never moves its window**: its base is the
  lowest branch byte it had when it was made, and a later branch below the base
  sends it to `bitset_r4` although a window would still hold all of them. And a
  router that has a prefix when it outgrows a setlist can never become a window
  router (they carry no prefix), also not after a prefix split has emptied the
  prefix (`maybe_downgrade` does not produce them). So which tier a node has
  depends on the order of the inserts; the model test had to insert in a
  particular order to see all three windows. Faithfully reproduced.
- **A divider's last byte is snapped toward trailing zero bits**, so a router's
  branch bytes need not be bytes any key has (already noted for the reader); for
  the writer it means a router can have two branches for what looks like one
  child (one for the snapped divider, one for a divider inside the child).
- **The first segment a store ever hands out has `_provider_sequence` 0**, the
  value that also means "never used" to `recover()` (together with an allocation
  position of 0, so the two are told apart as long as the segment holds
  something).
- **`sizeof(session_operation_stats)` depends on the cache-line size** like
  `allocator_state` does, but `session_ops.bin` has no stamp of its own and is
  not part of the pinned layout; a C++ opener resets it when it does not fit.
  The Rust writes the layout of its target and resets it at every open, as the
  C++ does.
- **A freshly created store is not byte-reproducible in C++** (the header's
  padding bytes, already noted; also `cache_difficulty_state::_last_update` is
  the wall clock at construction). The Rust's new header is the C++
  constructor's byte for byte apart from the stamp, the configuration and that
  time (`a_new_header_is_what_the_cpp_constructs`).

Found while porting steps 1 and 2. None changes what a reader finds; the first
two are about the C++ itself.

- **`allocator_state::clean_exit_flag` is dead.** It is stored `false` in two
  places (`allocator.cpp`, both in recovery), never `true`, and read nowhere;
  its comment ("set to 0 just before exit, set to 1 when opening") describes
  neither. The `shutdown` record replaced it. The Rust reader ignores it.
- **The `header` file holds uninitialised stack bytes.** `_mapped_state->_config
  = cfg` copies `runtime_config` with its padding: bytes 25..31 of the file (the
  padding after `read_only`) differ from run to run (seen: `5d b3 6d 01 ...`).
  Harmless to readers; it makes the file's content non-reproducible and writes
  a few bytes of stack to disk.
- **Stale comments about the layout** (the code is what was ported):
  `leaf_page.hpp`'s layout diagram still shows `cbases[16]` between the header
  and the columns, but the address block is in the tail heap (`_cbases_pos`);
  the comment that opens `radix_engine.hpp` describes the pre-page model
  (inline terminals in routers, nodes growing to 4 KB); `radix_nodes.hpp`'s
  table gives a setlist "<=16" branches where the layout holds 19 (97 / 5).
- **A router's branch bytes are not the keys' bytes.** A split's divider is the
  shared prefix plus one byte "snapped toward trailing zeros", so a router can
  have a branch for a byte no key has at that position. Nothing wrong, but it
  means a test cannot predict a router's fan-out from the keys (the dense
  shape's first attempt at producing `bitset_c1_128` nodes failed for this
  reason).
- **The plan's "layout crate" and its "2 KB" are both right but partial**: a
  page's size is its allocation's (`alloc_header::size()`), 2,048 when written
  and less once the compactor has rebuilt it; the reader takes the size from
  the header and never assumes 2,048.
- **Every store is at least ~158 MB of files** (the `header` file alone is
  93.6 MB, mostly `session_data`), whatever it holds. Not a mismatch, but it
  sets the cost of the interop tests (one store at a time, removed after use).

## Known gaps and what was not verified

The state after the third pass (the merge, threads in the public interface, the node's
gaps). This list is the current one; the lists below it are the earlier passes', left as
written, and say at their head what of them still holds.

Missing, or not as the C++ has it:

- **Typed values' hooks** (`retain` / `release`), and so `adb::TypedValues`: a typed
  value is stored and read as (type number, token) and copied and dropped as bytes.
  Not started (it was fourth of the smaller items).
- **The engine's own savepoints** (`transaction::sub_transaction()`, `frame`). Not
  started. `DeltaTransaction` and `TransientTransaction` have theirs.
- **`open_subtree` / `tree_handle` as an editor of a subtree in place, `pinned_value`,
  `value_ref`, `count_keys`, prefix-bounded cursor operations, `set_storage_limits` on
  an open store, `sync()` outside a commit, the legacy `get(key, std::string*)`**, the
  Small Engine and everything under `psitri/experimental`: as before.
- **No release thread.** The last copy of a tree is destroyed on the thread that drops
  it, a reader's included. A tree or cursor of a session gives its reference back
  through that session; a `SharedTree` (and anything dropped while its session is in
  a call) through the database's one auxiliary session, under a mutex: while a large
  tree is destroyed there, other threads that drop the last copy of a shared tree
  wait. A node that drops a large old revision on a thread that should not stall will
  notice.
- **No provider thread, no read-bit decay, nothing `mlock`ed, no read cache, no hole
  punched**: as in the second pass. A writer that needs a segment grows the file
  itself, inside the write.
- **`usage()`'s `refusals_inside_writes` and `background_deferrals` are always 0**
  (not counted). `cannot_grow` and `last_reservation_error` are set only when the
  filesystem refused a growth, which no test produced.
- **A read of a transaction from inside a read's callback of the same session is
  refused** (`Error::InvalidArgument`); the C++ allows reads in callbacks. Reads of
  trees and cursors in callbacks work (one level deep).
- **A multi-root commit is one root after another** (the C++ contract: not promised
  atomic); a failure at the second root leaves the first published.
- **64 sessions per store**, as in C++ (`max_threads`): a write session takes one when
  it is made, a read session at its first read, the compactor and the database one
  each. The 65th is an error at that call.
- **Waiting is not fair.** Writers waiting for a root are woken together and the
  first to ask again gets it; nothing bounds how often one writer can be overtaken.
- **`rust/adb` and `rust/psitri` are not formatted with `rustfmt`** (they came that
  way from `main`; `rust/sal` and `rust/sal_art_ref` are). Left, so that this pass's
  changes to them can be read as changes.

Not verified:

- **No ThreadSanitizer and no Miri run**: no nightly toolchain is installed, and none
  was installed. In their place: the stress tests (the engine's, with 6 and 16
  readers; the public interface's, with 4 and 8), unit tests of the lock words, of
  the control block and of the root write lock from several threads, and one
  injected fault (an editor that does not take its own reference), which the stress
  test reported within the first second. A data race that changes no result these
  tests check would not have been seen.
- **The argument for reading through another session**: a tree is read through the
  session of the thread that reads, while the reference that keeps it alive was taken
  by another session. It rests on the engine's reference protocol (an object is
  changed in place only by its single owner; a held reference forces a copy) and on
  the read lock of the reading session covering segment reuse. Argued in
  `sal_art_ref/radix_engine_mut/handles.rs` and at `Tree::at`; checked by the stress
  tests, not proved.
- **The `unsafe` expression in `owned_session.rs`** was reviewed by reading (Miri
  cannot run it: the database maps files).
- **Recovery through the public interface was tested on kills of the process**
  (`SIGKILL`, 12 by default and 360 in the longer runs, two writer threads on two
  roots, `checksum_on_commit` on, `sync_mode` fsync in three of four). A power loss
  was simulated only at the engine's level (second pass). `open_with` with each
  `RecoveryMode` was run on a store that was closed cleanly.
- **The torn copy** (see the mismatches): the cause was found by reading, shown for
  the C++ rebuild by planting one, and closed in the Rust compactor with a unit test
  of the order of its writes. After that: 10 rounds of 36 kills with the C++
  `--verify` after each, all passed; at the rate it failed before (once in about 330
  kills) that alone would show little. It was not shown by
  killing a process at that instruction (there are no crash points here), and the
  Rust recovery does not defend against a torn copy another implementation left.
  (Since closed on the branch `compactor-copy-order`: the C++ order changed and shown
  by kills at its crash point, and both recoveries pass such a copy over where they
  can tell; see the entry under the mismatches for what they cannot.)
  Before the cause was known, 216 kills with the store kept did not reproduce it.
- **A disk that is really full**: the disk bound was produced by a margin larger than
  any disk (`min_free_disk_space = 2^50`), which refuses the first write; a
  reservation the filesystem refuses (`os_error`, `cannot_grow`) was not produced.
- **`close()` while other threads are in calls**: the code waits for them; no test
  closes a database under load. Closing while a thread is being started on a new
  session can answer "still in use".
- **The node crates** were compiled and their offline tests run in a copy, with the
  three changes of the last section made there: 39 of 41 tests pass, and the two that
  fail assert that recovery and commit checksums are missing. Their tests against C++
  material (which need captured stores) were not run, and nothing was run on several
  threads there: the node crates are still `Rc`.
- **The compactor's threshold with the node's configuration** (16 MiB) was run by one
  test of the public interface (600 MB written over 3 MB of live data: the segment
  file stayed at 128 MiB, 608 MiB without the compactor) and by the recovery test's
  writers; the size comparison with the C++ (second pass, 384 against 512 MiB) is
  with the default configuration, which pins and so uses 4 MiB.
- **Only arm64 macOS**, as everything before. The numbers are smoke numbers from a
  machine other work was using.


Steps 4 and 7 and recovery (second pass of 2026-12-02). (Third pass: of this list,
"`start_transaction` on a root that has a writer is refused" is closed, and "A cursor,
a tree or a value that is kept keeps the session's read lock" is true of `sal_art_ref`
used directly, not of `psitri::big`; "More than one writer" has a stress test now, at
the public interface. The rest stands.) What the earlier lists
below say is missing and now exists (sessions on several threads, a reader beside
the writer, the compactor, segment recycling, recovery, checksums) is marked there.

Not there, or not as the C++ has it:

- **No provider thread, no release thread, no read-bit decay** (as before). A
  writer that needs a segment prepares it itself: it grows the file (and asks
  the filesystem for the blocks) inside a write, where the C++ has segments
  waiting. The last reference to a large tree is destroyed on the thread that
  drops it, a reader's included, however long that takes.
- **Nothing is `mlock`ed, nothing is promoted to a read cache, no hole is
  punched.** Free segments keep their disk blocks until the file's free tail is
  cut at close. A store whose live data shrank keeps the segments in the middle
  until the compactor has emptied the tail.
- **A cursor, a tree or a value that is kept keeps the session's read lock**
  (see the decisions). The C++ `pinned_value()` / per-call locks have no
  counterpart: there is one lock per session, released at `&mut` calls.
- **`start_transaction` on a root that has a writer is refused**, not queued.
- **Typed values' hooks, sub-transactions, editing an existing subtree, byte
  ranges, `count_keys`**: as before.
- **The compactor gives up no references** (`pending_release_list`), does not
  shrink routers (their page-model layouts are of fixed size), and does not
  rebuild a `key_val_node`.
- **`recovery_mode::deferred_cleanup` does nothing**, as in C++; see the
  mismatches for what that leaves.
- **Reading a store opened for writing by another process**: still excluded by
  the exclusive `flock` (the C++'s own rule). The read lock and the session
  slots are in the mapped state, as the C++ needs them for that; nothing here
  uses them across processes.

Not verified:

- **No ThreadSanitizer and no Miri run.** Only the stable toolchain is installed
  (`rustup toolchain list`: `stable-aarch64-apple-darwin`; `cargo miri`: "the
  'miri' component ... is not available"); neither was installed, as instructed.
  In their place: the stress test with 6 and with 16 reader threads, in the test
  profile and in release (status table), and unit tests of the lock word and of
  the control block from several threads (which Miri could run: they touch no
  mapping; `cfg!(miri)` shortens them). A data race that does not change a
  result these tests check would not have been seen.
- **The reference protocol behind `Reader::resolve`** is argued, not checked:
  see the decisions.
- **More than one writer**: one test, two writers on two roots for 300 commits
  each with a reader of the other's root, and the refusal of a second
  transaction on a root. No stress, no two writers taking turns on one root.
- **The read-lock queue full** (1,024 emptied segments waiting for a reader):
  the compactor then waits and retries; never reached in a test.
- **Sessions beyond 64**: the error exists; not reached.
- **Recovery was tested on kills of the process (`SIGKILL`), not on power
  cuts.** The power-loss test makes up what a power cut leaves (control blocks
  garbage, the root record "never committed", garbage or a fabricated newer copy
  of an object behind each segment's last sync header) on a store whose commits
  were `fsync`ed. What a real cut leaves between an `msync` and an `fsync`, on a
  real disk, was not produced. `sync_mode` msync and mprotect were not run under
  a kill.
- **Not tested: a kill during the creation of a store, a kill during a
  recovery, the fall-back from `app_crash` to `power_loss`** (when the control
  blocks do not describe the roots), `deferred_cleanup`, a recovery of a store
  with more than one zone of control blocks.
- **Kills land where the timer puts them**: 39 kills by default (117 in the
  larger run of the status table), a random 0 to 4,000 ms after the first
  commit. In 12 of the 39 (23 of the 117) the store had reused segments (the
  compactor had run and what it emptied was in use again) before the kill. No kill was aimed at a particular instruction; the C++ crash
  points (`SAL_CRASH_POINT`) have no counterpart here.
- **`full_verify` checks only objects that carry a checksum**, which are the
  ones a compactor moved (see the mismatches). The flipped-bit test flips bits
  in those. A flipped bit in an object without a checksum is not noticed, here
  as in C++.
- **The compactor's pace against a writer** was measured by one workload (the
  5,000,000 inserts): the store stayed at 13 segments or fewer while the writer
  ran in three runs, 18 in a fourth beside other work. A writer that outruns it for long was not produced; nothing slows a
  writer down for the compactor's sake (nor in C++).
- **A store at its size limit with the compactor thread running**: the limit
  test runs with the compactor off and calls `compact_now`, so that its sizes
  are exact. The thread's `compact_deadest_segments` on a full store ran in an
  earlier version of that test (it is why the test's old ending, "writes are
  still refused", failed once the compactor existed) and is otherwise untested.
- **Only arm64 macOS**, as before. `fsync(2)` on macOS does not flush the
  drive's cache; Linux was not run.
- **The benchmark is a smoke number** on a machine that other work was using
  (the third repetition shows it).

Steps 3 and 8 (the public interface and the transaction layer):

Of what the lists further down (written at steps 2 and 6) call unsupported, this step
added: byte-range reads of a value and `value_size`; trees that are in no root, their
editor, a tree stored under a key from a tree (`upsert_subtree`), a root replaced by a
tree. Those lists were left as they were written.

Waiting on the work in the other worktree (the trait surface is there; the Large Engine
behind it does what one thread can). (Third pass: all of this list is closed except
"Typed values"; "Cursors held beside a writer" is as described, and faster. Left as
written.)

- **Threads.** No handle of `psitri::big` is `Send`. The contract's "roots are
  independent: write sessions on different roots run at the same time", "a second
  writer on a root waits", "readers never wait for a writer's work" are met only in the
  sense that one thread cannot contradict them; a second transaction on a root is
  refused. The node's reader per thread, its cache writer thread and its owned writers
  need `Send` sessions and a `shared_tree` that can cross threads.
- **Cursors held beside a writer** work, by keeping a key and reading ahead in batches
  (see the decisions and the smoke numbers). A cursor that keeps its place in a page
  while the store is written is `sal_art_ref`'s to provide.
- **Recovery.** `Database::open` refuses a store that was not closed cleanly
  (`Error::NotCleanlyClosed`); the node expects the engine to recover it on a
  read-write open. `Database::closed_cleanly(dir)` is there.
- **Compactor.** Nothing new here; note that a `Tree` or `Cursor` held for long keeps
  its version of the tree allocated, as in C++, and that without a compactor the space
  is not reused after it is given up.
- **Checksums.** The node sets `checksum_on_commit` whenever it syncs; a session with
  that set is refused by `rust/sal`, so `Database::open` fails with it. The node's
  configuration therefore opens here only with `sync_mode::none`, or without the
  checksum flag.
- **`storage_full`'s numbers and `usage()`.** `Error::StorageFull` has a text, not the
  C++ fields; `Database::usage()` returns `sal::StorageUsage` as the Rust allocator
  works it out (`size_bytes`, `configured_bytes`, `free_segments`, `growable_segments`,
  `allocated_objects`), not `limit_bytes`, the bound in force or `blocks_reserved`.
- **Typed values.** `Transaction::upsert_typed`, `get_any` and `AnyValue` pass the type
  number and the token through; there are no `retain` / `release` hooks, so
  `adb::TypedValues` (which mints and consumes references) is not implemented.

Not ported (nothing the node calls, as far as `psitriStorage.cpp` shows):

- the engine's own savepoints (`transaction::sub_transaction()`, `frame`): the
  transactions that keep their changes aside have theirs (`save`, `rollback`,
  `release`), the engine's own transaction has none;
- `open_subtree` / `tree_handle` as an editor of a subtree in place, `subtree` builders
  (`create_subtree` exists in `sal_art_ref`, not in `psitri::big`: build a tree with
  `start_write_transaction` and store it with `upsert_subtree`);
- `pinned_value`, `value_ref`, `count_keys`, prefix-bounded cursor operations, the
  legacy `get(key, std::string*)`;
- `set_storage_limits` on an open store, `sync()` outside a commit;
- the Small Engine and everything under `psitri/experimental`.

Not verified:

- **Speed.** `DeltaStore` (an AVL tree of reference-counted nodes) against the C++
  `delta_store` (an ART in an arena): not measured. The cursor's cost is the smoke
  number under "How to run": one machine, one run, while another test suite was
  running on it.
- **`TransientTransaction` against the C++**: it shares `MergedCursor` and the store with
  `DeltaTransaction`, which is held to the C++ over 120,000 operations, but it is itself
  only held to the model.
- **A multi-root commit that fails at the second root**, a `commit` from inside a read's
  callback, a transaction dropped inside a callback: the code is there, no test reaches
  it. (A tree dropped inside a callback is tested.)
- **The `unsafe` in `owned_session.rs`** was reviewed by reading. Miri cannot run it
  (the database maps files).
- **Range reads of chunked values** were checked on values this port wrote (70 MiB) and
  on the C++ generator's `large` shape (33, 40 and 70 MiB), at every boundary between
  allocations; not on values the compactor has moved, and not with a range whose
  assembly would not fit in memory.
- **`sync_mode` `fsync`** is what the conformance cases run with; the rest of the tests
  here use `none`. `full` was not run, as before.
- **Only arm64 macOS**, as everything before.
- **`sal_art_ref`'s additions have no tests in `sal_art_ref`** (so as not to touch its
  test files); they are tested through `rust/psitri/tests`, where a store built with
  them is also given to the C++ (`--verify`).

Steps 5 and 6 (the writer). (Superseded by the pass above: "Compactor", most of
"Segment provider", "Recovery", "More than one session; a reader beside the
writer" and "Checksums". Left as written.)

What the C++ background threads do, and is therefore missing while the Rust owns
a store:

- **Compactor.** No object is moved out of a sparse segment, no segment is
  recycled, no object gets a checksum (`checksum_on_compact`), nothing is promoted
  to the pinned cache. The space of dead objects is counted
  (`segment_meta::_freed_space`, as the C++ counts it) and stays where it is: a
  store only grows under the Rust, and one that is full stays full after removes
  (the removes succeed; `a_full_store_refuses_writes_and_nothing_else` shows
  both). The segments are left read-only with their counts, in the state the C++
  compactor takes them from. **This is the gap that matters in use**: a commit
  makes what was written read-only, so the first change to a page after a commit
  moves the page and leaves its old copy behind. 5,000,000 inserts with a commit
  every 10,000 left a segment file of 9.2 GiB where the C++, whose compactor
  runs beside the writer, left 544 MiB (the smoke run). Fewer, larger commits
  leave less. A C++ owner reclaims it; how long that takes was not measured.
- **Segment provider.** No segment is prepared ahead; a session takes the free
  segment of the lowest number or grows the file when it needs one. Nothing is
  `mlock`ed: the map of pinned segments and the `pinned` flags are cleared at
  open (a C++ opener `mlock`s what the map lists; an empty map is valid). No
  hole is punched. The free map and the ready queues are left empty; a free
  segment is recorded the way `repair_provider_state` reads it (state word
  `free`, nothing allocated in the footer), and the Rust rebuilds its own free
  set by the same rule at every open, after taking the segments an earlier C++
  compactor had queued for recycling.
- **Release thread.** Nothing is deferred: the last reference to an object
  destroys it, and everything it owned, before `release` returns. The release
  queues stay empty.
- **Read-bit decay and the read cache.** The `active` and `pending_cache` bits
  of control blocks are never set, the read-cache queues are unused, the cache
  difficulty is left as it was.
- `session_ops.bin` is reset at open and nothing is counted in it.

That a store left this way is one the C++ opens, reads, verifies, compacts and
goes on writing is what `writer_interop.rs` checks (see the status table).

Unsupported:

- **Recovery.** A store that was not closed cleanly is refused
  (`Error::NotCleanlyClosed`); open it once with the C++. Nothing was tested
  about what a Rust writer that dies leaves behind, except by reasoning: the
  order of the stores is the C++'s (object before control block, sync header
  before root record, version and check word before the tree word), so the C++
  recoveries should apply. The crash suites were not run against it.
- **More than one session; a reader beside the writer** (step 4). See the
  first decision above.
- **Checksums**: none written, none verified; `checksum_on_commit` and
  `update_checksum_on_upsert` are refused.
- **Typed values' hooks.** `upsert_typed` stores a typed value and every copy or
  removal treats it as the bytes it is; `fire_typed_retain` / `fire_typed_release`
  do not exist. A C++ application whose tokens own something outside the store
  would see its counts go wrong after a Rust writer copied or dropped a page
  holding them. The store's own structure is not affected.
- **Subtrees beyond building one**: `create_subtree(key, fill)` builds a nested
  tree and stores it; an existing subtree is read (`Tree::get_subtree`), replaced
  or removed as a whole. There is no editor for an existing subtree
  (`open_subtree`), no `tree_handle`, no detached `tree` values.
- **Sub-transactions and savepoints**: not done. `commit` and `abort` do not
  need them (a transaction's working root is one address; abort releases it).
- **`HEART_PAGE_BYTES`**: pages are written 2,048 bytes. Smaller pages (what
  the compactor leaves) are read, copied and rebuilt at 2,048; a write that meets
  a larger page (a store written with a larger `HEART_PAGE_BYTES`) fails with
  `Error::Unsupported` before changing anything.
- **The layouts that predate leaf pages** (`leaf_node`, `bucket_node`, inline
  values in routers, `setlist_u16`/`u32`): a write that meets one fails with
  `Error::Unsupported` before changing it; releasing a tree that contains one
  fails in the middle (what was reached stays allocated; nothing dangles).
- **Byte-range reads and writes of values, `count_keys`, prefix-bounded cursor
  operations, `set_storage_limits` on an open store, `sync()` outside a commit.**
- **`sync_type::msync_async` and `mprotect`** follow the code path of
  `msync_sync` / are implemented as the C++ does, but only `none`, `msync_sync`
  and `fsync` were run. `full` (`F_FULLFSYNC`) was not run.

Not verified:

- **Only arm64 macOS** (16 KiB pages, 128-byte lines), as before. The header
  offsets for 64-byte lines are computed from the same struct mirrors and
  asserted at compile time; no x86-64 or Linux run.
- **The C++ at one commit** (`ab3df0e6` plus the two commits after it in this
  worktree), default page size, generator built with assertions on (`-O1 -g`,
  no `NDEBUG`): the C++'s own asserts ran over everything the Rust wrote that the
  C++ then read or changed.
- **Error paths inside a write** (an allocation refused after admission): they
  release what they had built where that was simple, and mark the transaction;
  none of them is reached by a test, because admission is there to rule them
  out. A leak there is possible; a dangling reference should not be.
- **Reference counts at the limit** (262,080 references to one object) and a
  full control-block file: the errors exist, no test reaches them.
- **Long runs.** The largest store a test built is a few hundred MiB; nothing
  ran for more than minutes. The 32-bit allocation sequence wrapping, more than
  one zone of control blocks (4 million objects) and segment files beyond a few
  GiB were not reached.
- **`unsafe` was reviewed by reading**, not by Miri (it cannot run `mmap`).
- **The benchmark is a smoke number** (one machine that was not quiet, one run
  each, a dirty tree).

Steps 1 and 2:

Unsupported (the reader returns an error or does not offer it):

- **Writing, and reading beside a writer** (as of step 2; the writer is above).
  No sessions, reader locks, reference
  counts, allocation, sync, recovery or compactor (steps 4 to 7). A store that
  a writer holds is refused (`Error::Locked`); one that was not closed cleanly is
  refused (`Error::NotCleanlyClosed`).
- **Checksums are not verified** (`alloc_header::_checksum`, the sync headers).
  It needs XXH3; no dependency was added for it. Damage that keeps the structure
  valid (a changed value byte) is therefore not noticed, in the reader as in a
  C++ read.
- **Layouts that predate leaf pages**: `leaf_node`, `bucket_node`, inline
  terminals in routers (`set_page_mode(false)`, bucket mode), and the multi-byte
  stem routers `setlist_u16` / `setlist_u32` (`set_wide_stems`). The public
  `psitri::big_engine` does not produce them; the reader reports
  `Error::Unsupported` if it meets one.
- **Byte-range reads of a value** (`get(key, offset, length)`): a value is read
  whole. A chunked value is always assembled completely.
- **Typed values are returned as (type number, token)**; there are no retain or
  release hooks and no typed API.
- **A store of the other cache-line layout** (see the decisions).
- **The cursor has no prefix-bounded `first`/`last`, no `count_keys`, no range
  scan helper.** `Tree::stats` walks the whole tree.

Not verified:

- **Only arm64 macOS was run** (Apple M5 Max, macOS 26.3.1, rustc 1.100.0). The
  64-byte-line layout is asserted at compile time on every target but no x86-64
  store was read. Linux was not run (the code uses `flock`, `mmap`, `madvise`
  from `libc` and nothing specific to macOS).
- **Stores come from one generator** at one commit of the C++ (`ab3df0e6`), with
  the default page size (2,048) and the default configuration; `HEART_PAGE_BYTES`
  and stores that the background compactor has rewritten for long were not
  produced deliberately. Compacted (smaller) pages are handled by construction
  but whether any occurred in the test stores was not measured.
- **Damage tests are random, not adversarial.** 400 stores with random bytes
  changed in live objects, control blocks and root records were read without a
  panic (debug build, overflow checks on); a crafted file was not tried. A file
  truncated while it is mapped faults, as in C++.
- **The benchmark is a smoke number**: one machine that was not quiet, one seed,
  a dirty tree.
- **`unsafe` was reviewed by reading, not by Miri** (Miri cannot run `mmap`).

## Status by step

Logs of the third pass of 2026-12-02 (rows 9 and 10, and the whole suite again):
`logs/2026-12-02_rust-port-merge-threads/` (`SUMMARY.txt` says what each file is).
`cargo-test_final.txt` is the whole workspace at the last commit of code, exit 0:
131 tests passed, 2 ignored (the two child writers of the kill tests): adb 1; psitri 43
(lib 4, `big_engine` 8, `conformance` 8, `delta_interop` 1, `limits` 2,
`merged_cursor` 3, `recovery` 2, `threads` 3, `transactions` 12) and 6 doc tests; sal 16;
sal_art_ref 62 (lib 11, `compaction` 4, `concurrent` 4, `crash` 5, `interop` 12,
`writer_interop` 20, `writer_limits` 2, `writer_model` 1, `writer_smoke` 3) and 3 doc
tests. The numbers of the stress, recovery and limits tests quoted in row 10 are from
`cargo-test_psitri_nocapture.txt` (the same tests with their output shown).
`cargo-clippy.txt`: no warnings. The first version's evidence for rows 3 and 8 is
`logs/2026-12-02_rust-port-api/`.

Two runs before that one failed, each in one test, and both failures are kept:
`cargo-test_failed_the-lock-held-for-an-instant.txt` (the engine's stress test: the
generator could not lock a file of a store that had just been closed) and
`recovery_3x_failed_the-torn-copy.txt` (the kill test: the C++ read a page of zeros
after its `full_verify`). Their causes and what was done are in the mismatches (the
first two entries) and the decisions; `cargo-test_before-the-last-change-to-psitri.txt`
is a whole run before either, exit 0.

Logs of the second pass of 2026-12-02 (rows 4, 5, 7):
`logs/2026-12-02_rust-port-concurrency-compaction-recovery/` (`SUMMARY.txt` says
what each file is). `cargo-test_final.txt` is the whole suite, exit 0 (sal 13,
sal_art_ref 11, compaction 3, concurrent 3, crash 5, interop 12, writer_interop
20, writer_limits 2, writer_model 1, writer_smoke 3, doc tests 3); it was run
before `cargo fmt` and a change of one comment, after which everything but
`interop` and `writer_interop` was run again
(`cargo-test_after-fmt_all-but-interop.txt`).

| Step | State | Evidence |
|---|---|---|
| 1. Layout crate | done for the Large Engine and what it uses of SAL | `rust/sal`, `rust/sal_art_ref`: 102 compile-time `const _: () = assert!(...)` items, plus 13 per `allocator_state` layout from one macro (every `SAL_PIN_LAYOUT` number for both line sizes, every `static_assert(sizeof ...)` of the ported headers, field offsets); unit tests `cargo test -p sal --lib` 6 passed, `-p sal_art_ref --lib` 7 passed (bitfield decoding, node views on synthetic nodes) |
| 2. Read-only reader, Large Engine | done; see the gaps above | `cargo test` in `rust/`: `tests/interop.rs` 12 passed. `interop_{empty,one,prefix,random100k,dense,large,multiroot,churn,commits,subtree_typed}`: 10 shapes x seeds 1,2,3 = 30 stores written by `rust/interop/cpp/psitri_interop_gen` (which first checks each against the C++ reader); per store: forward and reverse scan, `get` of every key, absent keys, 1,000 `lower_bound`/`upper_bound` probes per root with the `next`/`prev` after each, all against a `BTreeMap`; files byte-identical before and after. `refuses_stores_it_must_not_read`, `a_damaged_store_gives_errors_not_panics`. `cargo clippy --all-targets`: no warnings (one justified `allow`: `Cursor::next`). Log: `logs/2026-12-01_rust-port-reader-smoke/cargo-test.txt`. Smoke benchmark, random `get`, ns/op median of 9 passes, C++ / Rust: 2,211 keys 72 / 67; 556,940 keys 336 / 386; 96,560 keys (the 100k shape) 430 / 463 (`SUMMARY.txt` in the same directory) |
| 3. Engine traits and conformance cases | done for the Large Engine. Written on one thread, against the single-threaded engine; on the threaded engine, with real threads in the three cases the C++ runs with one, since the third pass (row 10). The evidence in this row is the first version's | `rust/adb` (520 lines, no dependency, no `unsafe`): the 22 traits `KvCursor`, `MergeableCursor`, `KvTree`, `SharedSnapshot`, `KvWriter`, `KvTransaction`, `AbortableTransaction`, `KvWriteSession`, `KvReadSession`, `KvDatabase`, `OpenableDatabase`, `KvEngine`, `OpenableEngine`, `RangeReader`, `RangeCursor`, `RangeEngine`, `RootHandle`, `MultiRootTransaction`, `TreeSnapshots`, `StorableType`, `AnyValue`, `TypedValues`, each with the C++ concept it mirrors and its run-time contract. `rust/psitri`: `lib.rs` (244: `Engine`, `RangeEngine`, `EngineConfig`, `EngineTransaction`, `OpenMode`, `SyncMode`, `Error`, `ABOVE_EVERY_KEY`, `MAX_KEY_SIZE`, the `*For<E>` aliases; `BigEngine: Engine + RangeEngine` asserted at compile time), `engines/big.rs` (1,738: `BigEngine`, `Config`, `Database`, `WriteSession`, `ReadSession`, `Transaction`, `RootEditor`, `WriteTransaction`, `Tree` / `SharedTree`, `Cursor`, `AnyValue`), `engines/owned_session.rs` (94, the `unsafe`). `sal_art_ref`: `radix_engine/value_range.rs` (275: range reads), `radix_engine_mut/handles.rs` (242: detached transactions, trees in no root, `upsert_subtree`, root exchange). Evidence, `cargo test` of the whole workspace on 2026-12-02 (`logs/2026-12-02_rust-port-api/cargo-test.txt`, exit 0): **`tests/conformance.rs` 8 passed**: every case of `tests/api/conformance.cpp` that applies to the Large Engine, generic over the traits and instantiated for `BigEngine` (bytes, transactions, snapshots, bounds, reopen and read-only reopen; root exchange and multi-root rollback; value ranges with the C++ table of ten offset/length cases through a transaction, a root editor, a snapshot and a cursor, borrowed without a copy; the allocator's configuration; 65,536-byte values and the 1,024-byte key limit). Not ported from that file: the reader thread (a reader on the same thread instead), `pinned_value`, the legacy `get(key, std::string*)`, and the negative `static_assert`s on four deliberately broken bundles (two `compile_fail` doc tests say a non-engine is refused). **`tests/big_engine.rs` 7 passed**: ranges of values of 0 bytes to 70 MiB (in a page, in one allocation, in a head and chunks) through a transaction, a snapshot, a cursor's point read and a cursor's position, around every boundary between allocations (found by where the lent bytes stop being contiguous), again from a read-only open, and on the C++ generator's `large` shape (33, 40, 70 MiB as the C++ chunked them); trees in no root, subtrees (also under a 400-byte key, also empty), `primary().set_root`, `set_root(index, tree)`, the node's root list, then the store **given to the C++: `--verify` passes with objects allocated = objects reachable**, and after everything is removed and every root emptied, 0 objects allocated; the node's reads through a `PooledDeltaStore` with marks, `MergedCursor` over a tree and over `EmptyCursor`, its three seek kinds, against a model; a cursor walked in runs of 1 to 400 steps with turns; the rules of the handles (a second writer on a root, a write from a read's callback, closing, a foreign tree, typed values); a store of 8 segments that fills (`StorageFull` before anything changed, the transaction and the store usable, a `DeltaTransaction` whose commit is refused publishes nothing). Mutation check (not part of the suite): 18 deliberate faults in `MergedCursor`, `DeltaTransaction`, `DeltaStore`, `big::Cursor`, the range reads and the reference counting of `handles.rs`; the 14 that change behaviour each failed at least one test, the other 4 (in the cursor's read-ahead) only cost time. `cargo clippy --all-targets`: no warnings (`cargo-clippy.txt`; the `allow`s are `should_implement_trait` on the C++-named `next`, and `unsafe_code` for the one module) |
| 4. Reader locking and sessions | done in one process: sessions on any number of threads, the read lock and the queue of emptied segments, snapshots taken and released on reader threads while a writer commits, root publication under the C++'s two locks. Not done: readers in another process (the C++ excludes them too) | `rust/sal`: `mapped_memory/read_lock_queue.rs` (the lock word, `set_low_bits` / `set_high_bits` as 64-bit adds, the queue), `allocator_session.rs` (lazy lock, `get_root`, `start_transaction`, `transaction_commit`), `allocator.rs` (`Reader`, the root locks); `rust/sal_art_ref`: `ReadSession`, `Snapshot`. `Send`/`Sync` asserted at compile time. Unit tests (`cargo test -p sal --lib`, 13 passed): the lock word from two threads (200,000 locks against 200,000 broadcasts), what a held lock holds back, a position behind the queue, the queue wrapping and full, a control block counted, moved and stamped from eight threads. **`tests/concurrent.rs`, 3 passed** (`cargo-test_final.txt`): 6 reader threads beside 1 writer, seeds 1, 2, 3, 10 s each, once without and once with the compactor (60 s of workload in all): per seed 1.2 to 1.7 million writer operations in 17,700 to 25,400 commits (1 in 10 transactions aborted; upserts with values in the page, in records of their own and of 40 to 240 KB, removes, range removes), 7,200 to 11,500 snapshots taken and read in full (26 to 42 million entries per seed), 1,750 to 2,770 kept snapshots read again later and released on the reader's thread; **every snapshot was the tree of the commit whose number it came with** (entry count, key order, checksum of all keys and values, a point read of every 16th key, against what the writer published for that commit); afterwards the final tree equals the model, the C++ `--verify` accepts the store, and with everything removed and released **0 objects are allocated** (and the C++ reports `objects 0 0`). In release with 16 readers, seeds 4 and 5, 15 s each, both variants: passed (`concurrent_release_16-readers.txt`: 10,100 to 21,500 snapshots per seed). `two_writers_on_two_roots`: 2 writers x 300 commits, each reading the other's root, a second transaction on a root refused; C++ `--verify`. **ThreadSanitizer and Miri: not run** (not installed; see the gaps) |
| 5. Allocator, sync, recovery | done. Allocator, sessions, sync and commit, clean close as before; **recovery** (`app_crash`, `power_loss`, `full_verify`; `deferred_cleanup` does nothing, as in C++) and checksums are new | Earlier evidence (allocator, sync, limits): `writer_smoke` 3 passed, `writer_limits` 2 passed (the full-store test now also shows the compactor giving the space back: 4 segments freed, a 20 MB write that was refused admitted under the same limit). `rust/sal/src/recovery.rs`, `shutdown_record.rs` (process stopped / system stopped by boot session), XXH3 in `alloc_header.rs`. **`tests/crash.rs`, 5 passed** (`cargo-test_final.txt`; a second run with three times the kills on seeds 4, 5, 6: `crash_3x_seeds-4-5-6.txt`, 5 passed, 117 kills). Default run, 39 kills (`SIGKILL` 0 to 4,000 ms after the first acknowledged commit; the writer logs each commit's number with `fsync` after `commit` returns; 12 of the 39 stores had reused segments, i.e. a compactor that had run): **(1) Rust writer, Rust recovery, 15 kills** (12 with `sync_mode` fsync, 3 with none): recovery ran as `app_crash`, the root is commit R with R = last acknowledged or the one after, the tree equals the workload's model after R commits key by key, objects allocated = objects the root reaches, a write session works; **(2) the C++ `--verify` accepts each of the 15 after the Rust recovery**; **(3a) Rust writer, C++ recovery, 9 kills**: `--recover auto` reports `app_crash`, content as the model, then `--verify`, then read by the Rust; **(3b) C++ writer (`--crash-writer`), Rust recovery, 9 kills**: as (1), then `--verify`; **simulated power loss, 6 kills** of an fsync writer (control blocks overwritten with garbage, root record put back to never committed, garbage or a fabricated newer copy of an object behind each segment's last sync header): the Rust `power_loss` recovery and, on a copy, the C++ one (`--recover power_loss fsync`) rebuild the same tree, R as above; `--verify` on both. **`full_verify_refuses_a_flipped_bit`**: a store written with `checksum_on_commit` and compacted (every moved object checksummed) passes the Rust `full_verify`, the C++ `--verify` (its full_verify checks the Rust's object checksums) and `--verify-power-loss` (the Rust's sync checksums); one bit flipped in the payload of a live object with a checksum, 6 times: the Rust refuses each (`Error::Recovery`, "checksum"), the C++ refuses the first (the only one tried), and with the bit put back the store verifies again |
| 6. Large Engine writer | done: upsert, remove, range remove, typed values, a subtree built and attached, snapshots, commit, abort; all router tiers; large values. Not done: sub-transactions, editing an existing subtree, typed hooks (see the gaps) | `rust/sal_art_ref`: `radix_engine_mut.rs`, `leaf_page_mut.rs`, `radix_nodes_mut.rs`; unit tests `cargo test -p sal_art_ref --lib` 10 passed (page operations against a model with `validate_invariants` after each; a split's halves; every router tier round-trips, grows and shrinks by the rules). `writer_interop` 20 passed, 691 s: **Rust-written stores**, the generator's 10 shapes (ported: `tests/common/shapes.rs`) x seeds 1,2,3 = 30 stores: created and filled by the Rust, `--verify` (read as written; read after `full_verify`; objects allocated = objects reachable), then 4 rounds of `--continue` (the C++ writes 200 to 1,700 operations per root in 1 to 3 commits), the Rust reads every root against the expected file (scan, reverse scan, `get` of every key, absent keys), writes as much again (upserts, removes, range removes, values up to 3 MiB) and closes, `--check`, and in rounds 0, 2 and 3 `--verify`; in round 1 the next `--continue` starts from the Rust's control blocks and segment metadata as they are. **C++-written stores**, the same 30 from the generator: opened read-write by the Rust, checked, modified, `--verify`, then the same 4 rounds. In all: 60 stores, 300 Rust read-write passes, 240 C++ `--continue`, 240 `--check`, 240 `--verify`, no difference. `writer_model` 1 passed: 3 seeds x 100,000 operations against a `BTreeMap` (upsert, remove, range remove incl. "to the end" and inverted, get, `lower_bound`/`upper_bound` with up to 5 `next`/`prev`, commit, 1 in 8 transactions aborted, about 1,050 commits, 140 aborts, 420 snapshots and 20 reopens per seed; snapshots of roots and of working trees held across later commits and read in full before release; the whole tree compared at every reopen); every router tier, pages, `key_val_node`s and chunks were in the trees (asserted); each seed's final store passes `--verify`. `writer_limits::nothing_is_left_when_everything_is_removed`: three roots filled (values of every class, 20,000 keys, a typed value, a subtree of 3,000), a snapshot of each, everything removed (by range and key by key) and committed: the snapshots still read everything and no object was freed; snapshots released: 0 objects allocated, 0 share counters, and `--verify` reports `objects 0 0`. `cargo clippy --all-targets`: no warnings (`cargo-clippy.txt`). Smoke benchmark, inserts/s and gets/s, C++ / Rust, three repetitions each: 1,000,000 inserts 1.2 to 1.6 M / 0.70 to 0.74 M, gets 2.1 to 2.5 M / 3.2 to 3.5 M; 5,000,000 inserts 0.79 to 0.89 M / 0.44 to 0.46 M, gets 1.35 to 1.47 M / 1.51 to 1.63 M; segment file after 5,000,000: 544 MiB / 9.2 GiB (`SUMMARY.txt`) |
| 7. Compactor | done: the compactor thread, the move protocol, freed-space accounting, recycling through the read-lock queue, truncation of the free tail at close, checksums on compaction, the dispatch hint. Not done: provider and release threads, pinning, hole punching, read-cache promotion | `rust/sal/src/compactor.rs`, `segment_thread.rs`; `Allocator::take_segment` / `claim_segments` / `provider_process_recycled_segments`. **`tests/compaction.rs`, 3 passed** (`cargo-test_final.txt`): **(1)** 5,000,000 inserts with a commit every 10,000: Rust segment file **384 MiB** at close (416 MiB at most while writing), the C++ generator's (`--bench-write`, optimized build) **512 MiB**; ratio 0.75 (limit 1.5; the other three runs of the suite: 384 / 640, 384 / 576, and on a loaded machine 448 / 576 with 576 MiB at most); before the compactor: 9.2 GiB. The store then passes `--verify` with 5,000,000 keys. Without the compactor 500,000 inserts leave 544 MiB, with it 160. **(2)** the reader/writer stress with the compactor: row 4 (5 to 6 segments at most, where the same runs without it reach 92 to 121). **(3)** `--verify` after compaction: in (1), (2), and every store of `writer_interop` (20 passed, the compactor thread running in every Rust open: 60 stores, 300 Rust read-write passes alternating with 240 C++ `--continue`), `writer_model`, `writer_smoke`. **(4)** stores the C++ wrote (`churn`, `random100k`, `large`, `subtree_typed`, `dense` x seeds 1, 2, 3 = 15) compacted by `Database::compact_now(0)` twice: every object moved each time (e.g. churn-1: 27,215 objects, 2 segments emptied, segment file 192 to 64 MiB), no object lost or gained, content as expected before, between and after, `--verify`, then `--continue` and `--verify` again. Unit test: a compacted page is smaller, holds the same, and is as large as `compact_size` says. **Inserts per second** (`bench/bench_write_run1.txt`; smoke: a machine in use, three repetitions, in order): 1,000,000 inserts: before the three changes of the decisions 422 / 758 / 771 thousand, after 644 / 962 / 947, C++ 1,110 / 1,545 / 1,394; 5,000,000: before 500 / 277 / 390, after 631 / 623 / 493, C++ 930 / 911 / 313 (the third repetition of each ran beside other work). Profiles: `bench/sample_before_4M-inserts.txt` (a quarter of the writer's samples in `statvfs`), `bench/sample_after_4M-inserts.txt` (now: the path copy, and at commit the scan of dying pages for children, 18%) |
| 8. Transactions (`delta_store`, `merged_cursor`) | done: `DeltaStore` with marks, `freeze`, `at`, `PooledDeltaStore`, `MergedCursor` (and `EmptyCursor`), `TransientTransaction`, `DeltaTransaction` with savepoints, both paths of `remove_range` and the `bbd3c41c` fix, `apply_to`, `changed_keys`, `reset`. The store is a different data structure from the C++ one (see the decisions); its speed was not compared | `rust/psitri`: `delta_store.rs` (724), `merged_cursor.rs` (376), `transactions.rs` (528). Evidence, same run: **`tests/transactions.rs` 12 passed**: every case of `tests/api/transactions.cpp` but the benchmark, generic over the traits and instantiated for `BigEngine`: the half-open range in the engine's own, a transient and a delta transaction, inside a savepoint and outside; the bound above every key; a key over the limit refused when written; 12 seeds x 400 random operations (upsert, remove, get, both bounds, walks that change direction, a cursor held across writes, range removes, savepoints four deep) for each of the transient, the delta and the engine's own transaction against a `BTreeMap`, every read compared; a transient transaction on a tree in no root, its changes applied to a copy; 30 nested transactions folded into a delta transaction or dropped; the store read as it was at each of six marks; an empty root's cursor; a refused range remove, with a wrapper engine that refuses on request, after which point reads and cursors agree. The two cases with a second thread run on one (the "parallel" one is therefore not a test of parallelism). **`tests/delta_interop.rs` 1 passed, against the C++**: the generator's new `--delta-script <dir> <seed> <ops>` replays a seeded sequence through `psitri::delta_transaction<big_engine>` and prints every read; the Rust replays it through `DeltaTransaction<BigEngine>`; seeds 1 to 4 x 30,000 = **120,000 operations, 121,800 lines, identical** (35,596 upserts and 102 refused for a key over the limit, 14,517 removes, 16,605 point reads, 12,123 bounds each followed by up to four steps either way and past either end, 9,812 range removes of which 3,441 went to the engine's transaction, 142 from the beginning, 156 to the end and the rest empty or by single removals, 7,291 savepoints, 4,750 rollbacks, 3,605 releases, 441 closes out of order refused, 3,591 scans in both directions, 763 commits and 489 aborts each followed by a scan of the committed root, 2,479 cursors held across two later writes, 3,545 point reads through a positioned cursor followed by a step, 3,498 `changed_keys`, and the final committed state key by key). **`tests/merged_cursor.rs` 3 passed**: 600 random bases (0 to 80 keys) and deltas (0 to 120 writes, two in five of them tombstones, also for keys the base never had; some removing the whole base) over an in-memory base whose point reads move it, 100 deltas over `EmptyCursor`, and 40 Large Engine trees of up to 400 keys with a delta and a second delta stacked on the first merge: a new cursor's place, both scan directions with values, `lower_bound` and `upper_bound` of probes at, between, below and above the keys, walks of `next` and `prev` across both ends, point reads between steps, all equal to a `BTreeMap`. Unit tests `cargo test -p psitri --lib` 4 passed (the tree stays balanced, views and marks do not change, `Send + Sync`, the pool) |
| 9. Node | not here: the node is ported in the psibase checkout (`psinode-storage`, `psinode-native`). What it calls of psitri and what of that exists is the table near the end of this file; what those crates must change to build against this is the last section | `cargo check --offline -p psinode-storage -p psinode-native --all-targets` in a copy of the node's `rust/` pointing at this worktree: 3 errors, all `expected SharedTree, found Tree` (`logs/2026-12-02_rust-port-merge-threads/node-check_as-it-is.txt`); with those three lines changed in the copy: exit 0, and `cargo test --offline --no-fail-fast` of the two crates: 39 passed, 2 failed (the two tests that assert that recovery and commit checksums are missing; `node-test_with-three-lines-changed.txt`) |
| 10. The two lines of work merged; the public interface on threads; the node's gaps (third pass) | done: `rust/psitri` on the threaded engine; handles that are `Send + Sync` (a transaction stays on its thread); a second writer waits; recovery, `checksum_on_commit`, the fields of `storage_full` and `usage()`, and the compactor through `psitri::big`; a key over the limit removed is a miss; `try_commit`; a cursor's read-ahead in one buffer. Not done: typed values' hooks, the engine's own savepoints (see the gaps) | `rust/psitri/src/engines/big.rs` (2,486 lines), `owned_session.rs` (128, one `unsafe` expression), `sal_art_ref/src/radix_engine_mut/handles.rs` (319), `sal/src/allocator.rs` (`RootWriteLock`, `StorageUsage`, `storage_full`). `Send`/`Sync` asserted at compile time (`big.rs`, and doc tests on `psitri::Engine`, one of them `compile_fail`: a `Transaction` is not `Send`). **`tests/threads.rs`, 3 passed.** (1) what crosses threads: a write session made on one thread and used on another, a shared tree read by two threads through their own read sessions and its last copy dropped on a thread with no session (0 objects allocated afterwards), a tree, a cursor and an editor of one session used from three threads at once. (2) the waiting writer: `start_transaction`, `open_root` and `set_root` refuse a root the calling thread is writing, at once; `try_start_transaction` refuses a root another thread holds, `start_transaction` waits for it and sees what it committed; 2 and then 4 threads x 300 read-increase-write transactions on one root (every fifth also on a second root): no update lost. (3) **the stress test**, seeds 1, 2, 3, 6 s each, bounded by 4,000 commits a writer and by the clock: three write sessions on three threads and three roots, each written as the node writes it (root 0: changes kept in a `PooledDeltaStore`, folded into a copy by an editor, published by `tx.primary().set_root` and commit; root 1: an editor and `set_root`; root 2: the engine's transaction with upserts, removes, range removes, 1 in 10 aborted; values in the page, in records of their own, and of 20 to 50 KB); 4 reader threads, each with its own read session; the compactor running. Per seed: 3,520 to 3,770 commits; 3,350 to 6,180 committed roots read in full and held to what the writer recorded **for the commit whose number came with the tree** (count and a hash of every key and value); 3,270 to 3,530 shared trees handed over by the writers read forward and backward against the full model, with point reads; 1,680 to 2,930 of a writer's pending changes read through `MergedCursor` over the tree they are on; 1,690 to 1,760 `DeltaStore`s made on the reader's thread over a shared tree, with `lower_bound`, `upper_bound` and point reads; 22 million entries per seed; trees kept across later commits read again. Afterwards: every root equals its writer's model; `close`; **the C++ `--verify` accepts the store** (objects allocated = objects reachable); reopened, everything removed: **0 objects allocated**, and the C++ reports `objects 0 0`. In release with 8 readers, seeds 4 and 5, 45 s each (`threads_release_8-readers_45s.txt`): passed: 28,500 and 29,400 commits, 52,300 and 54,100 committed roots, 52,300 and 54,600 shared trees, 26,200 and 27,200 pending merges, 25,900 and 27,300 own deltas read and checked (393 and 417 million entries), the segment file at most 256 MiB. An injected fault (the editor's own reference not taken) was reported in the first second of a run (reads of freed objects) and removed. **`tests/recovery.rs`, 2 passed**: 12 kills (`SIGKILL` at a random moment up to 4 s after both roots acknowledged a commit) of a child process that writes through `psitri::big` with two threads on two roots, `checksum_on_commit` on, `sync_mode` fsync in 9 and none in 3; each store reopened with `Database::open`: a read-only open is refused; the read-write open reports `app_crash`; **each root is at its last acknowledged commit or the one after** (1 of 24 was one after), with exactly the workload's content after that many commits (81,608 commits in all); the store is written to again, closed cleanly, and **accepted by the C++ `--verify`**. With three times the kills on seeds 4, 5, 6, ten times over (`recovery_3x_seeds-4-5-6_run-1.txt` to `run-10.txt`): **360 kills, all passed** (91 of 720 roots one after; 4.2 million commits recovered). These ten rounds are after the compactor's copy was made whole before it is published; the round before that change failed at one kill of 36 (`recovery_3x_failed_the-torn-copy.txt`: the C++ read a page of zeros after its `full_verify`; cause and remedy in the mismatches). At about one failure in 330 kills before, 360 clean kills are no proof of the remedy; the unit test of the order of the compactor's writes is (`cargo test -p sal --lib compactor`). `the_recovery_modes_of_open`: a closed store opened with each of `None`, `DeferredCleanup`, `AppCrash`, `PowerLoss`, `FullVerify` through `open_with`; `recovery_performed()` says which ran. **`tests/limits.rs`, 2 passed**: against the generator's `--fill` and `--usage`. At a configured size of 256 MiB with values of 4 MiB: `which` (`configured_size`), `limit_bytes` (268,435,456), `disk_margin_bytes` and `os_error` equal; the Rust refused after 26 values with a file of 128 MiB, the C++ after 19 with 256 MiB (see the mismatches). With a disk margin no disk has: both refuse the first write, `which` `disk_space`, `limit_bytes` = `size_bytes` = 0, the margin as configured. `usage()` of each of the four stores opened read-only by both, with the limits it was made with and with others: 17 fields equal (8 comparisons). **`tests/big_engine.rs`, 8 passed** (7 before): `the_compactor_runs_under_the_public_interface` with the node's configuration: 600 MB written over 3 MB of live data, the segment file at most 128 MiB with the compactor and 608 MiB without, then compacted by hand (19 segments emptied); `try_commit` refused twice for a full store (`limit_bytes` in the error), the transaction still showing what it showed, then committed after it asked for less; removing a key of 1,025 bytes is a miss in a transaction and in an editor. **`conformance.rs` 8 and `transactions.rs` 12**: as in row 3 and row 8, with the reader thread of "bytes, transactions, snapshots, bounds, reopen", the reader thread of "a delta transaction commits exactly what it showed" and the four threads of "transient transactions run in parallel on one snapshot" as real threads. **The engine**: `sal` lib 16 passed (three new: the root write lock from several threads; where the compactor is asked to write a copy, which fails on the old order of its writes), `compaction.rs` 4 (new: pages changed after the compactor moved them, the control blocks rebuilt by both implementations), `concurrent.rs` 4 (new: four writers x 300 commits taking turns on one root with the waiting `start_transaction`; `try_start_transaction` found the root busy some dozens of times), `writer_limits` asserts the fields of a refusal; everything else as in rows 4 to 7, run again (the whole suite: 131 passed). **Smoke numbers** (a machine in use; `bench-scan.txt`, `bench-readers.txt`): a scan of 1,000,000 keys through `psitri::big::Cursor` 36 to 61 ns a key in four runs (96 before the read-ahead was put in one buffer; `sal_art_ref`'s cursor: 24), through `MergedCursor` 44 to 65; reader threads that each call `get_root` and drop the tree per read: 5.3 million reads/s with one thread, 4.8 million in all with eight (before a tree gave its reference back through its own session: 4.1 and 0.83); point reads through a tree adopted once: 10 million with one thread, 62 million in all with eight. **ThreadSanitizer: not run** (no nightly toolchain installed) |

## How to run what exists

The public interface on threads, recovery, limits (third pass of 2026-12-02):

```sh
# the C++ generator (now also --fill and --usage)
sh rust/interop/cpp/build.sh

cd rust
perl -e 'alarm 3300; exec @ARGV' cargo test                   # the workspace: about 25 minutes
perl -e 'alarm 600; exec @ARGV' cargo clippy --all-targets    # no warnings
perl -e 'alarm 900; exec @ARGV' cargo test -p adb -p psitri   # the public interface: under a minute

# threads: what crosses them, the waiting writer, the stress test (3 seeds x 6 s by default)
cargo test -p psitri --test threads -- --nocapture
PSITRI_STRESS_SECS=45 PSITRI_STRESS_OPS=1000000 PSITRI_STRESS_SEEDS=4,5 PSITRI_STRESS_READERS=8 \
  cargo test --release -p psitri --test threads -- --nocapture
#   PSITRI_STRESS_SECS: seconds per seed (6); PSITRI_STRESS_OPS: commits per writer at most (4000);
#   whichever comes first ends a seed

# recovery through Database::open: 12 kills of a child process by default
cargo test -p psitri --test recovery -- --nocapture
PSITRI_CRASH_ITERATIONS=3 PSITRI_CRASH_SEEDS=4,5,6 cargo test -p psitri --test recovery -- --nocapture
#   PSITRI_CRASH_COPY=1: keep each store as it is given to the C++ (db.before-verify), with
#   PSITRI_INTEROP_KEEP=1 to keep the directories; build/interop needs nothing else

# storage_full and usage() against the C++ (prints both sides' numbers)
cargo test -p psitri --test limits -- --nocapture
build/interop/psitri_interop_gen --fill /tmp/x 268435456 0 4194304 2>/dev/null
#   <dir> <max_database_size> <min_free_disk_space> <value size>: fills <dir>/db until refused
build/interop/psitri_interop_gen --usage /tmp/x/db ro 268435456 0 2>/dev/null   # or rw

# the compactor under the public interface, try_commit, the long key
cargo test -p psitri --test big_engine -- --nocapture

# the engine: a second writer waits (and the unit tests of the lock)
cargo test -p sal_art_ref --test concurrent a_second_writer -- --nocapture
cargo test -p sal --lib root_write_lock
cargo test -p sal --lib compactor            # where the compactor is asked to write a copy

# what the interface costs over sal_art_ref used directly (smoke)
cargo run --release -p psitri --example bench_scan -- /tmp/y 1000000

# the node crates against this worktree, in a copy (nothing of the node is touched)
mkdir -p /tmp/psitri-node-check && cd /Users/dlarimer/psibase-rust-node
rsync -a --exclude target --exclude .git rust/ /tmp/psitri-node-check/rust/
for d in external packages libraries programs wasm doc; do ln -s $PWD/$d /tmp/psitri-node-check/$d; done
cd /tmp/psitri-node-check/rust
sed -i '' 's#path = "../../../psitri-rust-api/rust/psitri"#path = "/Users/dlarimer/psitri-rust/rust/psitri"#' \
    psinode-storage/Cargo.toml
perl -e 'alarm 2400; exec @ARGV' cargo check --offline -p psinode-storage -p psinode-native --all-targets
```

A Rust program on several threads, as the node is put together:

```rust
use psitri::prelude::*;
use psitri::{big, MergedCursor, OpenMode, PooledDeltaStore, SyncMode};

let mut cfg = big::Config::default();
cfg.set_sync_mode(SyncMode::Fsync);
cfg.checksum_on_commit = 1;                    // as the node, whenever it syncs
cfg.max_database_size = 64 << 30;
let db = big::Database::open("state".as_ref(), OpenMode::CreateOrOpen, &cfg)?;   // recovers if it must
println!("{:?} {:?}", db.recovery_performed(), db.usage()?.bound);

std::thread::scope(|scope| -> Result<(), psitri::Error> {
    let (send, receive) = std::sync::mpsc::channel::<big::SharedTree>();
    scope.spawn({
        let db = db.clone();
        move || -> Result<(), psitri::Error> {
            let reader = db.start_read_session()?;        // one per reading thread
            for shared in receive {                       // a tree the writer handed over
                let mut pending = PooledDeltaStore::new();
                pending.put(b"mine", b"not committed").unwrap();
                let mut cursor = MergedCursor::new(pending.freeze(), reader.borrow_cursor(&shared)?);
                let mut more = cursor.seek_begin()?;
                while more { let _ = (cursor.key().len(), cursor.value()?); more = cursor.next()?; }
            }                                             // the last copy is dropped here
            Ok(())
        }
    });
    let writer = db.start_write_session()?;               // one per writing thread
    let mut tx = writer.start_transaction(0)?;            // waits for another thread's writer
    match tx.upsert(b"key", b"value") {
        Err(e) if psitri::is_storage_full(&e) => {
            let full = e.storage_full().unwrap();         // which, limit_bytes, size_bytes, ...
            eprintln!("{:?} {} of {}", full.which, full.size_bytes, full.limit_bytes);
        }
        other => other?,
    }
    tx.commit()?;
    send.send(writer.share(writer.get_root(0)?)).unwrap();
    Ok(())
})?;
db.close()?;                                              // sessions end, the compactor is joined
```


Sessions, the compactor and recovery (second pass of 2026-12-02):

```sh
# the C++ generator: the judge of every store below, and now also a writer that
# can be killed (--crash-writer) and an opener with a named recovery (--recover)
sh rust/interop/cpp/build.sh

# everything: about 20 minutes (writer_interop is 11 to 15 of them)
cd rust && perl -e 'alarm 3300; exec @ARGV' cargo test
perl -e 'alarm 600; exec @ARGV' cargo clippy --all-targets

# A. readers beside a writer (and beside the compactor): 60 s in all by default
cargo test --test concurrent -- --nocapture
PSITRI_STRESS_SECS=600 PSITRI_STRESS_SEEDS=1,2,3,4 PSITRI_STRESS_READERS=16 \
  cargo test --release --test concurrent -- --nocapture
#   PSITRI_STRESS_OPS: writer operations per seed at most (3,000,000)
#   the time is divided among the seeds and the two tests (with / without the compactor)

# B. the compactor
cargo test --test compaction -- --nocapture   # size against the C++ (5,000,000 inserts),
                                              # growth without it, C++ stores compacted
PSITRI_SIZE_INSERTS=1000000 cargo test --test compaction a_store_written_here -- --nocapture

# C. crash recovery: 39 kills by default (15 Rust->Rust, 9 Rust->C++, 9 C++->Rust,
#    6 simulated power losses), and full_verify against a flipped bit
cargo test --test crash -- --nocapture
PSITRI_CRASH_ITERATIONS=3 PSITRI_CRASH_SEEDS=4,5,6 cargo test --test crash -- --nocapture
PSITRI_INTEROP_KEEP=1 cargo test --test crash   # keep the stores (and writer.log, acked.log)

# by hand: a writer to kill, and what recovers it
build/interop/psitri_interop_gen --crash-writer /tmp/x 7 fsync 1000000 &   # kill -9 it
build/interop/psitri_interop_gen --recover /tmp/x/db <expected file> auto fsync
#   <auto|app_crash|power_loss|full_verify> <fsync|none>; prints "recovered <mode> objects <n> was_clean <0|1>"

# the write benchmark (the compactor runs in both)
build/interop/psitri_interop_gen_rel --bench-write /tmp/x 5000000 2>/dev/null
cd rust && cargo run --release --example bench_write -- /tmp/y 5000000
```

A reader on another thread, a recovery asked for, a compaction on demand:

```rust
use sal_art_ref::{Database, OpenMode, OpenOptions, RecoveryMode, default_config};
let db = Database::open_with_options("store", OpenMode::OpenExisting, default_config(),
    OpenOptions { recovery: RecoveryMode::None, compactor: true })?;   // None: as the shutdown record says
println!("{:?}", db.recovery_performed());
std::thread::scope(|scope| {
    scope.spawn(|| -> sal_art_ref::Result<()> {
        let mut session = db.start_read_session();
        let (snapshot, commit) = session.snapshot_versioned(0)?;  // held: reads the same from now on
        let tree = session.snapshot_tree(&snapshot)?;             // borrowed: the read lock is held
        let _ = (tree.get(b"key")?, commit);
        session.release_snapshot(snapshot)                        // gives the lock back
    });
    let mut writer = db.start_write_session()?;                   // on this thread
    let mut tx = writer.start_transaction(0)?;
    tx.upsert(b"key", b"value")?;
    let _commit = tx.commit_versioned()?;
    writer.finish()
})?;
let stats = db.compact_now(0)?;      // every segment nobody writes; the thread does it by thresholds
db.close()?;                         // stops the compactor, closes, writes the clean record
```

The engine traits, the public interface and the transaction layer (steps 3 and 8; the
numbers of `bench_scan` below are the first version's, the third pass's are in the
status table; of the table of changed files, the functions listed for `handles.rs` are
the first version's too: that file now deals in references the caller owns, and its
documentation lists what it has):

```sh
# the C++ generator; it now also needs libraries/art (for <psitri/transactions.hpp>)
sh rust/interop/cpp/build.sh

cd rust
perl -e 'alarm 600; exec @ARGV' cargo test -p adb -p psitri     # everything of this step: under 10 s
perl -e 'alarm 3400; exec @ARGV' cargo test                    # the workspace: 96 tests (adb 1, psitri 35 and 4 doc
                                                               # tests, sal 6, sal_art_ref 48 and 2 doc tests), 17 min
                                                               # on 2026-12-02 beside another suite
perl -e 'alarm 600; exec @ARGV' cargo clippy --all-targets     # no warnings
cargo test -p psitri --test conformance      # tests/api/conformance.cpp, ported
cargo test -p psitri --test transactions     # tests/api/transactions.cpp, ported
cargo test -p psitri --test merged_cursor    # MergedCursor against a BTreeMap
cargo test -p psitri --test delta_interop -- --nocapture   # against the C++, prints the counts
PSITRI_DELTA_SEEDS=5,6,7,8,9 PSITRI_DELTA_OPS=200000 cargo test -p psitri --test delta_interop
cargo test -p psitri --test big_engine       # ranges, trees in no root, the node's calls, handles
# without a generator delta_interop and two parts of big_engine print SKIPPED and pass

# the C++ side of the differential test by hand: every read of a scripted
# delta_transaction, and the committed state at the end
build/interop/psitri_interop_gen --delta-script /tmp/x 1 30000 2>/dev/null | less

# what the interface costs over sal_art_ref used directly (smoke)
cargo run --release -p psitri --example bench_scan -- /tmp/y 1000000
```

Smoke numbers of `bench_scan` (1,000,000 keys of 24 bytes, values of 16; release build;
one run on a machine that was running another test suite at a load average near 40, so
only the ratios mean anything; `logs/2026-12-02_rust-port-api/bench-scan.txt`):

| | `psitri::big` | `sal_art_ref` directly |
|---|---|---|
| forward scan with every value | 72 ns/key (`Cursor`); 81 ns/key (`MergedCursor` over it, empty delta) | 33 ns/key |
| random point read | 960 ns | 1,190 ns (the same within the noise) |
| the scan before the cursor read ahead (one descent per step) | 2,174 ns/key, at a higher load | 30 ns/key |

A Rust program against the public interface:

```rust
use psitri::prelude::*;                       // the traits
use psitri::{big, BigEngine, DeltaTransaction, OpenMode, ABOVE_EVERY_KEY};

let db = big::Database::open("store".as_ref(), OpenMode::CreateOrOpen, &big::Config::default())?;
let writer = db.start_write_session()?;
let before = writer.get_root(0)?;             // an owned snapshot; Clone shares it

let mut tx = DeltaTransaction::<BigEngine>::new(&writer, 0)?;   // changes kept aside
tx.upsert(b"key", b"value")?;
let point = tx.save();
tx.remove_range(b"a", ABOVE_EVERY_KEY)?;      // [low, high); "to the end"
tx.rollback(&point)?;
let mut cursor = tx.snapshot_cursor()?;       // MergedCursor: the root with the changes
let mut more = cursor.lower_bound(b"k")?;
while more { /* cursor.key(), cursor.value()?, cursor.get_value(|bytes| ..)? */ more = cursor.next()?; }
tx.commit()?;                                 // applied in key order, published once

assert!(before.get(b"key")?.is_none());       // the snapshot is as it was
let part = writer.get_root(0)?.get_range(b"key", 1, 3)?;        // bytes [1, 4) of the value
db.close()?;                                  // or drop every handle
```

Generic code is written against the traits, as the tests are:
`fn f<E: psitri::Engine>(session: &E::WriteSession) where E::Error: Debug`, with
`psitri::{DatabaseFor<E>, ConfigFor<E>, SnapshotFor<E>}` for the C++ aliases.

What was changed in files that existed (everything else is new files):

| File | Change |
|---|---|
| `rust/Cargo.toml` | `adb` and `psitri` added to the workspace members; two comment lines |
| `rust/Cargo.lock` | the two packages |
| `rust/sal_art_ref/src/radix_engine.rs` | 4 lines after the `use` block: `mod value_range;` and `pub use value_range::{value_slice, READ_ALL};` (new file `radix_engine/value_range.rs`: `Tree::at`, `Tree::get_range`, `Tree::value_size`, `Cursor::value_range`, `Cursor::value_size`, `Cursor::get_range`) |
| `rust/sal_art_ref/src/radix_engine_mut.rs` | 4 lines after the `use` block: `mod handles;` and `pub use handles::DetachedTransaction;` (new file `radix_engine_mut/handles.rs`: `DetachedTransaction`; `WriteSession::{begin_detached, edit_detached, with_transaction, commit_detached, abort_detached, into_snapshot, snapshot_of, empty_snapshot, clone_snapshot, hold, exchange_root, upsert_subtree, publish_root, sync_mode}`) |
| `rust/sal_art_ref/src/lib.rs` | the re-exports: `value_slice`, `READ_ALL`, `DetachedTransaction` |
| `rust/interop/cpp/psitri_interop_gen.cpp` | `#include "delta_script.hpp"`, one `if` in `main` (`--delta-script`), four lines of the usage comment (the mode is the new file `delta_script.hpp`) |
| `rust/interop/cpp/build.sh` | `-I libraries/art/include`; the generator's object is rebuilt when `delta_script.hpp` is newer |

Nothing in `rust/sal`, nothing in `libraries/`. No existing function of `sal_art_ref`
was changed; the two new modules are children of the modules they extend, which is how
they reach private fields without anything being made `pub(crate)`.

The writer (steps 5 and 6):

```sh
# the C++ generator, as before (now also the writer tests' judge)
sh rust/interop/cpp/build.sh

# everything, reader and writer: about 15 minutes (the alternation tests are most
# of it), one store at a time in the system's temporary directory
cd rust && perl -e 'alarm 3400; exec @ARGV' cargo test
perl -e 'alarm 600; exec @ARGV' cargo clippy --all-targets

# the writer tests by file
cargo test --test writer_smoke     # empty store, small store, fsync + power-loss recovery, new header: 6 s
cargo test --test writer_limits    # reference counts down to nothing; a full store: 1 s
cargo test --test writer_model     # 3 x 100,000 random operations against a BTreeMap: 10 s
cargo test --test writer_interop   # 10 shapes x 3 seeds, both directions, 4 rounds each: 12 min
PSITRI_INTEROP_SEEDS=1 cargo test --test writer_interop -- rust_written_store::dense
PSITRI_MODEL_OPS=300000 PSITRI_MODEL_SEEDS=1,2,3,4 cargo test --test writer_model
PSITRI_MODEL_TRACE=1 cargo test --test writer_model -- --nocapture   # the tree at every reopen
PSITRI_INTEROP_KEEP=1 cargo test --test writer_limits                # keep the stores
# without a generator the differential parts print SKIPPED on stderr; the rest runs

# what the generator can do to a store somebody else wrote
build/interop/psitri_interop_gen --check <dir>/db <dir>/expected.txt    # read it, change nothing
build/interop/psitri_interop_gen --verify <dir>/db <dir>/expected.txt   # + full_verify recovery;
                                   # prints "objects <allocated before> <reachable after>"
build/interop/psitri_interop_gen --verify-power-loss <dir>/db <dir>/expected.txt
build/interop/psitri_interop_gen --continue <dir> <seed>   # write more, rewrite expected.txt
build/interop/psitri_interop_gen --fresh-header            # the bytes of a new `header` file

# the write smoke benchmark (same keys, same order, sync_mode none)
build/interop/psitri_interop_gen_rel --bench-write /tmp/x 1000000 2>/dev/null
cd rust && cargo run --release --example bench_write -- /tmp/y 1000000
```

A Rust program that writes:

```rust
use sal_art_ref::{Database, OpenMode, ABOVE_EVERY_KEY};
let mut db = Database::open("store", OpenMode::CreateOrOpen)?;   // or open_with(dir, mode, config)
let mut session = db.start_write_session()?;
let before = session.get_root(0)?;                // a snapshot: reads the same from now on
let mut tx = session.start_transaction(0)?;
tx.upsert(b"key", b"value")?;
tx.remove(b"other")?;
tx.remove_range_counted(b"a", ABOVE_EVERY_KEY)?;  // [lower, upper), "to the end"
let _ = tx.get(b"key")?;                          // and tx.cursor(), tx.tree()
tx.commit()?;                                     // or tx.abort()
let _ = session.snapshot_tree(&before).get(b"key")?;
session.release_snapshot(before)?;
session.finish()?;
db.close()?;
```

The reader (steps 1 and 2):

```sh
# the C++ generator (needs only the ucc headers; writes build/interop/)
sh rust/interop/cpp/build.sh

# everything: unit tests, the interop tests (about 90 s, one store at a time in
# the system temporary directory, removed after use), the doc test
cd rust && perl -e 'alarm 1800; exec @ARGV' cargo test
perl -e 'alarm 600; exec @ARGV' cargo clippy --all-targets

# interop options
PSITRI_INTEROP_SEEDS=1,2,3,4 cargo test --test interop          # other seeds
PSITRI_INTEROP_GEN=/path/to/psitri_interop_gen cargo test       # another generator binary
PSITRI_INTEROP_DIR=/dir cargo test   # pre-generated: /dir/<shape>-<seed>/{db,expected.txt}
PSITRI_INTEROP_KEEP=1 cargo test     # keep the generated stores
# without a generator the interop tests print SKIPPED on stderr and pass

# one store by hand, and what it is made of
build/interop/psitri_interop_gen /tmp/x 1 dense 2>/dev/null     # logs are noisy
cd rust && cargo run --release --example tree_stats -- /tmp/x/db

# the smoke benchmark (same keys, same order, both readers)
build/interop/psitri_interop_gen_rel --bench-get /tmp/x 2000000 2>/dev/null
cd rust && cargo run --release --example bench_get -- /tmp/x/db 2000000
```

Shapes (`psitri_interop_gen --shapes`): `empty` (a root never written, one
emptied, one committed empty), `one` (five roots of one key each: short, empty,
1,024 bytes, ...), `prefix` (groups under shared prefixes of 20 to 1,000 bytes,
chains of every prefix of a key; routers 115 to 148 deep), `random100k` (100,000
upserts, about 96,500 distinct keys of 0..1,024 bytes including the empty key,
values 0..300), `dense` (big-endian counters of 4, 8 and 2 bytes and
constructed fan-outs; all seven router encodings, checked by the test),
`large` (64 KiB, 2 MiB, 3 MiB, 5 MiB in one allocation; 33, 40 and 70 MiB
chunked; long keys with large values; a large value replaced by a small one and
the reverse), `multiroot` (roots 0, 1, 2, 5, 17, 511, 1023), `churn` (120,000
inserts, 90% removed over several commits, a whole key range removed, half
reinserted; a root filled, emptied and refilled; a root whose leftmost page
stays empty), `commits` (8 rounds of 3 commits with updates and removes, an
aborted transaction, and a close and reopen after each round), `subtree_typed`
(subtrees of 0, 1, 7, 300 and 20,000 keys, one under a 400-byte key; typed
values in the page and in records of their own).


## What the psibase node calls, and the Rust equivalent

From `libraries/psibase/native/src/psitriStorage.cpp` of the `psibase-rust-node` checkout
(read only). `usePsitri.cpp` calls psitri through that file's `storage::` wrapper and
nothing of psitri directly. The node's `Engine` is `psitri::big_engine`. "there" means
present and tested in `rust/psitri/tests`; the state column names the test where it is
not obvious. Rows that waited on threads, recovery, checksums, the numbers of
`storage_full` and `usage()`, or the compactor in the first version of this table are
marked **(third pass)**.

| The node's call (C++) | Rust (`psitri::big` unless said) | State |
|---|---|---|
| `static_assert(psitri::engine<Engine>)`, `psitri::range_engine<Engine>` | `psitri::Engine`, `psitri::RangeEngine`, asserted for `BigEngine` in `psitri/src/lib.rs` | there |
| the `requires` block: `create_temporary_tree`, `start_write_transaction(tree).get_tree()`, `upsert_subtree(k, tree)`, `start_transaction(0).primary().set_root(tree)` | the same names; all four used in `tests/big_engine.rs` and in the stress test | there |
| `Engine::database::open(path, open_mode::{read_only, create_only, open_existing}, cfg)` | `Database::open(dir, OpenMode::{ReadOnly, CreateOnly, OpenExisting}, &cfg)`; `open_with(.., OpenOptions { recovery, compactor })` for the C++ fourth argument | there |
| a store the node's last run did not close ("recovered by the engine on the next read-write open") | recovered by `open`, as `recover_before_use` decides; `recovery_performed()`; a read-only open refuses it | there **(third pass)**: `tests/recovery.rs` |
| `Engine::database::closed_cleanly(path)` | `Database::closed_cleanly(dir)` | there |
| `cfg.sync_mode = none / fsync / full` | `cfg.set_sync_mode(SyncMode::...)` (`EngineConfig`) | there; `full` never run |
| `cfg.checksum_on_commit = (sync != none)` | the field (`Config` derefs to `sal::RuntimeConfig`): each commit's sync header carries a checksum | there **(third pass)**: on in every store of `tests/recovery.rs`; the C++ verifies those stores |
| `cfg.enable_read_cache = false`, `cfg.max_pinned_cache_size_mb = 0` | the fields. Nothing is cached or pinned by the Rust; `max_pinned_cache_size_mb = 0` selects the compactor's unpinned threshold, as in C++ | there **(third pass)** |
| `cfg.max_database_size`, `cfg.min_free_disk_space` | the fields; honoured by admission | there (`tests/limits.rs`, `a_full_store_refuses_the_write_and_keeps_the_transaction`) |
| `catch (const psitri::storage_full& e)` reading `e.which`, `limit_bytes`, `size_bytes`, `disk_free_bytes`, `disk_margin_bytes` | `Err(e)` with `psitri::is_storage_full(&e)`; `e.storage_full()` gives `big::StorageFull { what, which, limit_bytes, size_bytes, disk_free_bytes, disk_margin_bytes, os_error }` | there **(third pass)**: compared with the C++ for both bounds; `size_bytes` at a size limit differs by the provider's behaviour (see the mismatches) |
| `engine->usage()`: `size_bytes`, `limit_bytes`, `bound`, `blocks_reserved` | `Database::usage()` -> `big::StorageUsage` with the C++ fields, on a read-only database too | there **(third pass)**: 17 fields equal to the C++'s on stores either wrote, read-only |
| `engine->start_write_session()` (three of them: the chain's writer, the cache root's writer thread, each owned writer) | `Database::start_write_session()`: a session of its own each time, `Send + Sync` | there **(third pass)**: three on three threads in the stress test |
| `engine->start_read_session()`, one per reading thread and a pool of 32 | `Database::start_read_session()`: a session of its own, taken at the first read | there **(third pass)** |
| `SerializedNativeAccess` (one gate; "SAL's session contract permits serialized cross-thread use") | a session serializes its own calls; a `Mutex` around it only where a sequence of calls must not interleave | there **(third pass)**: a session, a tree, a cursor and an editor used from other threads in `the_handles_cross_threads_as_the_node_moves_them` |
| a second `start_transaction` on a root (the node relies on the wait) | `start_transaction` waits for another thread's writer; `try_start_transaction` refuses; the calling thread's own writer is an error | there **(third pass)**: `a_second_writer_waits_for_the_first` |
| `writer.reset(); engine.reset()` | dropping the last handle, or `Database::close()` (reports errors; ends the sessions and joins the compactor) | there |
| `ws->start_transaction(0)`, `tx.upsert(k, v)`, `tx.commit()` | `start_transaction(0)`, `upsert`, `commit(self)` | there |
| `tx.primary().set_root(tree)` | `tx.primary().set_root(tree)` (`RootEditor`, `adb::RootHandle`) | there |
| `ws->get_root(i)` (`Snapshot`, `psitri::snapshot_for<Engine>`), `.get<std::string>(key)` | `get_root(i)` -> `Tree` (`SnapshotFor<BigEngine>`), `Tree::get(key)` | there |
| `ws->create_temporary_tree()` | `create_temporary_tree()` | there |
| `ws->start_write_transaction(tree)`: `edit.upsert`, `edit.remove`, `edit.upsert_subtree(key, tree)`, `edit.get_tree()` | `start_write_transaction(tree)` -> `WriteTransaction` with the same four | there |
| `ws->set_root(index, tree)` (published, not flushed) | `set_root(index, &tree)`; `set_root_synced` for the C++ third argument; waits for the root's writer as the C++ does | there |
| `ws->adopt(shared_tree)`, `ws->share(tree)`, `Engine::shared_tree` copied and dropped on any thread | `adopt(&shared)`, `share(tree)`, `SharedTree`: a type of its own, `Send + Sync`, bound to the database | there **(third pass)**; **the node must change three lines** (last section) |
| `rs->create_cursor(root)`, `rs->get_root(root)`, `rs->borrow_cursor(shared_tree)` | the same three; `rs.adopt(&shared)` for a tree of the reader's session | there |
| cursor: `lower_bound`, `prev`, `seek_last`, `seek_begin`, `next`, `key`, `is_subtree` | the same (`adb::MergeableCursor`) | there; a seek is a descent, a scan reads ahead in batches (36 ns a key against 24 for `sal_art_ref`'s cursor, smoke) |
| cursor: `value<std::string>()`, `get<std::string>(key)`, `get(key, callback)`, `get_value(callback)` | `value()`, `get(key)`, `get_with(key, callback)`, `get_value(callback)` | there |
| cursor: `value_size()` (negative for a subtree) | `value_size()` -> `Option<u64>` (`None` for a subtree) | there |
| cursor: `subtree_cursor()`, `subtree_shared()` | `subtree_cursor()`, `subtree_shared()` (and `subtree()` for a tree of the cursor's session) | there |
| `psitri::pooled_delta_store`: `put`, `erase`, `find` (`entry->removed`, `entry->value()`), `empty`, `bytes`, `clear` | `PooledDeltaStore` (derefs to `DeltaStore`): the same | there |
| `store->save()` -> `mark{root, size}`, `store->restore({root, size})`, `store->at({root, size})`, `store->freeze()` | `save()` -> `Mark`, `restore(&mark)`, `at(&mark)`, `freeze()` | there; **a `Mark` is a handle that owns what it marks, not two integers** |
| `for (it = pending.begin(); it != end; ++it)`: `it.key()`, `it.value().removed`, `it.value().value()` | `let mut it = view.begin(); while !it.is_end() { it.key(); it.value().removed; it.value().value(); it.advance(); }` or `view.for_each` | there |
| `psitri::merged_cursor<Cursor>(store->freeze(), session.borrow_cursor(tree))` | `MergedCursor::new(store.freeze(), session.borrow_cursor(&tree)?)`; a `View` is `Send + Sync`, so a writer's pending changes can be read on a reader's thread | there; on reader threads in the stress test **(third pass)** |
| `psitri::merged_cursor<EmptyCursor>` with the node's own `EmptyCursor` | `MergedCursor::new(view, psitri::EmptyCursor)` | there |
| the node's `seek` kinds through either cursor (`lower_bound`; `lower_bound` then `prev`, else `seek_last`; the same from `prefixEnd`) | the same calls; `tests/big_engine.rs::the_nodes_reads_through_changes_kept_aside` runs all three against a model | there |
| space given back after trees are dropped (the node drops old revisions) | the compactor runs from `open` to `close`; a dropped tree's objects are freed on the dropping thread | there **(third pass)**: `the_compactor_runs_under_the_public_interface`; no release thread (see the gaps) |

Not called by the node, ported because the task asked: `delta_transaction`,
`transient_transaction`, their savepoints, `remove_range`, `apply_to`, `changed_keys`,
`reset`; range reads (the node only asserts `range_engine`); `open_root`.

## What the node crates must change

`psinode-storage` and `psinode-native` were compiled against this worktree in a copy
(see "How to run"). **Compile errors: three, all of one kind.** With them fixed, both
crates and all their targets compile, and 39 of their 41 offline tests pass.

| # | Where (`psinode-storage/src/psitri_storage.rs`) | Error | Change |
|---|---|---|---|
| 1 | `:437` `Some(tree) => roots[i as usize] = retain(state, tree),` (`tree` from `list.subtree()?`) | `expected SharedTree, found Tree` | `retain(state, tree.share())`, or ask the cursor for it: `list.subtree_shared()?` (the C++ name) |
| 2 | `:1328` `top = retain(&state, reader.get_root(TOP_ROOT_INDEX)?);` | the same (`?` cannot convert `Tree` to `SharedTree`) | `reader.get_root(TOP_ROOT_INDEX)?.share()` |
| 3 | `:1329` `local = retain(&state, reader.get_root(LOCAL_ROOT_INDEX)?);` | the same | `reader.get_root(LOCAL_ROOT_INDEX)?.share()` |

The reason: `big::SharedTree` was an alias of `big::Tree` and is now a type of its own
(a tree that belongs to the database, with no session: `Send + Sync`, dropped on any
thread). `Tree::share(&self)`, `WriteSession::share(tree)`, `Cursor::share()` and
`Cursor::subtree_shared()` give one; `WriteSession::adopt(&shared)`,
`ReadSession::adopt(&shared)` and `ReadSession::borrow_cursor(&shared)` take one. Every
other name and signature the two crates use is as it was (`Database::open`,
`closed_cleanly`, `usage`, `start_write_session`, `start_read_session`, `get_root`,
`create_cursor`, `borrow_cursor`, `adopt`, `share`, `create_temporary_tree`,
`start_write_transaction`, `get_tree`, `upsert_subtree`, `set_root`,
`tx.primary().set_root`, `subtree`, `subtree_cursor`, `is_storage_full`, the delta
store and the merged cursor).

Two of the node's tests fail afterwards because they assert gaps that are closed, and
say so themselves (`psinode-storage/tests/storage_contract.rs`):

| Test | Asserts | Now |
|---|---|---|
| `durability_levels` (`:612`) | an open with `Durability::Flush` (so `checksum_on_commit`) is refused: "the engine accepted checksum_on_commit: remove allow_sync_without_checksums" | the open succeeds. `DatabaseConfig::allow_sync_without_checksums` can go |
| `a_store_that_was_not_closed_is_refused_and_left_as_it_is` (`:728`) | a read-write open of a store without a clean `shutdown` record is refused: "the engine recovered an unclean store" | it is recovered (`db.recovery_performed()` says how). A read-only open is still refused, with the same error |

What the node side can now do, and does not have to for the crates to compile:

- **`Rc` to `Arc`, the cells to mutexes** (NOTES.md, deviation 1): `big::Database`,
  `WriteSession`, `ReadSession`, `Tree`, `SharedTree`, `Cursor`, `WriteTransaction`,
  `psitri::View`, `Mark` and `MergedCursor<big::Cursor>` are `Send + Sync`. A
  `big::Transaction` is not `Send` (nor is `DeltaTransaction<BigEngine>`): start and
  end it on one thread, as `psitriStorage.cpp` does inside one function.
- **A reader per thread**: `db.start_read_session()` on that thread (or made
  elsewhere and moved); it takes its session slot at the first read. The store has 64.
- **The gate** (`SerializedNativeAccess`): a session serializes its own calls, so the
  gate is needed only around sequences that must not interleave.
- **A second writer on a root waits**; `try_start_transaction` refuses. A thread that
  asks for a root it is itself writing gets `Error::InvalidArgument`, at once.
- **`FullInfo`** from the error: `e.storage_full()` gives `which`
  (`big::StorageBound::{ConfiguredSize, DiskSpace}`), `limit_bytes`, `size_bytes`,
  `disk_free_bytes`, `disk_margin_bytes`, `os_error`.
- **`UsageInfo`** from `db.usage()?`: `limit_bytes`, `bound`, `blocks_reserved` and the
  rest of the C++ `storage_usage`; also on a database opened read-only.
  (`configured_bytes`, which `psitri_storage.rs:1431` reads as the limit, is still
  there; `limit_bytes` is the C++ field.)
- **`Error::StorageFull` is a tuple variant now** (`StorageFull(Box<StorageFull>)`);
  the crates only use `psitri::is_storage_full`, which is unchanged.
- **Recovery**: `big::Database::open_with(dir, mode, &cfg, big::OpenOptions { recovery,
  compactor })` for the C++ fourth argument; the plain `open` decides as the C++
  default does.
- **The compactor** runs from `open` to `close`; with the node's configuration
  (`max_pinned_cache_size_mb = 0`) it moves a segment's live objects when 16 MiB of it
  are dead (`compact_unpinned_unused_threshold_mb`).
- **`Mark`** still owns what it marks (NOTES.md, deviation 7): unchanged.
