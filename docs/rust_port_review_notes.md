# Rust port: notes for review

Kept while the port is worked on unattended (from 2026-12-02). Newest
decisions and open points first within each section. The plan is
`rust_port_plan.md`.

## Decisions made without you (please check)

Steps 4 and 7, and the recovery half of step 5 (2026-12-02, second pass): readers
beside a writer, the compactor, crash recovery.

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

Steps 4 and 7 and recovery (second pass of 2026-12-02). What the earlier lists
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
| 3. Engine traits and conformance cases | not started | |
| 4. Reader locking and sessions | done in one process: sessions on any number of threads, the read lock and the queue of emptied segments, snapshots taken and released on reader threads while a writer commits, root publication under the C++'s two locks. Not done: readers in another process (the C++ excludes them too) | `rust/sal`: `mapped_memory/read_lock_queue.rs` (the lock word, `set_low_bits` / `set_high_bits` as 64-bit adds, the queue), `allocator_session.rs` (lazy lock, `get_root`, `start_transaction`, `transaction_commit`), `allocator.rs` (`Reader`, the root locks); `rust/sal_art_ref`: `ReadSession`, `Snapshot`. `Send`/`Sync` asserted at compile time. Unit tests (`cargo test -p sal --lib`, 13 passed): the lock word from two threads (200,000 locks against 200,000 broadcasts), what a held lock holds back, a position behind the queue, the queue wrapping and full, a control block counted, moved and stamped from eight threads. **`tests/concurrent.rs`, 3 passed** (`cargo-test_final.txt`): 6 reader threads beside 1 writer, seeds 1, 2, 3, 10 s each, once without and once with the compactor (60 s of workload in all): per seed 1.2 to 1.7 million writer operations in 17,700 to 25,400 commits (1 in 10 transactions aborted; upserts with values in the page, in records of their own and of 40 to 240 KB, removes, range removes), 7,200 to 11,500 snapshots taken and read in full (26 to 42 million entries per seed), 1,750 to 2,770 kept snapshots read again later and released on the reader's thread; **every snapshot was the tree of the commit whose number it came with** (entry count, key order, checksum of all keys and values, a point read of every 16th key, against what the writer published for that commit); afterwards the final tree equals the model, the C++ `--verify` accepts the store, and with everything removed and released **0 objects are allocated** (and the C++ reports `objects 0 0`). In release with 16 readers, seeds 4 and 5, 15 s each, both variants: passed (`concurrent_release_16-readers.txt`: 10,100 to 21,500 snapshots per seed). `two_writers_on_two_roots`: 2 writers x 300 commits, each reading the other's root, a second transaction on a root refused; C++ `--verify`. **ThreadSanitizer and Miri: not run** (not installed; see the gaps) |
| 5. Allocator, sync, recovery | done. Allocator, sessions, sync and commit, clean close as before; **recovery** (`app_crash`, `power_loss`, `full_verify`; `deferred_cleanup` does nothing, as in C++) and checksums are new | Earlier evidence (allocator, sync, limits): `writer_smoke` 3 passed, `writer_limits` 2 passed (the full-store test now also shows the compactor giving the space back: 4 segments freed, a 20 MB write that was refused admitted under the same limit). `rust/sal/src/recovery.rs`, `shutdown_record.rs` (process stopped / system stopped by boot session), XXH3 in `alloc_header.rs`. **`tests/crash.rs`, 5 passed** (`cargo-test_final.txt`; a second run with three times the kills on seeds 4, 5, 6: `crash_3x_seeds-4-5-6.txt`, 5 passed, 117 kills). Default run, 39 kills (`SIGKILL` 0 to 4,000 ms after the first acknowledged commit; the writer logs each commit's number with `fsync` after `commit` returns; 12 of the 39 stores had reused segments, i.e. a compactor that had run): **(1) Rust writer, Rust recovery, 15 kills** (12 with `sync_mode` fsync, 3 with none): recovery ran as `app_crash`, the root is commit R with R = last acknowledged or the one after, the tree equals the workload's model after R commits key by key, objects allocated = objects the root reaches, a write session works; **(2) the C++ `--verify` accepts each of the 15 after the Rust recovery**; **(3a) Rust writer, C++ recovery, 9 kills**: `--recover auto` reports `app_crash`, content as the model, then `--verify`, then read by the Rust; **(3b) C++ writer (`--crash-writer`), Rust recovery, 9 kills**: as (1), then `--verify`; **simulated power loss, 6 kills** of an fsync writer (control blocks overwritten with garbage, root record put back to never committed, garbage or a fabricated newer copy of an object behind each segment's last sync header): the Rust `power_loss` recovery and, on a copy, the C++ one (`--recover power_loss fsync`) rebuild the same tree, R as above; `--verify` on both. **`full_verify_refuses_a_flipped_bit`**: a store written with `checksum_on_commit` and compacted (every moved object checksummed) passes the Rust `full_verify`, the C++ `--verify` (its full_verify checks the Rust's object checksums) and `--verify-power-loss` (the Rust's sync checksums); one bit flipped in the payload of a live object with a checksum, 6 times: the Rust refuses each (`Error::Recovery`, "checksum"), the C++ refuses the first (the only one tried), and with the bit put back the store verifies again |
| 6. Large Engine writer | done: upsert, remove, range remove, typed values, a subtree built and attached, snapshots, commit, abort; all router tiers; large values. Not done: sub-transactions, editing an existing subtree, typed hooks (see the gaps) | `rust/sal_art_ref`: `radix_engine_mut.rs`, `leaf_page_mut.rs`, `radix_nodes_mut.rs`; unit tests `cargo test -p sal_art_ref --lib` 10 passed (page operations against a model with `validate_invariants` after each; a split's halves; every router tier round-trips, grows and shrinks by the rules). `writer_interop` 20 passed, 691 s: **Rust-written stores**, the generator's 10 shapes (ported: `tests/common/shapes.rs`) x seeds 1,2,3 = 30 stores: created and filled by the Rust, `--verify` (read as written; read after `full_verify`; objects allocated = objects reachable), then 4 rounds of `--continue` (the C++ writes 200 to 1,700 operations per root in 1 to 3 commits), the Rust reads every root against the expected file (scan, reverse scan, `get` of every key, absent keys), writes as much again (upserts, removes, range removes, values up to 3 MiB) and closes, `--check`, and in rounds 0, 2 and 3 `--verify`; in round 1 the next `--continue` starts from the Rust's control blocks and segment metadata as they are. **C++-written stores**, the same 30 from the generator: opened read-write by the Rust, checked, modified, `--verify`, then the same 4 rounds. In all: 60 stores, 300 Rust read-write passes, 240 C++ `--continue`, 240 `--check`, 240 `--verify`, no difference. `writer_model` 1 passed: 3 seeds x 100,000 operations against a `BTreeMap` (upsert, remove, range remove incl. "to the end" and inverted, get, `lower_bound`/`upper_bound` with up to 5 `next`/`prev`, commit, 1 in 8 transactions aborted, about 1,050 commits, 140 aborts, 420 snapshots and 20 reopens per seed; snapshots of roots and of working trees held across later commits and read in full before release; the whole tree compared at every reopen); every router tier, pages, `key_val_node`s and chunks were in the trees (asserted); each seed's final store passes `--verify`. `writer_limits::nothing_is_left_when_everything_is_removed`: three roots filled (values of every class, 20,000 keys, a typed value, a subtree of 3,000), a snapshot of each, everything removed (by range and key by key) and committed: the snapshots still read everything and no object was freed; snapshots released: 0 objects allocated, 0 share counters, and `--verify` reports `objects 0 0`. `cargo clippy --all-targets`: no warnings (`cargo-clippy.txt`). Smoke benchmark, inserts/s and gets/s, C++ / Rust, three repetitions each: 1,000,000 inserts 1.2 to 1.6 M / 0.70 to 0.74 M, gets 2.1 to 2.5 M / 3.2 to 3.5 M; 5,000,000 inserts 0.79 to 0.89 M / 0.44 to 0.46 M, gets 1.35 to 1.47 M / 1.51 to 1.63 M; segment file after 5,000,000: 544 MiB / 9.2 GiB (`SUMMARY.txt`) |
| 7. Compactor | done: the compactor thread, the move protocol, freed-space accounting, recycling through the read-lock queue, truncation of the free tail at close, checksums on compaction, the dispatch hint. Not done: provider and release threads, pinning, hole punching, read-cache promotion | `rust/sal/src/compactor.rs`, `segment_thread.rs`; `Allocator::take_segment` / `claim_segments` / `provider_process_recycled_segments`. **`tests/compaction.rs`, 3 passed** (`cargo-test_final.txt`): **(1)** 5,000,000 inserts with a commit every 10,000: Rust segment file **384 MiB** at close (416 MiB at most while writing), the C++ generator's (`--bench-write`, optimized build) **512 MiB**; ratio 0.75 (limit 1.5; the other three runs of the suite: 384 / 640, 384 / 576, and on a loaded machine 448 / 576 with 576 MiB at most); before the compactor: 9.2 GiB. The store then passes `--verify` with 5,000,000 keys. Without the compactor 500,000 inserts leave 544 MiB, with it 160. **(2)** the reader/writer stress with the compactor: row 4 (5 to 6 segments at most, where the same runs without it reach 92 to 121). **(3)** `--verify` after compaction: in (1), (2), and every store of `writer_interop` (20 passed, the compactor thread running in every Rust open: 60 stores, 300 Rust read-write passes alternating with 240 C++ `--continue`), `writer_model`, `writer_smoke`. **(4)** stores the C++ wrote (`churn`, `random100k`, `large`, `subtree_typed`, `dense` x seeds 1, 2, 3 = 15) compacted by `Database::compact_now(0)` twice: every object moved each time (e.g. churn-1: 27,215 objects, 2 segments emptied, segment file 192 to 64 MiB), no object lost or gained, content as expected before, between and after, `--verify`, then `--continue` and `--verify` again. Unit test: a compacted page is smaller, holds the same, and is as large as `compact_size` says. **Inserts per second** (`bench/bench_write_run1.txt`; smoke: a machine in use, three repetitions, in order): 1,000,000 inserts: before the three changes of the decisions 422 / 758 / 771 thousand, after 644 / 962 / 947, C++ 1,110 / 1,545 / 1,394; 5,000,000: before 500 / 277 / 390, after 631 / 623 / 493, C++ 930 / 911 / 313 (the third repetition of each ran beside other work). Profiles: `bench/sample_before_4M-inserts.txt` (a quarter of the writer's samples in `statvfs`), `bench/sample_after_4M-inserts.txt` (now: the path copy, and at commit the scan of dying pages for children, 18%) |
| 8. Transactions (`delta_store`, `merged_cursor`) | not started | |
| 9. Node | not started | |

## How to run what exists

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
