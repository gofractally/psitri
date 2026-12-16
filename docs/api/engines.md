# Choose an engine

Use the **Small Engine** when your data and retained versions fit in RAM. Use the **Large Engine** for
persistent data expected to outgrow RAM, or when you need owned subtrees and
native savepoints. Both implement the same C++23 byte-database interface.

## Public types

| Type | Intended use | Include / CMake target |
|---|---|---|
| `psitri::small_engine` | Small Engine: resident data; direct-address ART | `<psitri/engines/small.hpp>` / `psitri::small` |
| `psitri::big_engine` | Large Engine: disk-backed, movable, compactable ART | `<psitri/engines/big.hpp>` / `psitri::big` |
| `psitri::default_engine` | Alias of the Large Engine | `<psitri/api.hpp>` / `psitri::api` |
| `psitri::database_for<E>` | Database type for a selected engine | `<psitri/api.hpp>` / `psitri::api` |

```cpp
#include <psitri/api.hpp>
using Engine = psitri::big_engine;
static_assert(psitri::engine<Engine>);
using Database = psitri::database_for<Engine>;
```

The engine is selected at compile time, without virtual dispatch. Pin an
explicit engine type for persistent application data. The Small Engine and Large Engine names
identify their storage model, not a limit on the size of an individual value.

## Capabilities and limits

| Property | Small Engine | Large Engine |
|---|---|---|
| Storage ownership | Reference counting + deferred release | Reference counting + deferred release |
| Object location | Fixed allocation-line position | Movable through SAL control blocks |
| Snapshot tree traversal | No node mutexes | No node mutexes; atomic residency tracking |
| Committed snapshots / byte CRUD | Yes | Yes |
| Reverse traversal | Forward rescan; reverse operations are O(n) | Native reverse traversal |
| Root slots | 16 | 1,024 |
| Native subtree ownership | No | Yes |
| Primary-root savepoints | No | Native `sub_transaction()`; scope below |
| Read-only open | Rejected with an error that says so | Supported with separate-process locking restrictions |
| Key limit | 1,024 bytes, enforced on every write | 1,024 bytes, enforced on every write |
| Reader slots | 64 (see below) | No such table |
| Unclean stop | Reported; free map and reference counts rebuilt from the roots at open | Reported; recovery at open |
| Storage limit | `max_segments`; a write that needs more throws `storage_full` | The smaller of `max_database_size` and what the disk can give (free space less `min_free_disk_space`); a write that needs more throws `storage_full` |
| Ordinary arena | Default 32 GiB; addressable ceiling just under 512 GiB | No configured limit by default (the format addresses 32 TiB): the disk and the margin decide |
| Logical value limit | 4 GiB − 1 byte | 4 GiB − 1 byte |
| Tested allocated value size | Through 512 MiB | Through 512 MiB |
| Large-value storage | Fixed-address chunks, at most 2 MiB per allocation | Segment-aware chunks, almost 32 MiB per allocation |
| Read-driven hot-object promotion | Not applicable | Optional; disabled by default |

