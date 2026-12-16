# Lifetimes, concurrency, and durability

## Ownership and shutdown

A database owns its engine and mapped storage. Sessions, cursors, and snapshots
refer back to it. Their returned `shared_ptr`s and owned root references do not
extend the database object's lifetime. Destroy in this order:

1. Mutable tree handles and active transactions (commit or abort first).
2. Cursors, callback views, and owned tree snapshots.
3. Read and write sessions.
4. The database.

The examples declare the database first so C++ reverse-order destruction does
this naturally. Do not return a cursor or snapshot from a function whose local
database is about to close. Root ownership keeps a *version* alive; it does not
keep its database mapping alive. A cursor from an attached snapshot pins the
root version independently, but still depends on the database and session.

A snapshot remains frozen across subsequent commits. Copying it retains the
same version, not a deep copy of all data. Long-lived snapshots retain old
nodes and can increase disk usage, allocation pressure, and reclamation work.
Drop obsolete revisions deliberately. In-memory snapshots are not persistent
revision records; the Large Engine can store their owned subtrees in a manifest.

## Concurrency contract

Roots are independent. Each writer thread creates its own write session and
uses it only on that thread; write sessions working on different roots run at
the same time and do not wait for each other.

A transaction holds its root's writer from `start_transaction` until it commits
or aborts. A second transaction on the same root, from any session, waits and
then starts from what the first published, so no commit is lost and nothing is
retried. Starting a second transaction on a root while the first is still open
therefore waits for the first, and if nothing else is going to finish the
first, it waits forever: do not start one on a root your own code still holds
through another session. What a Small Engine session can tell about its own
misuse it reports: `start_transaction` on a session that already has a
transaction open throws `std::logic_error`, and `open_root` throws for a root
at or below one the transaction already holds. Additional roots opened with
`open_root` wait for their writer when opened in ascending index order.

A Small Engine session is not thread-safe, and it is not tied to the thread
that created it: a write session, a read session, or a transaction in progress
may be used from any thread as long as only one thread uses it at a time,
which the caller arranges (a lock or a strand). A root's writer lock belongs
to the transaction that holds it, not to a thread, so a transaction started on
one thread may be committed or aborted on another. Nothing in the engine
depends on which thread calls. Builds with assertions enabled stop the process
with a message when two threads are inside one write session at once.

A session keeps its database open: the store closes when the last handle to
the database and the last session are gone. Trees, transactions and cursors
are lighter and do not; each must be destroyed before the session it came
from. (The Large Engine's `shared_tree` belongs to the store, not to a
session, and must be destroyed before the store closes.)

Readers never wait for a writer's work: they are excluded only for the moment
a root is published. `tests/api/writers.cpp` checks these rules on both engines.

Each reader thread creates, uses, and destroys its own read session and cursor.
Keep sessions, snapshots, and cursors on their creating thread. The database
may be shared with reader threads provided it outlives them all. Join readers
before database destruction. Opening a read session does not freeze the root;
creating a cursor does. A new cursor sees a new committed snapshot; an existing
cursor never silently advances to a newer commit.

A read session may hold several cursors, each on the snapshot it was created
on. Do not pass a writer's owned snapshot to another thread; use that thread's
read session to acquire its own. The portable contract does not promise a
snapshot that can be handed between threads; the Large Engine's `shared_tree`
is such a handle.

Trees, transactions and cursors made through a Large Engine write session
refer to that session and must not outlive it; a `shared_tree` does not and
may. The Large Engine also supports **serialized handoff** of an inactive
session and its retained handle graph between threads. One shared synchronization gate
must cover every native operation and every handle copy or destruction that
touches that session, including cursors and owned snapshots. The requirement is
that two threads are never active on one SAL session simultaneously. Finish
each mutable transaction on one thread before releasing the gate; do not carry
a borrowed view or active residency scope across a handoff. Keep the database
alive until the entire handle graph is destroyed. A wrapper can enforce this
with a common mutex and opaque retained handles. This profile-specific pattern
does not provide concurrent access to one session and does not change the
portable creating-thread rule above.

### Read path and synchronization

**Practically lock-free:** once a snapshot is acquired, tree traversal does
not take node mutexes.
Readers follow immutable snapshot data while the writer changes private paths.
A reader does not wait for the writer's transaction to finish.

