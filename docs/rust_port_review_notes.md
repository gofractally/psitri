# Rust port: notes for review

Kept while the port is worked on unattended (from 2026-12-02). Newest
decisions and open points first within each section. The plan is
`rust_port_plan.md`.

## Decisions made without you (please check)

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

Steps 1 and 2:

Unsupported (the reader returns an error or does not offer it):

- **Writing, and reading beside a writer.** No sessions, reader locks, reference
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
| 3. Engine traits and conformance cases | not started | |
| 4. Reader locking and sessions | not started | |
| 5. Allocator, sync, recovery | not started | |
| 6. Large Engine writer | not started | |
| 7. Compactor | not started | |
| 8. Transactions (`delta_store`, `merged_cursor`) | not started | |
| 9. Node | not started | |

## How to run what exists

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