Both engines support parallel snapshot readers and **one writer per root at a
time, with writers on different roots running concurrently**. Each write
session has its own allocation state. See the
[concurrency contract](operations.md#concurrency-contract) before sharing objects
between threads.

## Small Engine: budget for the whole working set

The Small Engine follows fixed arena addresses without resolving movable-object control
blocks. Its five-byte handles use a 32-bit index of 128-byte allocation lines,
with high indices reserved. The addressable ceiling counts nodes and metadata,
not just application payload.

The default ordinary arena reserves 32 GiB. A separate large-value arena
reserves up to `min(max_segments, 512)` segments of 2 GiB each. These are virtual
address reservations; data pages are touched as needed. The 2 MiB allocation
size does not limit a logical value: [large values](chunked-values.md) span
multiple owned chunks.

For resident-data performance, budget for live data, snapshots, metadata,
fragmentation, and the release backlog within available RAM. A large address
reservation does not make the Small Engine a substitute for the Large Engine's relocation and compaction.

### Bounding and watching storage

`max_segments` is the ceiling: the ordinary arena never maps more than
`max_segments` × 8 MiB, and its data files never grow past that. Segments are
mapped as they are first needed and are never returned, so the mapped size is a
high-water mark. `db->usage()` reports, for the ordinary arena and the
large-value arena separately:

| Field | Meaning |
|---|---|
| `used_bytes` | Allocated 128-byte lines: live nodes, nodes kept by snapshots, nodes waiting for the releaser |
| `mapped_bytes` | Segments created so far: file size and the most that can be resident |
| `limit_bytes` | `max_segments` × segment size |

| `reserve_bytes` | Part of the limit kept for removes once the store cannot grow |
| `reserve_free_bytes` | Lines the reserve holds now, in whatever runs |
| `reserve_longest_run_bytes` | The longest single run it can hand to a remove now |
| `reserve_long_runs` | How many runs of nine lines (1,152 bytes) or more it can hand out now |
| `reserve_owed_bytes` | What it is waiting to get back (lent to removes, or not found free at open) |

It may be called from any thread. A write that would take the store past its
limit throws `psitri::small_engine::storage_full` from the write call. It is a
`psitri::storage_full` (a `std::runtime_error`), the type the Large Engine
throws for the same condition, so one `catch` serves both engines. Abort the transaction: it rolls back completely and what
was committed before is untouched.

What "full" means: once the store has all its segments, a part of it is held
out of ordinary allocation as the **reserve** (by default a sixty-fourth of
the store, between 128 KiB and 1 MiB: 512 KiB of a 32 MiB store;
`config::reserve_bytes` sets it, up to 4 MiB). It is counted in `limit_bytes`
and never in `used_bytes`. An ordinary write is refused when no segment has a
free run of lines long enough for the allocation. Before refusing, the writer
releases versions that no reader holds any more, waits for the background
releaser to finish what is queued, and looks for free lines in every segment,
including segments held by sessions that are between transactions. It does not
wait for a segment that another writer is in: with more writers in
transactions at once than the store has segments, the extra writers' ordinary
writes are refused. In the tests a store of 100-byte values took 174,000 keys
and was 98% used (everything but the reserve) when it first refused. A node
that needs many lines in a row (a value of several KiB) can be refused earlier
on a fragmented store.

A full store is never stuck:

- **Remove keys.** A remove has to copy the path to its key before the old
  path is freed. On a store at its ceiling, `remove` and
  `remove_range_counted` take that room from the session's own segment if it
  has some and otherwise from the reserve. They claim no segment and wait for
  no other writer.

  A remove needs *runs* of consecutive 128-byte lines, one per node it
  copies, and how long depends on the node:

  | Node on the path | Lines |
  |---|---|
  | Router with few branches, or one line of a wide router | 1 |
  | Compact routers of 2, 4 or 8 lines of branches | 3, 5, 9 |
  | Full 256-way router copied whole | up to 14 |
  | Key prefix of p bytes | (p + 7) / 128, rounded up: 9 for a 1,024-byte key |

  A remove never copies a leaf, its own or a neighbour's, so the size of the
  values does not come into it: the longest run a remove can need is 14
  lines, whatever the keys and values.

  So the reserve is kept as runs, in two parts:

  - **Guaranteed runs.** For each length from 2 to 16 lines, a fixed number
    of runs of exactly that length. A guaranteed run is handed only to a draw
    of its own length, and its place is refilled only by a freed run at least
    that long. No number of shorter draws can use them up. Separately, a few
    runs of 64 lines are kept for draws of more than 16 lines; no remove
    needs one as the tree stands, and they are there as margin. What a draw
    leaves of such a run stays with it, and a run that comes back is joined
    to what it was cut from.
  - **Flexible room**: the rest, a little over three quarters. Any draw may
    cut a piece from it, and it is refilled line for line with whatever is
    freed, so short draws turn it into short runs over time.

  | Reserve | Flexible | Runs of 2 | of 4 | of 8 | of 9 | of 14 | of 16 | of 64 |
  |---|---|---|---|---|---|---|---|---|
  | 256 KiB (a 16 MiB store) | 194 KiB | 16 | 8 | 4 | 3 | 2 | 2 | 1 |
  | 512 KiB (32 MiB) | 383 KiB | 32 | 16 | 8 | 7 | 4 | 4 | 2 |
  | 1 MiB (64 MiB and up) | 759 KiB | 64 | 32 | 16 | 14 | 9 | 8 | 4 |

  (For a length k from 2 to 16 the number is the reserve's lines divided by
  64k, at least one.) A draw uses flexible room while that still has a run
  long enough, and a guaranteed run otherwise.

  What is drawn is owed back. Every run of lines freed anywhere in the store
  is offered to the reserve first while it is owed something that run can
  repay, and a node of several lines is freed as the one run it was. Nothing
  about the reserve is kept on storage or remembered across an open: it
  returns to the free map at a clean close and is collected again, longest
  free runs first, at every open and after every recovery. Collection takes
  one pass over the free map when whole free 64-line words are to be had (any
  store that is not nearly full) and at most seven otherwise; a pass reads one
  word per 8 KiB of store, about four million for a 32 GiB store.

  **Guaranteed, on a store at its ceiling:**
  - One transaction that only removes keys can draw at least the flexible
    room in runs of any length up to 64 lines while that room is fresh, and
    always, whatever was drawn before or earlier in the same transaction, the
    guaranteed number of runs of each length from 2 to 16. Single lines come
    from the flexible room only.
  - After that transaction has committed and the versions it replaced have
    been released, every run it drew has been repaid with a run of the same
    length, provided the versions released contained one, which they do for
    every node a remove copies. The reserve then holds what it held before:
    indefinitely, across clean reopens and across recoveries. What it holds
    and what it is owed always add up to its size.
  - Ordinary writes never get lines of the reserve.

  `tests/api/small_engine.cpp` checks the reserve after each of 30,000 rounds
  of "remove one key, refill until refused" with a reopen every 300 rounds,
  with a kill every 250, with binary keys, and with a syncing commit mode;
  checks that 40 removes behind a 900-byte key prefix succeed after one
  transaction of 1,500 short removes, after 1,500 removes under a reader, and
  after a batch that was refused and rolled back; and that removes through
  long nodes of several shapes leave nothing owed.

  **Not guaranteed:**
  - A transaction that removes more than the reserve can lend before it
    commits is refused; it rolls back and nothing is lost. In the tests one
    transaction removed about 9,800 small keys from a full two-segment store
    before that happened. Commit removes in batches, or raise
    `config::reserve_bytes`: the numbers above scale with it. This matters
    when one unit of work is one transaction, however large.
  - A remove that has to build a node longer than every run it frees leaves
    that length owed until a run that long is freed anywhere in the store.
    None of the shapes tested does this.
  - While a reader stays on a version that removes have replaced, what they
    drew stays owed: the old nodes cannot be freed under it. A reader twenty
    rounds behind was seen holding nearly the whole reserve owed.

  When the reserve has no run of the length a remove needs, the remove has
  the releases that are already queued carried out, waiting at most half a
  millisecond for the background releaser and never for another writer, and
  looks once more; after that it looks for a free run in the whole store like
  an ordinary write, and is refused if there is none.

  `usage()` says where things stand: `reserve_free_bytes` is how many lines
  the reserve holds, which is not what a remove can get;
  `reserve_longest_run_bytes` is the longest run it can hand out now, and a
  remove that must copy a longer node gets nothing from the reserve for it; `reserve_long_runs` is how
  many runs of nine lines or more it has; `reserve_owed_bytes` is what it is
  waiting to get back. A store opened too full to collect its reserve shows
  the shortfall as owed, gives the flexible room its share of what was found,
  and fills the rest from frees; guaranteed runs it could not find stay owed
  until runs that long are freed or the store is reopened with room.
- **Drop the root.** `tx.primary().set_root({})` followed by `commit()`
  allocates nothing and frees the whole tree.
- **Raise the limit.** Close the store and open it with a larger
  `max_segments`; the same files are used and nothing is rewritten.
  Lowering it is accepted only down to the number of segments the store
  already has (`usage().mapped_bytes`, and for the large-value arena
  `usage().large_mapped_bytes` against `min(max_segments, 512)` of its 2 GiB
  segments); below that, `open` throws `std::runtime_error` naming both
  sizes. Both arenas are checked before either is opened, so a refused open
  has not mapped, locked or written anything. The size that counts is the
  larger of the recorded segment count and what the data file holds: the
  file is what gets mapped. After a stop in the middle of growing, the file
  can be a few segments longer than the count; such a store is refused for a
  limit between the two until it has been opened once with a limit that
  covers the file, which trims it.

Overwriting a value is an ordinary write and is refused like an insert. Freed
space is reused in place; nothing is moved or compacted. Under the workload
the engine is meant for (rows rewritten in place plus an index entry moved to
a new key per update, short reader snapshots throughout)
`tests/api/small_engine.cpp` measured use and mapped size level from the first
sample to the last: 31 MiB used and 96 MiB mapped for 100,000 rows over 10
million updates, 316 MiB used and 928 MiB mapped for 1 million rows over 6
million updates. Plan for mapped size of about three times live size, more if
snapshots are held for long, and set `max_segments` with that in mind: a limit
close to the live size leaves a store that is always near full.

Values above about 8 KiB live in the large-value arena, which is bounded only
by its own reservation of `min(max_segments, 512)` segments of 2 GiB. A
deployment that needs a tight memory bound should keep values small or
account for that arena separately.

### Reader slots

There are 64 reader slots. Each read session holds one for its lifetime, and
each cursor a read session has open beyond its first holds one more while it
lives. When none is free, `start_read_session()` or `create_cursor()` throws
`std::runtime_error` naming the limit; nothing else is affected, and a slot is
reusable as soon as its holder is destroyed. A live cursor keeps the version
it reads, and everything that version shares with nothing newer, allocated.

## Large Engine: keep the working set close

The Large Engine uses stable 32-bit object IDs with movable storage. Background compaction
reclaims and rearranges segments. Optional access-frequency tracking promotes
hot objects and groups them together, improving locality without requiring the
entire dataset to remain resident.

Configure `max_pinned_cache_size_mb` and `enable_read_cache` before opening the
database. The pinned-segment budget is one part of process memory; allow for
metadata, writer buffers, retained versions, OS cache, and application memory.
See [configuration](operations.md#configuration) for an example.

`max_database_size` is a storage limit, not a
measured throughput or scale guarantee. Both profiles pass the shared API and
clean-reopen tests; comprehensive crash/power-loss and sustained beyond-RAM
validation is incomplete. The [durability guide](operations.md#durability)
describes the supported policies and current validation coverage.

### Bounding and watching storage

The Large Engine keeps its data in one file of 32 MiB segments (`segs`) that grows a
segment at a time. Two options bound it; both are part of the config passed to `open`
and are in force from the open itself:

| Option | Meaning | Default |
|---|---|---|
| `max_database_size` | The operator's limit on the size of the segment file. May be far below the free space of the disk. The file never exceeds it. | none (32 TiB, the most the format addresses) |
| `min_free_disk_space` | Space the store leaves free on its filesystem. | 1 GiB |

**The limit in force** is the smaller of the two bounds:

```
limit = min(max_database_size, size of the store + free space of the filesystem − min_free_disk_space)
```

Free space is what the filesystem reports as available to the process (`statvfs`
`f_bavail`), not its capacity, and it is read again **each time the store is about to
grow by a segment**: other programs fill the disk while the store is open. Growing
reserves the segment's blocks (`fallocate` on Linux, `F_PREALLOCATE` on macOS), so a
filesystem that has no room says so at that call.

`db->set_storage_limits(max_database_size, min_free_disk_space)` changes both on an open
store, at any time after `open` (also before the first session exists) and from any
thread. The address space for the segment file is reserved at open and bounds how far
`max_database_size` can be raised without reopening: four times the configured limit
(at least 64 GiB); with no limit configured, the filesystem's capacity; never more than
32 TiB. `usage().address_space_bytes` says what it is.

`db->usage()` reports where the store stands; it costs one `statvfs` and may be called
from any thread:

| Field | Meaning |
|---|---|
| `size_bytes` | Length of the segment file now: every segment the store has taken from the filesystem, written or prepared and empty (the reserve is such segments). Not the amount of data, and not the whole store |
| `store_bytes`, `store_disk_bytes` | All the store's files, by length and by blocks allocated (what `du` says): the segment file and about 126 MiB beside it in a new store |
| `limit_bytes` | The limit in force now |
| `bound` | Which bound that is: `configured_size` or `disk_space` |
| `max_database_size`, `min_free_disk_space` | As configured |
| `disk_free_bytes`, `disk_free_known` | What the filesystem reported |
| `cannot_grow` | The last attempt to add a segment was refused (cleared when one succeeds or the limits allow one) |
| `last_reservation_error` | `errno` of the last refused block reservation, 0 if none since the store last grew |
| `available_segments` | Segments that exist with their storage and are nobody's, less those promised to writers |
| `reserve_segments` | Segments ordinary writes leave alone once the store cannot grow (4) |
| `ordinary_bytes_left`, `ordinary_segments_left` | What ordinary writes can still be given, to a segment: `available_segments` plus what the store may still grow by, less the reserve. **Ordinary writes are refused when this is 0.** Show this as "left for writes" |
| `reserve_bytes_held` | How much of the reserve exists as segments in the file now (128 MiB once the store has stopped growing) |
| `promised_segments` | Segments promised to sessions for writes they announced |
| `address_space_bytes` | The most the file can reach in this open |
| `blocks_reserved` | False when the filesystem does not reserve blocks (see [operations](operations.md#a-full-store-or-a-full-disk)) |
| `refusals_inside_writes` | Writes that failed after they had begun: refused, or ended by another error (see below). 0 unless an error that is not a full store ended a write |
| `background_deferrals` | Passes in which the compactor or the read-cache promotion found no segment it could be promised and left its work for later |

**What a caller sees.** A write that needs room the store cannot give throws
`psitri::storage_full` (`psitri::big_engine::storage_full` is the same type; the Small
Engine's derives from it). It carries which bound refused (`which`), the limit, the
store's size, and for the disk bound the free space, the margin and the `errno` of a
refused reservation; `what()` says the same in words and names the option.

- It is thrown by the calls that write: `upsert`, `upsert_typed`, `upsert_subtree`,
  `remove`, `remove_range_counted`, on a transaction, a savepoint frame, a subtree handle
  or a detached tree. `create_subtree(key)` and `open_subtree(key)` only open a handle
  and do not throw it.
- It is thrown **before the call has changed anything**. A write asks for what it may
  need before it starts: segments for its value and for the copies of the path to its
  key (8 MiB, a bound for a key of the greatest length), and free control blocks. The
  value is copied into the store once per write, also when the page its key belongs to
  is full and is split first, so what the write asks for is a bound on what it
  allocates (debug builds assert it at every allocation; the tests check it for values
  of 8 to 70 MiB stored into full pages). It
  is promised only segments that exist with their storage, so a value of many segments
  makes the store grow first and is refused whole if it cannot. The transaction holds
  everything written before the refused call: abort it (everything is released) or
  commit what it has.
- `upsert_subtree` refused leaves the tree or subtree that was passed in with the
  caller, as it was, also when it was passed by `std::move`.
- `remove_range_counted` removes all of its range or nothing.
- `commit()` throws it only when the transaction has subtree handles open, because
  commit writes them back into their parents. That is the one case in which the
  transaction does not survive the refusal: the commit has published nothing and the
  transaction is aborted.
- It is never thrown to a reader, a cursor, a snapshot or a read-only open, and never
  from `open`. The background threads never throw it and never stop for it.
- An I/O error while the file grows (`EIO`, a read-only filesystem, no address space) is
  not `storage_full`: the writer that needed the growth gets `std::system_error`.
  Only "no space", "over quota" and "file too large" are a full store.
- Any other exception from a write call (`std::system_error` as above, `std::bad_alloc`,
  `std::invalid_argument` for a key or value that is not accepted) is one of two things,
  and `tx.must_abort()` says which. Thrown before the write began (the arguments were
  checked and the room was asked for; `must_abort()` is false), it has changed nothing
  and the transaction goes on. Thrown after it began (`must_abort()` is true), the
  transaction's tree may be half changed: see the next paragraph.

A write is not refused once it has begun, because what it needs was promised first. The
engine does not rest on that alone, and a write can still be ended by an error that is
not a refusal. **Whatever exception leaves a write after it has begun, the transaction
knows it** (`must_abort()`): it can only be aborted, its `commit()` throws and
publishes nothing (`storage_full` when the write was refused for lack of room,
`std::runtime_error` when it was ended by anything else), and a detached tree it was
made through is dropped by `get_tree()`. The published root is never touched by a write.
`usage().refusals_inside_writes` counts these writes of both kinds; refusals are
expected to stay at 0.

What such a write leaves in the transaction before the abort depends on how the engine
splits a full page. Where the write cannot be refused (the store can grow, its last
attempt to grow did not end in an I/O error, and the session's segment is not one of
the reserve) the split changes the nodes the transaction owns in place, and an
exception between its steps leaves the transaction's own tree half changed: that is
why it must be aborted. Everywhere else the split is made on a copy of the path, and a
refusal at any allocation leaves the transaction's tree exactly as it was before the
call and no object behind. Both are tested at every allocation of some thousands of
writes (`tests/api/large_engine_crash.cpp`, `[fault]`): refusals on the copying path
(13,000 of them; the tree is unchanged, nothing is left, the transaction must abort),
and `std::bad_alloc` and `std::system_error` on the path that changes nodes in place
(20,000; the transaction must abort, its commit is refused, the published root is
intact, and the abort gives back every object).

**The reserve.** Once the store cannot grow, the last four free segments (128 MiB) are
kept out of ordinary writes: ordinary writes are refused while no more than four
segments are free or still obtainable. **The reserve lies inside the segment file, not
between the file and the limit.** The store grows up to its limit (to a whole segment)
while ordinary writes go on, and they stop when the segments that are left in the file,
prepared and empty, are the four of the reserve. So at the first `storage_full`
`size_bytes` is within one segment of `limit_bytes`, 128 MiB of the file are unwritten,
and `ordinary_bytes_left` is 0. In the test that measures it, a store of 288 MiB (seven
of its nine segments prepared and empty) was given a limit of its size plus 256 MiB:
it took 370 MiB of 1 MiB values and refused the next with `size_bytes` at the limit of
544 MiB (17 segments: 12 written, 4 reserve, 1 promised to the compactor); with plus
160 MiB it took 274 MiB and stopped at 448 MiB. They lie inside `max_database_size`; on the disk
they may come out of the last 128 MiB of `min_free_disk_space`. Two of the four are for
removes: `remove` and `remove_range_counted` copy the path to a key before the old path
is freed, and may open a segment of the reserve for it. A segment opened that way takes
no ordinary write for as long as the store cannot grow. The last two are for the
compactor alone, which needs room to copy the live part of a segment before the segment
can be reused. No writer takes a segment of the reserve without a promise for it: a
session that needs a segment it did not announce (the engine's writes announce what
they need; a program that uses the allocator directly may not) is given one by the same
rule as an announced write, or `storage_full`. On a store that cannot grow the compactor takes the deadest segments
whatever the configured thresholds, as long as the 64 deadest hold a whole segment of
dead space between them (what one segment holds: 32 MiB less its 64-byte footer, so one
segment with nothing live in it is enough by itself); a segment with nothing live in it
comes back without needing any room. Dead space, here and for the thresholds, is a
segment's freed space without what the compactor's own copies left unused in a segment
it filled (the headers that end its passes, and the end no object fitted in when that
end is under half a segment): a copy of such a segment leaves the like again, and
counted as dead it kept the pass running for as long as the store was open
(gofractally/psitri#68). The compactor keeps that record in memory: after a reopen each
such segment may be moved once more.

**What is guaranteed on a store that cannot grow**

- Readers, cursors and snapshots are unaffected.
- **Dropping a root** (`tx.primary().set_root({})` and `commit()`) allocates nothing,
  always works, and gives its tree's segments back.
- **Raising the limit or freeing disk space** makes the store grow again in the same
  open; nothing has to be reopened.
- **Reopening**: a store at its limit opens read-write like any other. The free end of
  the file is given back at a clean close, so it comes up with room for its reserve
  under the same limit. Segments the store had kept are found again at the next open
  and are usable however full the disk is.
- **Removes** work while the session has room in its segment or the reserve has a
  segment for it, and what they free comes back as segments once the compactor has moved
  what is still live in them and no reader holds a version that uses the old ones. A
  remove that finds the reserve used up waits up to a second for that and is then
  refused, like any write.

**What is not guaranteed**

- That removes can always empty a full store. Every remove copies the page that held
  its key (2 to 4 KiB) and the routers above it into the session's segment, and what it
  frees lies in a page somewhere else. When the removes' two segments are full of such
  copies and no segment has become dead enough to be worth moving, removes are refused.
  In the tests a 512 MiB store of about 900,000 keys and a 2 GiB store of 3.4 to 5.9 million
  keys were emptied one remove and one commit at a time, in key order and in random
  order, without a refusal. The larger the store, the thinner scattered removes spread
  the dead space; a store of hundreds of GiB has not been tested and should be expected
  to refuse scattered single removes after some thousands. What then helps is removing
  in key order (which empties whole pages and segments), dropping a root, raising the
  limit, or freeing disk space.
- `remove_range_counted` on a large range. It is all or nothing and copies every page
  it touches, so a range that needs more copies than the reserve holds is refused, and
  refused again on every retry. Remove a large range in several transactions.
- More than two sessions removing at once on a store that cannot grow: the removes'
  two segments go to the first two sessions that need one, and a third session's removes
  are refused until one comes back.
- A store whose `max_database_size` is set below its size, or less than 128 MiB above
  it, has no room for a reserve under its limit. It opens and reads (the Small Engine
  refuses that open; here the limit does not size the mapping), but if it has no free
  segment nothing can be written or removed until a root is dropped or the limit is
  raised.
- A write session that is idle keeps at most one promised segment until it is
  destroyed.

`tests/api/large_engine_crash.cpp` (`[full]`) fills stores to refusal at the configured
size, at the disk bound, with refused reservations, with no control block left and under
a process file size limit; with one writer and with four; checks the exception and
`usage()`; audits every reference count and segment after each refusal; empties and
refills; removes in random order; raises the limit on an open store; reopens at and
below the limit and in a loop; and kills the process at each step of the refusal and of
the reservation.

## Model application revisions with owned trees

The Large Engine can store a tree as a value in another tree. Put a revision's related tables
beneath **one manifest root**, attach owned subtree handles, and publish that
manifest once. Publishing independent root slots is not an atomic multi-root
transaction.

The [revision example](../../examples/api/revisions.cpp) saves a state subtree,
updates the active state, closes and reopens the database, and restores the
saved version. Handles belong to their originating database; do not copy their
raw IDs into another database.

The Large Engine's `sub_transaction()` is a savepoint over the transaction's primary root. It
keeps the primary working root and, for every subtree open through `open_subtree` or
`create_subtree` at that moment, that subtree's key and working root. Aborting the frame
(or destroying it without `commit()`) puts the primary root back and leaves open exactly
the subtrees that were open at the savepoint, each as it was then:

- Edits made inside the frame, on the primary root or through any subtree handle, are
  discarded. Edits made before the frame, including those made through a subtree handle
  and not yet written back, are kept.
- Subtrees opened inside the frame are closed and what was written through them is
  discarded.
- Subtrees are matched by key. If `primary().set_root(...)` was called inside the frame
  (it closes every open subtree handle), the subtrees that were open at the savepoint are
  open again after the abort, with the edits they held at the savepoint. References
  obtained from `open_subtree` before that `set_root` are no longer valid; call
  `open_subtree` again.
- Aborting does not allocate and cannot fail; what it needs is set aside when the
  savepoint is taken (nothing, when no subtree is open).

Other roots of the transaction (`open_root`) are not covered by the frame. Use an owned
manifest replacement when your rollback boundary covers a complete hierarchy of
application state.

## Optional configurations

Experimental engines are separate from the shared source contract:

| Configuration | Purpose | Availability |
|---|---|---|
| `psitri::experimental::tiered_engine<Hot, Base>` | Hot delta with background merging into a base engine | `<psitri/experimental/tiered.hpp>`, target `psitri::experimental` |
| `psitri::experimental::write_engine` | Refcounted tiering with the Small Engine over the Large Engine | Same explicit experimental target |
| `gcart`, `sal_gc` | Garbage-collected storage | `experimental/` sources |
| `rcart`, `sal_hybrid` | Hybrid reference-counted storage and allocation | `experimental/` sources |
| `start_ver`, `walart` | Version-based reclamation and write-set storage | `experimental/` sources |

The tiered aliases do not satisfy `psitri::engine`: their removal results and root
semantics differ, and they lack its owned composite snapshot interface. Use the
maintained Small Engine and Large Engine profiles for applications targeting the shared contract.
A source namespace alone does not establish API support or production readiness.

## Data portability

The common API is a **source contract**. Changing engine types does not convert
files, and raw object IDs are not portable between databases. Move data through
logical export/import or a separately validated converter. Validate snapshot
retention, rollback, errors, recovery, and your workload's memory requirements
when adopting a different engine or upgrading a persisted format.