The Large Engine's `sal::read_lock` is an **atomic residency marker**, not a blocking
reader-writer mutex. Entering the read scope publishes the session's recycling
position; leaving clears it. The compactor can relocate objects while retaining
their old storage until readers finish. Long read scopes defer segment reuse,
and can eventually limit compaction progress; they do not make the reader wait
for a compactor lock. Node resolution loads the object's location atomically.

The Small Engine follows fixed addresses. Its read-session cursor acquires a snapshot by
publishing an atomic hazard slot and validating the root, retrying if publication
races with a commit. No relocation pin is needed during traversal.

| Boundary | Synchronization |
|---|---|
| Large Engine: acquire a published snapshot | Shared per-root mutex protects loading and retaining the root |
| Large Engine: start a write transaction | Per-root writer mutex held until commit or abort |
| Large Engine: publish a root | Exclusive root-publication mutex |
| Small Engine: acquire a read-session cursor | Atomic hazard publication and root validation |
| Small Engine: acquire an owned root / publish roots | Root-publication mutex |
| Small Engine: start a write transaction | Per-root writer mutex held until commit or abort |
| Allocation and maintenance | Atomic fast paths plus locks or waits on some segment-claim, growth, sync, and release paths |

Root acquisition can therefore wait behind publication, even though an already
acquired snapshot can continue reading. Writer serialization and publication
are separate from reading the tree. **Mutex-free snapshot traversal** is the basis of the
practically lock-free design; the whole database does not promise formal lock-free
or wait-free progress. Page faults, storage I/O, and allocation can also wait.

A callback's byte view is borrowed only for the call. The Large Engine retains the atomic
residency marker for a borrowed view; a long callback can delay storage reuse.
Copy data before queueing it to another thread, doing slow I/O, or awaiting
anything. Native `pinned_value()` also holds a residency marker and is intended
for short scopes; it is outside the common API.

Do not mix multiple writable opens of the same directory or assume a shared
multi-process writer protocol. Read-only opens in the Large Engine use a shared advisory
lock and refuse while an exclusive writer owns the database. The Small Engine rejects
read-only opens: `open` with `open_mode::read_only` throws `std::runtime_error`
saying the engine does not support it, before creating or touching any file.
While a Small Engine store is open its files are locked exclusively, so a second
open of the same directory, from the same or another process, throws. Open only a
matching engine and compatible disk format.

## Configuration

Choose `Engine::config`, not another engine's config type. Set it before open.
`cfg.sync_mode` is the common setting. Other fields are profile-specific:

