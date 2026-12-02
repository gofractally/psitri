# Rust port of psitri: evaluation and plan

Status: evaluation, 2026-12-01, against `main` at `bbd3c41c`. Nothing has been
ported. This document records what was read, what it implies for a Rust port
that keeps the same mapped-file layout, and an order of work.

The goal is not a key/value store that gives the same answers. It is a port
that keeps what makes psitri what it is: the mapped-file layout, the
cache-conscious node formats, readers that take no locks, and an engine
interface that lets engines be swapped and tested at no run-time cost.

## Summary

- A port that keeps the mapped files byte for byte is feasible. Nothing found
  in the design forces Rust onto a slower path.
- The price is that the core is `unsafe` Rust. The ownership protocol that
  makes the C++ correct (who may write which bytes, and when) is not something
  the Rust compiler can check, so it stays a documented invariant, as it is
  now.
- One layout change would help Rust and cost C++ nothing at run time (the
  order of two fields in the object header). It is a format change and is
  optional.
- The first step should be a read-only Rust reader over a database the C++
  wrote. It proves the layout and the interface cheaply and gives a direct
  read-path benchmark before any of the allocator or the writer is ported.

## What was read, and what was not

Read: the allocator (`libraries/sal`), the object header and control block,
the reader lock queue, the segment metadata, the node layouts of the Large
Engine (`libraries/sal_art_ref`), the Small Engine's arena at the level of
where its reference counts live (`libraries/start_ref`), the engine concepts
(`libraries/adb`, `libraries/psitri_api`).

Not read line by line: the hot loops of either engine (`radix_engine.hpp` is
over 7,700 lines), `start_ver`, `delta_art`, `psitrimdbx`, the legacy
`libraries/psitri` node library.

Sizes: `sal` is about 10,000 lines of headers; the two engines about 18,800.

Counts below are over `sal`, `sal_art_ref`, `start_ref`, `adb` and
`psitri_api` (headers and `sal/src`).

## Why the design ports well

1. **A published object is immutable.** Reference counts are not in the
   objects: the Large Engine keeps them in the 64-bit control block, the Small
   Engine in a separate array of one atomic byte per line (`refs.part`).
   Checksums are written only into a copy that is not yet published
   (`allocator.cpp`, the two `update_checksum` calls in the compactor). So a
   Rust `&Node` into the mapping is sound once the object is published.

2. **In-place modification has one owner.** A session may modify an object
   only in a segment it owns and on pages not yet synced
   (`segment::can_modify`, `_first_writable_page`). Readers reach committed
   objects only. This maps to raw pointers in Rust with no added cost.

3. **Reader protection is ordinary atomics.** A reader takes its lock by
   writing the low half of a 64-bit atomic, and `ucc::set_low_bits` does that
   with a 64-bit `fetch_add`, not a 32-bit store into half of the word.
   Mixed-size atomic access would have been a real obstacle in Rust; there is
   none.

4. **Nodes hold no atomics and no process pointers.** Children are 32-bit
   addresses resolved through control blocks. The mapped structs hold no
   mutex or condition variable; those are in process-local objects.

5. **The code is written to be clean under ThreadSanitizer.** The port does
   not inherit intentional data races.

6. **The mapped layout is already pinned.** `SAL_PIN_LAYOUT` asserts field
   offsets (34 of them in `mapped_memory/`), and
   `allocator_state::layout_version` versions the files. A Rust
   implementation can assert the same numbers.

7. **The engine interface is concepts with static dispatch.** `kv_engine`,
   `kv_cursor`, `kv_transaction`, `kv_write_session` and the rest become
   traits with associated types. Engine selection stays a compile-time choice
   with no virtual calls.

## Where Rust pushes back

