# Rust port: notes for review

Kept while the port is worked on unattended (from 2026-12-02). Newest
decisions and open points first within each section. The plan is
`rust_port_plan.md`.

## Decisions made without you (please check)

Steps 3 and 8 (2026-12-02): the engine traits (`rust/adb`), the public interface with the
Large Engine behind it (`rust/psitri`), and the transaction layer. Written in a second
worktree (branch `rust-port-api`) while threads, the compactor and recovery were worked on
in another; the blocks headed "Steps 3 and 8" in the sections below are this worktree's.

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

Steps 3 and 8 (the public interface and the transaction layer). The first is about the
Rust writer, the rest about the C++ as it was ported.

- **`sal_art_ref::Transaction::remove` (Rust) refuses a key over 1,024 bytes** with
  `Error::InvalidArgument`; `docs/api/reference.md` says "reading or removing such a key
  is an ordinary miss". (Reading one is a miss in the Rust too. What the C++ engine's
  `remove` does with one was not looked up in its code.) `psitri::big` answers -1
  without asking the engine; the writer itself was left as it is, not being this
  worktree's file to change.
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

Steps 3 and 8 (the public interface and the transaction layer):

Of what the lists further down (written at steps 2 and 6) call unsupported, this step
added: byte-range reads of a value and `value_size`; trees that are in no root, their
editor, a tree stored under a key from a tree (`upsert_subtree`), a root replaced by a
tree. Those lists were left as they were written.

Waiting on the work in the other worktree (the trait surface is there; the Large Engine
behind it does what one thread can):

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

Steps 5 and 6 (the writer):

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