| Profile / field | Meaning |
|---|---|
| Small Engine: `max_segments` | Ordinary arena ceiling in 8 MiB segments; default 4,096 = 32 GiB. Writes that need more throw `storage_full`; see [bounding and watching storage](engines.md#bounding-and-watching-storage). Companion large arena reserves up to `min(max_segments, 512)` segments of 2 GiB. |
| Small Engine: `background_release` | Use the release thread (default true), or reclaim inline |
| Small Engine: `reserve_bytes` | Room kept for removes once the store is at its limit; 0 (default) is a sixty-fourth of the store between 128 KiB and 1 MiB, at most 4 MiB. See [bounding and watching storage](engines.md#bounding-and-watching-storage). |
| Small Engine: `write_protect_on_commit`, `checksum_on_commit` | Accepted for source compatibility and ignored |
| Large Engine: `max_pinned_cache_size_mb` | Budget for pinned SAL segments; not a total RSS cap |
| Large Engine: `enable_read_cache` | Enable read-driven hot object promotion; profile default false |
| Large Engine: `read_cache_window_sec` | Access-decay interval used for hot object promotion |
| Large Engine: `max_database_size` | The operator's limit on the size of the store, in bytes; the segment file never exceeds it. Default: none (32 TiB, the most the format addresses). Writes that need more throw `storage_full`; see [a full store or a full disk](#a-full-store-or-a-full-disk). Also sizes the address space reserved at open: four times the limit, at least 64 GiB. |
| Large Engine: `min_free_disk_space` | Space the store leaves free on its filesystem, in bytes; default 1 GiB. The limit in force is the smaller of `max_database_size` and store size + free space − this. |

Both profiles default to `sync_mode::none`. The Large Engine's profile defaults disable
`write_protect_on_commit` and `enable_read_cache`. Other SAL runtime settings
are configurable through the profile config and forwarded by the factory. The explicit
`open_mode` controls read-only operation and overrides `cfg.read_only`.

For example, before opening a database using the Large Engine:

```cpp
psitri::big_engine::config cfg;
cfg.sync_mode = psitri::sync_mode::fsync;
cfg.max_pinned_cache_size_mb = 256;
cfg.enable_read_cache = true;
```

Budget for metadata, writer segments, unpinned OS cache, retained snapshots,
application memory, and temporary compaction space as well as this pinned
budget. Do not set it equal to all available RAM. SAL may clamp the effective
budget to platform limits; for diagnostics inspect
`db->underlying_allocator().get_runtime_config()` with no concurrent config
mutation. This is a diagnostic specific to the Large Engine, not the generic API.

Environment overrides `HEART_READ_CACHE=1`, `HEART_READ_CACHE_SEC`,
and `HEART_PINNED_MB` take precedence over these respective fields when set.
Clear them when validating application configuration. Layout experiments and
`engine_for_testing()` are not supported application tuning APIs.

## A full store or a full disk

Both engines treat a store that cannot take a write as an ordinary error: the write
throws `psitri::storage_full`, the transaction can be aborted, the store stays open,
and reads and removes go on. Nothing is aborted and nothing has to be reopened. The
Small Engine's limit is `max_segments` ([details](engines.md#bounding-and-watching-storage));
the rest of this section is the Large Engine
([details](engines.md#bounding-and-watching-storage-1)).

**What an operator sets.** `max_database_size`: how large the store may become;
leave it unset to let the disk decide. `min_free_disk_space`: how much of the
filesystem the store leaves alone (default 1 GiB); set it to what everything else on
that filesystem needs. The limit in force is the smaller of `max_database_size` and
the store's size plus the filesystem's free space less `min_free_disk_space`,
evaluated each time the store is about to grow by a 32 MiB segment.

`max_database_size` bounds the **segment file** (`segs`, `usage().size_bytes`), not
the store's directory: the other files (segment and session tables, control blocks,
share counters, roots) are about 126 MiB in a new store and grow with the number of
objects, not with their size, and `usage().store_bytes` is the total. A limit taken
from `du` of the directory is therefore that much higher than the same figure taken
from `size_bytes`. And `size_bytes` is not "data written": the file includes segments
that are prepared and empty, among them the 128 MiB reserve, so ordinary writes are
refused when the file has reached the limit and only the reserve is unwritten;
`usage().ordinary_bytes_left` is what is left for writes.

**What an operator sees.** `db->usage()` gives the store's size, the limit in force,
which bound it is (`configured_size` or `disk_space`), the filesystem's free space
and whether the last attempt to grow was refused. The first refusal is also logged
once ("the store cannot grow: ..."). A node should report these numbers regularly
and warn before `size_bytes` reaches `limit_bytes`.

**What the embedder does.** Catch `psitri::storage_full` around the writes of a unit
of work (it comes from the write calls and from `commit()` of a transaction with open
subtree handles; never from a read, a cursor, a snapshot or `open`). It is its own
type: a corrupt store never arrives as `storage_full`; an I/O error while the file
grows arrives as `std::system_error`; a failed flush still ends the process with exit
code 74 (below); and a store written by an incompatible version of the format is
refused at `open` with `psitri::incompatible_store`. To stop cleanly:

```cpp
try
{
   auto tx = ws->start_transaction(root);
   apply(tx, block);  // upsert / remove ...
   tx.commit();
}
catch (const psitri::storage_full& full)
{
   // The transaction was rolled back by its destructor. Nothing of this block is
   // published; everything committed before is intact and readable.
   log_error("storage full ({}): {}",
             full.which == psitri::storage_full::bound::disk_space ? "disk" : "max_database_size",
             full.what());
   stop_accepting_work();  // readers may go on; then close the database normally
}
```

Closing is an ordinary clean close. The node starts again once there is room: a
higher `max_database_size`, a lower margin, or space on the disk. The limits are read
from the config at `open`, and `db->set_storage_limits` changes them on an open store,
before or after the first session. Give the store a `max_database_size` at least
128 MiB above its size: under a limit closer than that it has no room for the reserve
that removes work from. What removes can and cannot do for a full store is set out
under [bounding and watching storage](engines.md#bounding-and-watching-storage-1).

**Stores written by an older build.** The mapped `header` file carries a stamp of its
layout. A store whose header has another layout (any store written before the stamp
existed, which includes every store written by main up to 9337d4c) is refused at
`open`, read-write or read-only, with `psitri::incompatible_store`; nothing in it is
read as data, changed or "rebuilt". It has to be recreated: there is no conversion.

**Where a full disk can still end the process.** Reserving blocks protects the files
that grow with the data: the segment file, the control-block files (`ptrs/`) and the
share-counter files (`iref/`). It does not cover:

- A filesystem that does not reserve blocks when asked. The store then only extends its
  files, as it did before, and says so once in the log; `usage().blocks_reserved` is
  false. A write to a page such a filesystem cannot back raises `SIGBUS` in whichever
  thread touches it, and no exception can report that. Copy-on-write filesystems
  (btrfs with snapshots or without `nodatacow`, ZFS) can also fail to honour a
  reservation when a reserved block is overwritten.
- A process file size limit (`RLIMIT_FSIZE`): the kernel sends `SIGXFSZ`, whose
  default action ends the process, before the call returns `EFBIG`. Ignore that
  signal; the refusal then arrives as `storage_full` with `os_error == EFBIG`.
- A control-block or counter file that cannot grow is not an error while slots are
  free in what it has; when fewer than 8,192 are free and no zone can be added, writes
  are refused before they start, like any full store.
- The `header` file: about 90 MiB of per-segment and per-session bookkeeping, sparse,
  of which a store uses the pages its segment numbers and session slots reach (one
  page per 256 to 1,024 segments, so one per 8 to 32 GiB of growth). Its blocks are
  not reserved; the first write to one of its pages on a disk with no free block at all
  raises `SIGBUS`.
- The files written when a store is created (`roots`, `session_ops.bin`, the first
  zones of the control-block and counter files) and the few bytes rewritten at each
  open (`types.bin`, the shutdown record): creating a store on a disk that is already
  full fails, with an exception or, where a file is mapped before it is written,
  `SIGBUS`. Create stores with room to spare.
- On Linux a segment that has been emptied is given back to the filesystem (a hole is
  punched) and asked for again before it is reused; that request can be refused like
  any growth, and is reported the same way. While a store cannot grow it keeps its
  emptied segments instead, and finds them again (it asks the filesystem which free
  segments have their blocks) when it is next opened.
- A reservation the filesystem refuses after it has already made the file longer
  (ext4 can) is undone by cutting the file back; a process that dies between the two
  leaves a file ending inside a segment, which the next open trims. This is tested
  with a simulated refusal, not on a filesystem that is really full.

The margin is there so that these cases stay theoretical: with `min_free_disk_space`
above what the other writers on the filesystem can take between two looks, the store
stops asking before the disk is full.

## Durability

Publication, OS flushing, and crash recovery are separate properties. A commit
makes a root visible to new readers. The chosen sync policy requests how
storage is flushed; it does not by itself prove recovery correctness.

| Policy | Intent |
|---|---|
| `none` | No per-commit synchronization request; application supplies any required replay/recovery guarantee |
| `mprotect` | Memory write protection, not a durability guarantee |
| `msync_async` | Asynchronous flush hint |
| `msync_sync` | Blocking mapped-page flush |
| `fsync` | Request filesystem synchronization before returning |
| `full` | Request the platform's strongest supported device synchronization |

Select policy for the deployment's failure model and storage hardware. Blockchain
applications may reconstruct database state from a replicated, authoritative
block log and choose to synchronize derived state less frequently. Specify the
log's durability, replication acknowledgment, and replay window separately.
Full device synchronization is a policy choice, not a universally preferable
setting. Compare [matching durability tiers](../../website/content/fair-comparison.md#choose-the-durability-contract).
There is no universal power-loss guarantee across devices. Do not treat `db->sync()`
as a portable replacement for configured transaction durability: the Small Engine's
standalone `sync()` is currently a no-op, so it is not part of the core concept.

For the Large Engine's SAL storage, requested `msync`, `fsync`, and
`F_FULLFSYNC` operations retry `EINTR`. A terminal flush failure emits a
durability diagnostic and terminates the process with exit code **74**
(`sal::durable_io_failure_exit_code`). It does not return a successful commit,
unwind a transaction, run exit handlers, or allow later writes. A root or its
recovery record may already have reached the kernel, so such a failure cannot
be treated as a recoverable transaction rejection. Acknowledge a durable write
only after its configured commit returns successfully.

The write protection a sync puts on what it commits (`mprotect`, with
`write_protect_on_commit` or at the level `mprotect`) is held to the same
contract: `EINTR` is retried, and a failure is terminal. A sync has recorded
the range as closed before it protects and flushes it, so neither can be
asked again afterwards.

The Rust engine (`rust/sal`, `rust/psitri`) does not end a process it is a
library of. The same failures become the store's: the commit, sync or close
returns `Error::FlushFailed`, and so does every later commit, sync and close of
that store, without flushing anything, and a commit or sync of another thread
that was still flushing when the failure was recorded. Nothing more is reported
durable, a segment the compactor had emptied that was still waiting for its
readers is not given out again, the compactor stops, the store is not marked
closed, a read-only open refuses it, and its next read-write open recovers it,
as after the C++ exit. The process that owns the store should end, with the
same exit code (`sal::FLUSH_FAILURE_EXIT_CODE`). Readers in that process may
meanwhile see the root of the commit that failed, if its record had been stored
before the flush that failed; that tree is kept.

One close speaks for a store: the one that gave it up. A `close` through
another handle of the same database that finds the first still at work does
not wait for it while it ends the sessions: it returns `Error::FlushFailed` if
a failure is known by then and `Ok(())` if none is, and the first close's own
flush can still fail after that. Take the result of the close that did the
closing as the store's, never the `Ok(())` of a second one;
`Database::closed_cleanly` answers the same question afterwards.

One flush is outside this in both engines: the `fsync` of the shutdown record,
written when a writer opens the store and when it closes it (after everything
else was flushed and closed). A failure at the open is an error of the open.
At the close the store may stay marked open, and the next writer recovers it:
the C++ close does not report it; the Rust close returns it as `Error::Io`, not
as the store's failure.

That is as it should be, and is not to become exit code 74 or
`Error::FlushFailed`. When the record is written at a close, every file of the
store has been flushed and closed: nothing the store holds is in doubt, and a
record that did not reach the disk costs the next writer a recovery the store
did not need, nothing else. A record that is cut short, unreadable, or half
the old one and half the new reads as not clean: a store is taken for closed
only where the line that says so is whole
(`a_torn_record_does_not_read_as_clean` in `rust/sal/src/shutdown_record.rs`).

After a failed, unacknowledged commit, do not assume that the previous root was
restored. Reopen may find the complete old or complete new state; an actual
storage fault can also require recovery or operator repair. Validate the store
using the supported engine recovery procedures and the application's
authoritative log. A read-only open does not repair the original store.
This failure contract does not strengthen `none` or `mprotect` into durable
policies.

Transactions in the Small Engine sync their companion arena's heads and continuations before
the ordinary arena and root publication, using the configured policy. This
ordering also covers contiguous values in the companion arena.

The API suite verifies **clean close/reopen** with `fsync`. The Large Engine's large-value
suite also exercises refcount reconstruction and explicit full recovery.
Focused Large Engine tests inject ordinary flush errors and interruptions,
verify no acknowledgement after terminal failure, and check consistent,
unchanged read-only reopen without an additional power cut or corruption.
The Rust engine's tests inject theirs through three hooks that `sal` exports
(`testing_fail_flush`, `testing_before_flush`, `testing_flush_calls`). They
are thread-locals of the production build too, consulted on every flush call;
putting them behind a cargo feature is a tidy still to do.
A store at its size limit and a disk without room are covered by
`tests/api/large_engine_crash.cpp` (`[full]`); the disk is simulated there, see
[a full store or a full disk](#a-full-store-or-a-full-disk).
Comprehensive power-loss, arbitrary process-kill, storage-corruption,
and sustained beyond-RAM validation is incomplete. Select the library against your
application's failure model and test recovery on the target storage stack.

### Large Engine: stopping without closing

A Large Engine store records whether its last read-write owner closed it. When it did
not, and the same boot of the operating system is still running, the next read-write
`open` runs the light pass (`sal::recovery_mode::app_crash`) by default: it recounts every
reference from the published roots, frees what no root reaches, and rebuilds the
segments' bookkeeping, at a cost that follows the live data. `db->recovery_performed()`
says what ran. A read-only open of such a store throws; open it read-write once.

Passing `sal::recovery_mode::deferred_cleanup` skips that pass and opens at once. It is
a trade of space for start-up time: every object the dead owner held only in memory, and
every segment its sessions were writing, stays allocated until a later open runs the
light pass (asked for by name, or after the next unclean stop). Nothing published is
lost either way.

A transaction that commits several roots (`open_root`) stores them one after another: a
process that dies between two of those stores leaves the first root new and the others
old. Put state that must change together under one root.

`tests/api/large_engine_crash.cpp` kills a writing process at each marked step of the
allocator and the engine and at random moments, in `sync_mode::none`, and after every
death checks each root against a model and audits every reference count. The audit
walks the trees with the engine's own node decoding: it is independent of the counts
and the free-space accounting it checks, not of how nodes are laid out. Before a
release, also run it once with `LGE_CRASH_ROUNDS=6 LGE_CRASH_RANDOM=300`, and, if the
store-of-64-segments case was disabled with `LGE_CRASH_BIG=0`, with that case on.

### Small Engine: stopping without closing

A Small Engine store records whether its last owner closed it.
`database::closed_cleanly(dir)` reads that without opening the store (a store
that is open at that moment reads as not closed: ask before opening), and
`db->recovered_on_open()` says whether this open found it not closed. When it
was not, `open` rebuilds the free map and the reference counts from the
published roots before it returns: these are derived files that are never
synced and that, after a stop, still describe the dead writer's unfinished
transaction. The rebuild reads every node once, so its cost follows the size
of the live data. If the walk reaches storage outside the arena, `open` throws;
the data and root slots are unchanged and the store stays marked unclean, so
every later open tries again. It does not come back empty.

**What is defended against.** The Small Engine's failure model is the death of
the process: killed, aborted or crashed in any thread, at any instruction,
while the operating system keeps running. The operating system keeps every
byte the process wrote to its shared mappings, so a commit is complete the
moment the new root is stored in the mapped root slot (one atomic 64-bit
store), in every `sync_mode` including `none`. Loss of power and failure of
the operating system are **not defended against, by decision**: after one, a
store may be missing recent transactions or be unreadable in ways `open` cannot
detect (nodes and root slots carry no checksums), whatever the `sync_mode`.
The flushing modes ask the operating system to write earlier; nothing tests
what survives.

After the process dies, the next `open`:

- holds every transaction whose `commit()` returned, and each transaction that
  was in flight either wholly or not at all;
- rebuilds the free map and reference counts exactly (no storage is leaked and
  none is freed while referenced), from the root slots and node bytes alone:
  nothing that lived only in the dead process is needed;
- can itself be interrupted at any point and repeated.

A transaction that commits several roots stores one root slot after another
(in ascending root order). Readers and owned snapshots taken in a running
process see such a commit whole, but a process that dies between two of the
stores leaves the earlier roots new and the later ones old: **a multi-root
commit is not atomic across a process death.** An application that needs it to
be must be able to tell and repair (for example by storing the same sequence
number in each root).

`tests/api/small_engine_crash.cpp` is the evidence: writers on six roots (two
of them written by one transaction), slots that share whole trees, old
snapshots put back as roots, rolled-back transactions, values in one line,
several lines, the large-value arena and in chunks, readers and owned
snapshots; the process is killed at each marked step of commit, release,
growth, creation, the storage ceiling and its reserve, clean close and
recovery itself, and at random times; after every death the store is opened,
compared key by key with a model, and every reference count and free-map bit
is checked against a recount of the roots; then writing continues on the same
store. The recount keeps its own tallies but visits nodes with the engine's
own walk, so it checks the count bookkeeping, not node decoding; the key by
key comparison is the check on what is reachable. One case dies at every
marker the engine has except two of the large-value arena that need about
2 GiB of large values (`large.segment.release`, `large.segment.sweep_claim`).
A second test checks, after single operations, before each root store inside
commit and after commit, that no byte reachable from a root slot, or from a
version a snapshot or reader holds, has changed. These tests have run on
macOS arm64.
`tests/api/small_engine.cpp` kills a single writer at random moments in each
flushing mode.

Typed values (`register_value_types`): recovery rebuilds the engine's own
counts and calls no retain or release hook. Every stored typed value is there
and keeps the reference it was stored with; values of the unfinished
transaction and of versions that were waiting to be released keep references
nothing will release. `db->typed_values_found_by_recovery()` says how many
typed values the recovery walked over; an application whose types count
references outside the store reconciles them itself when it is not zero.

A failed `msync`, `fsync` or `F_FULLFSYNC` in a flushing mode ends the process
with exit code 74 before the commit returns, as for the Large Engine.
`sync_mode::mprotect`, `write_protect_on_commit` and `checksum_on_commit` are
not implemented by the Small Engine and are refused at open.

Use `create_only` for new databases and `open_existing` for expected existing
ones so missing data is not mistaken for a fresh successful open. Keep external
backups and engine/revision metadata in your deployment process. Never switch
the engine type and point it at existing files; migrate via logical data export
and import or a separately validated converter.