| Technique in psitri | In Rust | Run-time cost |
|---|---|---|
| Packed structs (19), fields at odd offsets | No reference to a packed field; read with an unaligned load | None on x86-64 and arm64 |
| Bitfields (control block `ref:18 type:6 loc:38 active:1 pending_cache:1`; header `size:25 type:7`; `prefix_length:12 seg_presence:4`) | Shifts and masks | None |
| Variable-size objects with a tail heap; 299 `reinterpret_cast` | Raw pointers and accessor methods; no thin pointer to a custom unsized type | None; the node code is `unsafe` |
| Indexing in node search | Bounds checks unless `get_unchecked` or SIMD | A few percent in tight loops if left checked |
| Enum and `bool` fields read from the mapping (`radix_node_type`, header type) | Reading an out-of-range enum or bool is undefined behaviour at once | Store as `u8`, validate; negligible |
| SIMD (183 intrinsic uses, SSE and NEON) | `core::arch`, same instructions | None |
| Prefetch on arm64 | No stable intrinsic; `asm!("prfm ...")` | None |
| Atomic wait and notify (8 uses) | Not in stable `std`; a futex crate | Cold paths only |
| Hot `thread_local` counters (`session_operation_depth`) | `thread_local!` with a `const` initialiser, or it pays a lazy-init check | None when done so |
| `std::function` and virtual `object_type_ops` | Function tables or trait objects | Compactor and recovery only |
| Exceptions (221 `throw`) | See below | See below |
| `if constexpr` (58 Large Engine, 114 Small Engine, 3 allocator) | See below | None |

### Errors: `storage_full` does not need a `Result` at every level

The Large Engine already reserves before it descends.
`allocator_session::ensure_write_space(bytes)` is called before an operation;
it makes sure the store can give that many bytes "or throws
`sal::storage_full` while nothing has been changed yet", and afterwards the
operation's allocations do not fail for lack of room while they stay within
the amount. `radix_engine.hpp` calls it at the top of its write paths with
`write_path_budget`.

So in Rust: one fallible reservation at the top of each mutation, returning
`Result`, and infallible code beneath it. `radix_engine.hpp` has a single
direct `throw sal::storage_full`; its other throws are `runtime_error` (22),
`logic_error` (6) and `invalid_argument` (5), which are argument checks at the
interface and corruption reports, not hot-path outcomes.

To verify before relying on this:
- Whether any path can exceed its budget mid-operation. The `on_a_copy` guards
  exist for "a throw in (b)", so some can. Each such site needs either a
  budget that covers it or a local `Result`.
- The Small Engine does not call `ensure_write_space`. It raises
  `start_ref::arena_full` (a `sal::storage_full`) from its arena. How far
  down, and whether a reservation in front would cover it, was not read.

### Compile-time branching

The Large Engine's `if constexpr` uses fall into a few families: the stem
width (1, 2, 4, 8; about 16 uses), the node type (`full_radix_node`,
`setlist_u8`, `is_big<N>`; about 20), and whether the write mode is shared
(11). Replicating each instantiation by hand is not needed:

- **Stem width**: a const generic (`Node<const W: usize>`) or an associated
  const on a trait. A branch on an associated const is resolved when the code
  is monomorphized and the dead arm is removed, as in C++.
- **Node type**: a trait implemented per node type, the differing behaviour as
  trait methods. This is what `if constexpr (std::is_same_v<N, ...>)` is.
- **Shared or unique mode**: a marker type parameter with an associated const.

The one difference: C++ does not type-check the arm an `if constexpr`
discards; Rust type-checks both arms of an `if`. An arm that only compiles
for one node type has to be a trait method. Where that is awkward, a
`macro_rules!` that writes the per-type body is the fallback: generated code,
not hand-kept copies.

The Small Engine's 10 `requires` expressions detect capabilities. Each needs
its own small trait, since stable Rust has no specialization.

Const-generic arithmetic in types (`[u8; N * 2]`) is not stable in Rust. Node
types whose array sizes are computed from a parameter need the sizes as
separate parameters or associated consts.

## Layout changes to consider

Only the first changes bytes on disk.