| Step | State | Evidence |
|---|---|---|
| 1. Layout crate | done for the Large Engine and what it uses of SAL | `rust/sal`, `rust/sal_art_ref`: 102 compile-time `const _: () = assert!(...)` items, plus 13 per `allocator_state` layout from one macro (every `SAL_PIN_LAYOUT` number for both line sizes, every `static_assert(sizeof ...)` of the ported headers, field offsets); unit tests `cargo test -p sal --lib` 6 passed, `-p sal_art_ref --lib` 7 passed (bitfield decoding, node views on synthetic nodes) |
| 2. Read-only reader, Large Engine | done; see the gaps above | `cargo test` in `rust/`: `tests/interop.rs` 12 passed. `interop_{empty,one,prefix,random100k,dense,large,multiroot,churn,commits,subtree_typed}`: 10 shapes x seeds 1,2,3 = 30 stores written by `rust/interop/cpp/psitri_interop_gen` (which first checks each against the C++ reader); per store: forward and reverse scan, `get` of every key, absent keys, 1,000 `lower_bound`/`upper_bound` probes per root with the `next`/`prev` after each, all against a `BTreeMap`; files byte-identical before and after. `refuses_stores_it_must_not_read`, `a_damaged_store_gives_errors_not_panics`. `cargo clippy --all-targets`: no warnings (one justified `allow`: `Cursor::next`). Log: `logs/2026-12-01_rust-port-reader-smoke/cargo-test.txt`. Smoke benchmark, random `get`, ns/op median of 9 passes, C++ / Rust: 2,211 keys 72 / 67; 556,940 keys 336 / 386; 96,560 keys (the 100k shape) 430 / 463 (`SUMMARY.txt` in the same directory) |
| 3. Engine traits and conformance cases | done for the Large Engine, on one thread; threads, recovery, checksums and the compactor are the other worktree's (see the gaps and the table of the node's calls) | `rust/adb` (520 lines, no dependency, no `unsafe`): the 22 traits `KvCursor`, `MergeableCursor`, `KvTree`, `SharedSnapshot`, `KvWriter`, `KvTransaction`, `AbortableTransaction`, `KvWriteSession`, `KvReadSession`, `KvDatabase`, `OpenableDatabase`, `KvEngine`, `OpenableEngine`, `RangeReader`, `RangeCursor`, `RangeEngine`, `RootHandle`, `MultiRootTransaction`, `TreeSnapshots`, `StorableType`, `AnyValue`, `TypedValues`, each with the C++ concept it mirrors and its run-time contract. `rust/psitri`: `lib.rs` (244: `Engine`, `RangeEngine`, `EngineConfig`, `EngineTransaction`, `OpenMode`, `SyncMode`, `Error`, `ABOVE_EVERY_KEY`, `MAX_KEY_SIZE`, the `*For<E>` aliases; `BigEngine: Engine + RangeEngine` asserted at compile time), `engines/big.rs` (1,738: `BigEngine`, `Config`, `Database`, `WriteSession`, `ReadSession`, `Transaction`, `RootEditor`, `WriteTransaction`, `Tree` / `SharedTree`, `Cursor`, `AnyValue`), `engines/owned_session.rs` (94, the `unsafe`). `sal_art_ref`: `radix_engine/value_range.rs` (275: range reads), `radix_engine_mut/handles.rs` (242: detached transactions, trees in no root, `upsert_subtree`, root exchange). Evidence, `cargo test` of the whole workspace on 2026-12-02 (`logs/2026-12-02_rust-port-api/cargo-test.txt`, exit 0): **`tests/conformance.rs` 8 passed**: every case of `tests/api/conformance.cpp` that applies to the Large Engine, generic over the traits and instantiated for `BigEngine` (bytes, transactions, snapshots, bounds, reopen and read-only reopen; root exchange and multi-root rollback; value ranges with the C++ table of ten offset/length cases through a transaction, a root editor, a snapshot and a cursor, borrowed without a copy; the allocator's configuration; 65,536-byte values and the 1,024-byte key limit). Not ported from that file: the reader thread (a reader on the same thread instead), `pinned_value`, the legacy `get(key, std::string*)`, and the negative `static_assert`s on four deliberately broken bundles (two `compile_fail` doc tests say a non-engine is refused). **`tests/big_engine.rs` 7 passed**: ranges of values of 0 bytes to 70 MiB (in a page, in one allocation, in a head and chunks) through a transaction, a snapshot, a cursor's point read and a cursor's position, around every boundary between allocations (found by where the lent bytes stop being contiguous), again from a read-only open, and on the C++ generator's `large` shape (33, 40, 70 MiB as the C++ chunked them); trees in no root, subtrees (also under a 400-byte key, also empty), `primary().set_root`, `set_root(index, tree)`, the node's root list, then the store **given to the C++: `--verify` passes with objects allocated = objects reachable**, and after everything is removed and every root emptied, 0 objects allocated; the node's reads through a `PooledDeltaStore` with marks, `MergedCursor` over a tree and over `EmptyCursor`, its three seek kinds, against a model; a cursor walked in runs of 1 to 400 steps with turns; the rules of the handles (a second writer on a root, a write from a read's callback, closing, a foreign tree, typed values); a store of 8 segments that fills (`StorageFull` before anything changed, the transaction and the store usable, a `DeltaTransaction` whose commit is refused publishes nothing). Mutation check (not part of the suite): 18 deliberate faults in `MergedCursor`, `DeltaTransaction`, `DeltaStore`, `big::Cursor`, the range reads and the reference counting of `handles.rs`; the 14 that change behaviour each failed at least one test, the other 4 (in the cursor's read-ahead) only cost time. `cargo clippy --all-targets`: no warnings (`cargo-clippy.txt`; the `allow`s are `should_implement_trait` on the C++-named `next`, and `unsafe_code` for the one module) |
| 4. Reader locking and sessions | not started | |
| 5. Allocator, sync, recovery | allocator, sessions (one at a time), sync and commit, clean close: done. Recovery: not started | `rust/sal`: `allocator.rs` (create/open/close, segments, roots, limits), `allocator_session.rs` (allocation, `modify`, reference counts, admission, `segment::sync`, commit), `block_allocator.rs`, `control_block_alloc.rs`, `implicit_ref_pool.rs`, `shutdown_record.rs`. Evidence, all in `cargo test` of 2026-12-02 (`logs/2026-12-02_rust-port-writer-smoke/cargo-test.txt`, 786 s, exit 0; every store below is judged by the C++ generator built with assertions on): `writer_smoke` 3 passed: an empty store created, reopened and closed by the Rust is accepted by `--verify` with 0 objects; a store of three rounds of 4,000 upserts (one aborted) likewise, 320 objects allocated and 320 reachable; stores written with `sync_mode` fsync, msync_sync and none (36 commits over 3 opens each, a 34 MiB value, updates and removes of synced pages) pass `--verify-power-loss` (roots rebuilt from the Rust's sync headers) and then `--verify`; a new `header` file is the C++ constructor's byte for byte. `writer_limits::a_full_store_refuses_writes_and_nothing_else`: `max_database_size` of 8 segments; refused with `StorageFull` after 119 MiB, before anything changed (transaction usable, reads as before); commits and reads go on; a remove takes a segment of the reserve, which ordinary writes do not get; 62 single removes and a range remove succeed; refused again after a reopen with the same limit; `--verify` passes; with the limit raised the Rust writes again and `--verify` passes |
| 6. Large Engine writer | done: upsert, remove, range remove, typed values, a subtree built and attached, snapshots, commit, abort; all router tiers; large values. Not done: sub-transactions, editing an existing subtree, typed hooks (see the gaps) | `rust/sal_art_ref`: `radix_engine_mut.rs`, `leaf_page_mut.rs`, `radix_nodes_mut.rs`; unit tests `cargo test -p sal_art_ref --lib` 10 passed (page operations against a model with `validate_invariants` after each; a split's halves; every router tier round-trips, grows and shrinks by the rules). `writer_interop` 20 passed, 691 s: **Rust-written stores**, the generator's 10 shapes (ported: `tests/common/shapes.rs`) x seeds 1,2,3 = 30 stores: created and filled by the Rust, `--verify` (read as written; read after `full_verify`; objects allocated = objects reachable), then 4 rounds of `--continue` (the C++ writes 200 to 1,700 operations per root in 1 to 3 commits), the Rust reads every root against the expected file (scan, reverse scan, `get` of every key, absent keys), writes as much again (upserts, removes, range removes, values up to 3 MiB) and closes, `--check`, and in rounds 0, 2 and 3 `--verify`; in round 1 the next `--continue` starts from the Rust's control blocks and segment metadata as they are. **C++-written stores**, the same 30 from the generator: opened read-write by the Rust, checked, modified, `--verify`, then the same 4 rounds. In all: 60 stores, 300 Rust read-write passes, 240 C++ `--continue`, 240 `--check`, 240 `--verify`, no difference. `writer_model` 1 passed: 3 seeds x 100,000 operations against a `BTreeMap` (upsert, remove, range remove incl. "to the end" and inverted, get, `lower_bound`/`upper_bound` with up to 5 `next`/`prev`, commit, 1 in 8 transactions aborted, about 1,050 commits, 140 aborts, 420 snapshots and 20 reopens per seed; snapshots of roots and of working trees held across later commits and read in full before release; the whole tree compared at every reopen); every router tier, pages, `key_val_node`s and chunks were in the trees (asserted); each seed's final store passes `--verify`. `writer_limits::nothing_is_left_when_everything_is_removed`: three roots filled (values of every class, 20,000 keys, a typed value, a subtree of 3,000), a snapshot of each, everything removed (by range and key by key) and committed: the snapshots still read everything and no object was freed; snapshots released: 0 objects allocated, 0 share counters, and `--verify` reports `objects 0 0`. `cargo clippy --all-targets`: no warnings (`cargo-clippy.txt`). Smoke benchmark, inserts/s and gets/s, C++ / Rust, three repetitions each: 1,000,000 inserts 1.2 to 1.6 M / 0.70 to 0.74 M, gets 2.1 to 2.5 M / 3.2 to 3.5 M; 5,000,000 inserts 0.79 to 0.89 M / 0.44 to 0.46 M, gets 1.35 to 1.47 M / 1.51 to 1.63 M; segment file after 5,000,000: 544 MiB / 9.2 GiB (`SUMMARY.txt`) |
| 7. Compactor | not started | |
| 8. Transactions (`delta_store`, `merged_cursor`) | done: `DeltaStore` with marks, `freeze`, `at`, `PooledDeltaStore`, `MergedCursor` (and `EmptyCursor`), `TransientTransaction`, `DeltaTransaction` with savepoints, both paths of `remove_range` and the `bbd3c41c` fix, `apply_to`, `changed_keys`, `reset`. The store is a different data structure from the C++ one (see the decisions); its speed was not compared | `rust/psitri`: `delta_store.rs` (724), `merged_cursor.rs` (376), `transactions.rs` (528). Evidence, same run: **`tests/transactions.rs` 12 passed**: every case of `tests/api/transactions.cpp` but the benchmark, generic over the traits and instantiated for `BigEngine`: the half-open range in the engine's own, a transient and a delta transaction, inside a savepoint and outside; the bound above every key; a key over the limit refused when written; 12 seeds x 400 random operations (upsert, remove, get, both bounds, walks that change direction, a cursor held across writes, range removes, savepoints four deep) for each of the transient, the delta and the engine's own transaction against a `BTreeMap`, every read compared; a transient transaction on a tree in no root, its changes applied to a copy; 30 nested transactions folded into a delta transaction or dropped; the store read as it was at each of six marks; an empty root's cursor; a refused range remove, with a wrapper engine that refuses on request, after which point reads and cursors agree. The two cases with a second thread run on one (the "parallel" one is therefore not a test of parallelism). **`tests/delta_interop.rs` 1 passed, against the C++**: the generator's new `--delta-script <dir> <seed> <ops>` replays a seeded sequence through `psitri::delta_transaction<big_engine>` and prints every read; the Rust replays it through `DeltaTransaction<BigEngine>`; seeds 1 to 4 x 30,000 = **120,000 operations, 121,800 lines, identical** (35,596 upserts and 102 refused for a key over the limit, 14,517 removes, 16,605 point reads, 12,123 bounds each followed by up to four steps either way and past either end, 9,812 range removes of which 3,441 went to the engine's transaction, 142 from the beginning, 156 to the end and the rest empty or by single removals, 7,291 savepoints, 4,750 rollbacks, 3,605 releases, 441 closes out of order refused, 3,591 scans in both directions, 763 commits and 489 aborts each followed by a scan of the committed root, 2,479 cursors held across two later writes, 3,545 point reads through a positioned cursor followed by a step, 3,498 `changed_keys`, and the final committed state key by key). **`tests/merged_cursor.rs` 3 passed**: 600 random bases (0 to 80 keys) and deltas (0 to 120 writes, two in five of them tombstones, also for keys the base never had; some removing the whole base) over an in-memory base whose point reads move it, 100 deltas over `EmptyCursor`, and 40 Large Engine trees of up to 400 keys with a delta and a second delta stacked on the first merge: a new cursor's place, both scan directions with values, `lower_bound` and `upper_bound` of probes at, between, below and above the keys, walks of `next` and `prev` across both ends, point reads between steps, all equal to a `BTreeMap`. Unit tests `cargo test -p psitri --lib` 4 passed (the tree stays balanced, views and marks do not change, `Send + Sync`, the pool) |
| 9. Node | not started. What it calls of psitri, and what of that exists, is the table at the end of this file | |

## How to run what exists

The engine traits, the public interface and the transaction layer (steps 3 and 8):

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

From `libraries/psibase/native/src/psitriStorage.cpp` of the `psibase-rust-plan` checkout
(read only). `usePsitri.cpp` calls psitri through that file's `storage::` wrapper and
nothing of psitri directly. "present" was there at psitri `22b25c44`; "added" is from
`rust/adb`, `rust/psitri` and the two new modules of `sal_art_ref`; "waiting" names what
it waits on. The node's `Engine` is `psitri::big_engine`.

| The node's call (C++) | Rust (`psitri::big` unless said) | State |
|---|---|---|
| `static_assert(psitri::engine<Engine>)`, `psitri::range_engine<Engine>` | `psitri::Engine`, `psitri::RangeEngine`, asserted for `BigEngine` in `psitri/src/lib.rs` | added |
| the `requires` block: `create_temporary_tree`, `start_write_transaction(tree).get_tree()`, `upsert_subtree(k, tree)`, `start_transaction(0).primary().set_root(tree)` | the same names; all four used in `tests/big_engine.rs` | added |
| `Engine::database::open(path, open_mode::{read_only, create_only, open_existing}, cfg)` | `Database::open(dir, OpenMode::{ReadOnly, CreateOnly, OpenExisting}, &cfg)` | added; an unclean store is refused (**waiting: recovery**) |
| `Engine::database::closed_cleanly(path)` | `Database::closed_cleanly(dir)` | added |
| `cfg.sync_mode = none / fsync / full` | `cfg.set_sync_mode(SyncMode::...)` (`EngineConfig`) | added; `full` never run |
| `cfg.checksum_on_commit = (sync != none)` | the field exists (`Config` derefs to `sal::RuntimeConfig`); a session with it set is refused | **missing: checksums** (`rust/sal`) |
| `cfg.enable_read_cache = false`, `cfg.max_pinned_cache_size_mb = 0` | the fields; nothing is cached or pinned by the Rust in any case | added |
| `cfg.max_database_size`, `cfg.min_free_disk_space` | the fields; honoured by `rust/sal`'s admission | added (tested: `a_full_store_refuses_the_write_and_keeps_the_transaction`) |
| `catch (const psitri::storage_full& e)` reading `e.which`, `limit_bytes`, `size_bytes`, `disk_free_bytes`, `disk_margin_bytes` | `Err(e)` with `psitri::is_storage_full(&e)`; `Error::StorageFull { what: String }` | partly: the error and its timing (before anything changed) are there, **the numbers are missing** (`rust/sal`) |
| `engine->usage()`: `size_bytes`, `limit_bytes`, `bound`, `blocks_reserved` | `Database::usage()` -> `sal::StorageUsage { size_bytes, configured_bytes, free_segments, growable_segments, allocated_objects }` | partly: **`limit_bytes`, `bound`, `blocks_reserved` missing** |
| `engine->start_write_session()` (three of them: the chain's writer, the cache root's writer thread, each owned writer) | `Database::start_write_session()`: every one is a handle on the database's one session | added for one thread; **waiting: threads** |
| `engine->start_read_session()`, one per reading thread and a pool of 32 | `Database::start_read_session()` | added for one thread; **waiting: threads** |
| `SerializedNativeAccess` (one gate; "SAL's session contract permits serialized cross-thread use") | the handles are not `Send`: there is nothing to serialize | **waiting: threads** |
| `writer.reset(); engine.reset()` | dropping the last handle, or `Database::close()` (reports errors) | added |
| `ws->start_transaction(0)`, `tx.upsert(k, v)`, `tx.commit()` | `start_transaction(0)`, `upsert`, `commit(self)` | added (over `sal_art_ref`'s, present) |
| `tx.primary().set_root(tree)` | `tx.primary().set_root(tree)` (`RootEditor`, `adb::RootHandle`) | added |
| `ws->get_root(i)` (`Snapshot`, `psitri::snapshot_for<Engine>`), `.get<std::string>(key)` | `get_root(i)` -> `Tree` (`SnapshotFor<BigEngine>`), `Tree::get(key)` | added |
| `ws->create_temporary_tree()` | `create_temporary_tree()` | added |
| `ws->start_write_transaction(tree)`: `edit.upsert`, `edit.remove`, `edit.upsert_subtree(key, tree)`, `edit.get_tree()` | `start_write_transaction(tree)` -> `WriteTransaction` with the same four | added |
| `ws->set_root(index, tree)` (published, not flushed) | `set_root(index, &tree)`; `set_root_synced` for the C++ third argument | added |
| `ws->adopt(shared_tree)`, `ws->share(tree)`, `Engine::shared_tree` copied and dropped on any thread | `adopt`, `share`, `SharedTree` (an alias of `Tree`) | added in name; **waiting: threads** for what makes it a different type |
| `rs->create_cursor(root)`, `rs->get_root(root)`, `rs->borrow_cursor(shared_tree)` | the same three | added |
| cursor: `lower_bound`, `prev`, `seek_last`, `seek_begin`, `next`, `key`, `is_subtree` | the same (`adb::MergeableCursor`) | added (over `sal_art_ref`'s, present); a seek is a descent, a scan reads ahead in batches |
| cursor: `value<std::string>()`, `get<std::string>(key)`, `get(key, callback)`, `get_value(callback)` | `value()`, `get(key)`, `get_with(key, callback)`, `get_value(callback)` | added |
| cursor: `value_size()` (negative for a subtree) | `value_size()` -> `Option<u64>` (`None` for a subtree) | added (`sal_art_ref`: new) |
| cursor: `subtree_cursor()`, `subtree_shared()` | `subtree_cursor()`, `subtree()` | added |
| `psitri::pooled_delta_store`: `put`, `erase`, `find` (`entry->removed`, `entry->value()`), `empty`, `bytes`, `clear` | `PooledDeltaStore` (derefs to `DeltaStore`): the same | added |
| `store->save()` -> `mark{root, size}`, `store->restore({root, size})`, `store->at({root, size})`, `store->freeze()` | `save()` -> `Mark`, `restore(&mark)`, `at(&mark)`, `freeze()` | added; **a `Mark` is a handle that owns what it marks, not two integers**: the node's `storage::delta::mark` has to hold one |
| `for (it = pending.begin(); it != end; ++it)`: `it.key()`, `it.value().removed`, `it.value().value()` | `let mut it = view.begin(); while !it.is_end() { it.key(); it.value().removed; it.value().value(); it.advance(); }` or `view.for_each` | added |
| `psitri::merged_cursor<Cursor>(store->freeze(), session.borrow_cursor(tree))` | `MergedCursor::new(store.freeze(), session.borrow_cursor(&tree)?)` | added |
| `psitri::merged_cursor<EmptyCursor>` with the node's own `EmptyCursor` | `MergedCursor::new(view, psitri::EmptyCursor)` | added |
| the node's `seek` kinds through either cursor (`lower_bound`; `lower_bound` then `prev`, else `seek_last`; the same from `prefixEnd`) | the same calls; `tests/big_engine.rs::the_nodes_reads_through_changes_kept_aside` runs all three against a model | added |
| a store the node's last run did not close ("recovered by the engine on the next read-write open") | refused | **waiting: recovery** |
| space given back after trees are dropped (the node drops old revisions) | counted, not reused | **waiting: compactor** |

Not called by the node, ported because the task asked: `delta_transaction`,
`transient_transaction`, their savepoints, `remove_range`, `apply_to`, `changed_keys`,
`reset`; range reads (the node only asserts `range_engine`); `open_root`.