1. **Order of the object header (optional, a format change).** Today:

   ```
   offset 0   u16      checksum
   offset 2   u32      address        (unaligned)
   offset 6   u8[6]    sequence
   offset 12  u32      size:25 type:7
   ```

   Proposed, by storing the sequence before the address inside
   `ptr_address_seq`:

   ```
   offset 0   u16      checksum
   offset 2   u8[6]    sequence
   offset 8   u32      address        (aligned)
   offset 12  u32      size:25 type:7
   ```

   Still 16 bytes, checksum still at offset 0 (recovery reads it there), and
   the checksum still covers everything from byte 2 on. Rust could then
   declare the header as a plain `repr(C)` struct and take references to its
   fields.

   Whether the order matters to the derived-object design was checked: it
   does not, as far as was found. `versioned`, `paged`, `radix_base` and the
   nodes add fields from offset 16 and reach the header through its methods;
   `paged::blit_head_tail` saves and restores the header as an opaque 16-byte
   block; the type bits derived types extend are in the last four bytes,
   which do not move. `ptr_address_seq` is also a member of
   `sal::allocation`, which holds a raw pointer and so is not a mapped
   struct, and of the legacy `libraries/psitri` nodes, which would take the
   same order.

   There is no speed in this for either language. It is worth doing only
   together with some other format break.

2. **Pin the bitfield layouts with tests (no layout change).** The order of
   bitfields in a word is defined by the ABI, not the language. A
   `static_assert` on the `std::bit_cast` of each bitfield struct for known
   field values (the control block, the header's size and type,
   `prefix_length` / `seg_presence`) fixes the layout for another
   implementation to match.

3. **Declare enums and bools in mapped structs as `uint8_t`, with typed
   accessors (no layout change).** It removes the one place where corrupt
   bytes are undefined behaviour to read in Rust, and makes the validation
   explicit in C++ too.

Considered and rejected: padding `radix_base` (29 bytes, packed) so that what
follows is aligned. Unaligned loads cost nothing on the targets, and the
padding would cost cache density.

## What stays unchecked by the compiler

These are the invariants the port relies on and Rust cannot verify. They are
the same ones the C++ relies on.

- Only the owning session writes to an object, and only before the pages it
  is on are synced.
- A reader holds its lock for as long as it dereferences an address, so the
  compactor does not recycle the segment under it.
- An address read from a node is a valid control-block index, or the reader
  must tolerate that it is not (hostile or corrupt files).
- Another process that maps the files changes only atomics and bytes no
  published object occupies.

A file from a hostile source is a separate question. The C++ trusts its own
files; a Rust port could choose to validate every offset and length it reads,
at a cost that would have to be measured. That is a decision, not a property
of the port.

## Order of work

1. **Layout crate.** The mapped structs, the header, the control block and the
   node layouts as `repr(C)` / `repr(C, packed)` types with accessor methods,
   and compile-time assertions of every offset `SAL_PIN_LAYOUT` asserts.
   No behaviour.
2. **Read-only reader for the Large Engine.** Open, `get`, cursor (forward and
   reverse), on a database written by the C++. Checked against the C++ reader
   on the same files, key by key. Benchmarked against it. This is the point
   to decide whether to go on.
3. **Engine traits.** The `adb` concepts as traits; the reader behind them.
   The conformance suite's cases ported as a generic test over the trait.
4. **Reader locking and sessions.** The read lock queue and session slots, so
   that a Rust reader can run beside a C++ writer and its compactor.
5. **Allocator.** Segments, control-block allocation, `ensure_write_space`,
   sync. Then recovery, held to the crash suites.
6. **Large Engine writer.** Insert, remove, range remove, sub-transactions.
7. **Compactor.**
8. **Small Engine**, if wanted: a different arena, the same traits.

Acceptance at each step is differential: the same operations through both
implementations on the same files, and from step 5 the crash and recovery
suites (`tests/api/large_engine_crash.cpp`, `small_engine_crash.cpp`).

## Open questions

- Can any Large Engine write path exceed `write_path_budget`? (Decides
  whether the writer is infallible beneath its reservation.)
- How does the Small Engine come to `arena_full`, and from how deep?
- How much of the Small Engine's `requires`-based capability detection is
  load-bearing?
- Is a Rust reader beside a C++ writer in one process a goal, or only across
  processes? The first needs the session and lock structures shared through
  an FFI boundary or reimplemented exactly; the second only needs the files.
- Is `kv-compat-test`'s abort in `start_ver` ("release of a dead line",
  `arena.hpp:422`, present on `main`) relevant to any engine to be ported?
