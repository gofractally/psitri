# What the per-session I/O counters cost (2026-12-13)

For gofractally/psitri#63: the Rust engine now counts, in a block of its own
for each session, the bytes its users read and write, the bytes its sessions
allocate, and (from the reads the read cache samples) the reads that found
their object in a pinned segment and in another one (`rust/sal/src/session_io.rs`).
This is the measurement of what that costs the engine's users, before and
after, with the engine's own benchmark programs, one thread and several.

A measurement on a developer machine that was in use (load average 6 to 10 of
16 cores throughout). The first two runs, of the first version of the
counters, were undisturbed. The first two runs of the code as committed were
not: the machine's speed came and went under them (see "Contention"). A
third, with the machine held awake for its length, was undisturbed, and the
figures for the committed code are taken from it. The result, in short:

- Writes, cursors and scans, and the read cache's sampling path: no
  difference that the runs of one binary do not show among themselves.
- The fastest read there is (a point read of a 24-byte value through a tree
  the thread keeps, 82 to 87 ns): 1 to 2 % slower in the release profile and
  2 to 3 % slower built as one codegen unit, 0.7 to 2.4 ns a read.
- `user_read_bytes` is the only counter on that path, but that difference is
  not the count itself. With the count compiled out (the feature
  `user-read-bytes` off) the release-profile build reads 2.4 to 3.4 % faster
  than with it, and the one-codegen-unit build 0.4 to 2.4 % *slower* than
  with it. Where the compiler puts the read's code (whether
  `Tree::get_range_with` is inlined into the caller's loop, for one) moves
  this figure by more than the count does: the baseline itself differs by 5
  to 6 % between the two builds.
- Marking `psitri::big`'s read wrappers `#[inline]` does not settle that: it
  makes this read 2 to 4 % *slower*, and the read inside a transaction 1 to
  5 %, in the baseline, in the committed code and with the count compiled
  out alike (a fourth run). The call moves one layer down and is paid by
  every caller.
  Not done; what a change that does it properly has to cover is below.
- Telling hot from cold at every read (a word of the pinned map and two adds
  for each object read) instead of estimating it from the sampled reads
  costs 2 to 5 % of point reads and 4 to 6 % of inserts and updates
  (variant C below): not done.

Not release evidence.

## Conditions

- Apple M4 Max, 16 cores (12 performance, 4 efficiency), 128 GiB, macOS 15.2,
  APFS, stores in a directory of the internal disk. `sync_mode` none.
- rustc 1.100.0 (0ef1bc386 2026-11-09), `cargo build --release`: the
  workspace's release profile (optimization level 3, 16 codegen units, no
  LTO). For the builds named `A1` and `R1`, the same with
  `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1`.
- before (`A`, `A1`): the parent of the commit that adds this directory (the
  benchmark programs, and no counter). after (`R`, `R1`): the code of the
  commit that adds this directory. For the first two runs of it the binaries
  were built one step before that commit, from the same code (the commit
  changed comments and a test after them); for the third run, from the
  commit after it, which adds the feature `user-read-bytes` and leaves the
  code that is compiled with the feature on as it was.
- `N`, `N1` (third run): that same commit built with `--no-default-features`
  on the package (`cargo build --release -p psitri --no-default-features
  --example ...`, and the same for `sal_art_ref`): the feature
  `user-read-bytes` off, so that `AllocatorSession::count_user_read` is
  empty. Everything else of the counters stays.
- `AI`, `RI`, `NI` (fourth run): `A`, `R` and `N` with `#[inline]` on the 18
  methods `get_range_with`, `get_with` and `get_point_with` of
  `psitri::big`'s handles and on its `read_range` and `read_point`
  (`inline-wrappers.patch` in this directory, which applies to the commit
  that adds it; for `AI` the same attributes on the baseline). That change is
  on no branch: it is here because it was measured.

## The programs

All five are in the repository and are the same source before and after.

| program | what it runs | read cache |
|---|---|---|
| `psitri` example `bench_readers <dir> 1` | a store of 100,000 keys; 1, 2, 4 and 8 reader threads, each with its own read session, one second each: `get_root` (a tree of the committed root per read), `shared` (a point read through a tree adopted once), `cursor` (a cursor, one `lower_bound`, three `next`) | off |
| `psitri` example `bench_writers <dir> 1` | 1, 2, 4 and 8 writer threads, each with its own write session and root: `insert` (100,000 keys of 8 bytes, values of 24, a commit every 1,000), `update` (the same again, one second), `get` (read back through a transaction, one second) | off |
| `psitri` example `bench_scan <dir> 1000000` | 1,000,000 keys of 24 bytes with values of 16 in one transaction; a full scan with `psitri::big::Cursor`, with a `MergedCursor` over it, random point reads; the same with `sal_art_ref`'s own cursor and tree on the store opened read-only (not counted: a store opened read-only has no sessions) | off |
| `sal_art_ref` example `bench_write <dir> 1000000` | 1,000,000 inserts in a random order, a commit every 10,000; 1,000,000 point reads through a transaction | off |
| `sal_art_ref` example `bench_get_cache <dir>/db 2000000` | on that store, 2,000,000 random point reads five times each: the read cache off; on at a difficulty no draw wins; on at the initial difficulty (one draw in 1,024 per cache line wins); on at the easiest difficulty (every read of an object of one cache line wins). The best of the five is the figure | as named |

`psitri::big`'s default configuration has the read cache off, so the first
four programs measure what every read and write pays: the bytes handed over
and given, and the bytes allocated. What a read that wins the read cache's
draw pays for the estimate of hot and cold reads is in the last two lines of
`bench_get_cache`; its last line is the case where every read pays it.

## Method

The binaries of every variant were built first and copied aside; then the
five programs of each variant were run in turn, and that round repeated, the
order of the variants rotated from round to round (`rounds.sh` in this
directory). `tables.py` makes every table here from the raw output:

    python3 tables.py rounds A B raw/first-version.txt
    python3 tables.py rounds A R raw/final-3.txt
    python3 tables.py rounds A AI raw/final-4.txt
    python3 tables.py undisturbed A R 5 raw/final-1.txt raw/final-2.txt

`rounds` (for the undisturbed runs) gives, for each figure, the median and
the best of the rounds of the two variants, and how much slower the second
is in two ways: the median over the rounds of (round N of the one against
round N of the other), and best against best. "spread" is (slowest -
fastest) / median of the rounds of the first variant: how far a binary is
from itself.

`undisturbed` (for the runs the machine slowed) takes each variant's best
run of a figure over all rounds, counts the runs within 5 % of it and gives
their median. A slowed run was 25 % to 6 times slower, an undisturbed one is
within 2 to 5 % of the best, so the two are not confused; but where a
variant has only one or two such runs of a figure, that figure is not worth
more than they are. The full tables are in `tables/`.

## The code as committed

`raw/final-3.txt`: nine rounds, `rounds.sh <logs> 9 1 A R N A1 R1 N1`, 17:10
to 17:40, with the machine held awake for the length of the run (see
"Contention"). Undisturbed: `A`'s spread is 1 to 7 % for 27 of the 36
figures, 10 to 14 % for eight (`get_root`, the cursor at 2 and 8 threads,
two of the scan's point reads, the update at 4 threads) and 60 % for
`get_root` at 8 threads, where the threads contend for the root.
`tables/final-3-*.md` have every figure, and best against best beside what
is here: how much slower the second variant is than the first, as the
median over the rounds of round N against round N.

| figure | A median | A spread | R vs A | N vs A | R vs N | A1 median | A1 spread | R1 vs A1 | N1 vs A1 | R1 vs N1 |
|---|---|---|---|---|---|---|---|---|---|---|
| get_cache: off, ns/op | 196.5 | 4.2% | +1.3% | +0.6% | +0.5% | 198.4 | 3.9% | +0.2% | -0.9% | +0.1% |
| get_cache: on, no draw wins, ns/op | 196.6 | 4.0% | +1.1% | -0.1% | +0.8% | 198.6 | 4.6% | +0.2% | -0.6% | +0.5% |
| get_cache: on, initial difficulty, ns/op | 197.2 | 4.8% | +2.0% | +1.0% | +1.1% | 199.4 | 4.0% | -0.3% | -0.3% | -0.2% |
| get_cache: on, every draw wins, ns/op | 199.9 | 2.9% | +2.0% | +1.1% | +0.3% | 201.9 | 2.0% | +0.5% | -0.2% | +0.2% |
| readers get_root, 1 thr, ops/s per thread | 5,183,457 | 12.2% | -2.7% | -4.3% | -0.8% | 5,197,390 | 8.4% | -4.3% | -3.7% | +0.2% |
| readers shared, 1 thr, ops/s per thread | 11,488,307 | 3.1% | +0.8% | -1.5% | +3.4% | 12,193,946 | 1.8% | +1.7% | +4.5% | -1.4% |
| readers shared, 2 thr, ops/s per thread | 11,358,289 | 1.8% | +1.9% | -1.4% | +3.1% | 12,014,274 | 3.7% | +2.9% | +5.0% | -2.1% |
| readers shared, 4 thr, ops/s per thread | 11,159,904 | 3.0% | +1.5% | -1.3% | +2.6% | 11,887,851 | 3.3% | +2.2% | +4.9% | -2.4% |
| readers shared, 8 thr, ops/s per thread | 11,176,685 | 2.9% | +1.7% | -0.7% | +2.4% | 11,773,510 | 8.3% | +1.7% | +2.8% | -0.4% |
| readers cursor, 1 thr, ops/s per thread | 1,825,632 | 3.8% | -0.1% | -1.1% | +0.3% | 1,831,150 | 5.5% | +1.1% | -0.1% | +1.2% |
| scan: write psitri::big::Transaction, ns/key | 557.0 | 2.9% | +1.3% | +1.4% | +0.5% | 590.6 | 3.7% | -0.8% | -1.2% | -0.2% |
| scan: scan psitri::big::Cursor, ns/key | 35.9 | 7.0% | +1.7% | +1.7% | -0.3% | 36.6 | 2.5% | +1.4% | +0.5% | +0.5% |
| scan: get psitri::big::Tree, ns/key | 299.5 | 10.1% | +0.7% | -0.3% | -1.3% | 298.7 | 3.2% | +0.4% | +0.1% | +0.6% |
| write: sal_art_ref inserts, ops/s | 1,787,747 | 0.8% | -0.1% | -0.2% | +0.1% | 1,796,036 | 0.8% | +0.4% | +0.7% | -0.0% |
| write: sal_art_ref gets in a transaction, ops/s | 8,135,858 | 4.5% | -1.0% | -0.2% | -2.8% | 8,135,841 | 6.3% | +0.5% | -0.3% | +0.4% |
| writers insert, 1 thr, ops/s per thread | 1,864,558 | 4.1% | -0.8% | +0.6% | -0.3% | 1,849,255 | 3.5% | -0.9% | -0.6% | -0.1% |
| writers update, 1 thr, ops/s per thread | 2,030,187 | 1.6% | +0.7% | +0.2% | +0.0% | 2,018,212 | 3.3% | +0.7% | +0.7% | -0.2% |
| writers get, 1 thr, ops/s per thread | 10,819,059 | 3.6% | +0.1% | +0.1% | -0.0% | 10,899,760 | 5.8% | +1.3% | +2.0% | -0.5% |
| writers insert, 4 thr, ops/s per thread | 1,260,949 | 7.4% | +2.0% | +0.9% | +1.3% | 1,210,789 | 18.4% | -5.4% | -2.5% | -0.3% |
| writers update, 4 thr, ops/s per thread | 1,020,531 | 12.3% | -0.0% | +1.9% | -1.0% | 1,014,714 | 20.2% | -0.2% | -0.7% | +0.6% |
| writers get, 4 thr, ops/s per thread | 9,681,299 | 2.2% | +0.0% | -0.6% | +0.5% | 9,744,313 | 1.4% | +1.6% | +1.6% | +0.1% |

What can be said of them:

- Nothing but the point reads is slower than before by more than the
  baseline is from itself, in either build: inserts and updates, scans,
  cursors, the sal_art_ref programs (its inserts are where the bytes
  allocated are counted) and all four lines of `get_cache`, the last of
  which pays for the estimate of hot and cold reads at every read. Over the
  36 figures the median difference is +0.1 % (`R` against `A`) and +0.3 %
  (`R1` against `A1`).
- `readers shared` is slower at every number of threads: 0.8 to 1.9 % in the
  release profile, 1.7 to 2.9 % as one codegen unit, which is 0.7 to 2.4 ns
  of the 82 to 87 a read takes. Best against best: -0.8 to +1.9 %, and +0.6
  to +1.6 %. The slowed runs had given 1 to 1.5 % and 2.3 to 3.7 % (below).
- `writers get`, the same kind of read through a transaction, is unchanged
  in the release profile (-0.9 to +0.1 % at 1 to 8 threads) and 1.3 to 2.2 %
  slower as one codegen unit, with the count (`R1`) and without it (`N1`,
  1.6 to 2.0 %) alike.

### With the count compiled out

If the count of the bytes handed over were what `readers shared` pays, the
build without it would read as fast as the baseline, and the build with it
slower than that one by what it is slower than the baseline. The two ways of
building say two different things:

| readers `shared` | R vs A | N vs A | R vs N | R1 vs A1 | N1 vs A1 | R1 vs N1 |
|---|---|---|---|---|---|---|
| 1 thread | +0.8 % | -1.5 % | +3.4 % | +1.7 % | +4.5 % | -1.4 % |
| 2 threads | +1.9 % | -1.4 % | +3.1 % | +2.9 % | +5.0 % | -2.1 % |
| 4 threads | +1.5 % | -1.3 % | +2.6 % | +2.2 % | +4.9 % | -2.4 % |
| 8 threads | +1.7 % | -0.7 % | +2.4 % | +1.7 % | +2.8 % | -0.4 % |
| best against best, 1 to 8 threads | -0.8 to +1.9 % | -1.7 to -0.7 % | +0.1 to +2.6 % | +0.6 to +1.6 % | +2.7 to +4.6 % | -3.8 to -1.3 % |

- Release profile: without the count the read is 0.7 to 1.5 % faster than
  the baseline, and 2.4 to 3.4 % faster than with the count.
- One codegen unit: without the count it is 2.8 to 5.0 % slower than the
  baseline, and 0.4 to 2.4 % slower than with the count.

The builds do not differ in what they count but in where the compiler put
the code. In the release profile's `bench_readers` of `R`,
`psitri::big::Tree::get_range_with` is a function of its own that the
benchmark's loop calls, for each of its two point reads (`nm -C` has
`<psitri::engines::big::Tree>::get_range_with::<bench_readers::main::{closure..}>`
twice); in `A` and in `N` it is inlined into the loop, as it is in all three
one-codegen-unit builds. (`bench_writers` has
`Transaction::get_range_with` standing alone in all three release-profile
builds and in none of the others; `bench_scan` has `Tree::get_range_with`
alone in all six.) So in the release profile `R` pays for a call that `A`
and `N` do not make; and where the three are compiled alike, taking the
count out gains nothing. The baseline, the same source, reads 5 to 6 %
faster on this figure as one codegen unit than in the release profile
(`tables/final-3-A-A1.md`).

So the count alone has no figure that this method can give: it is below what
the placement of the code does to this loop, 3 to 5 % either way. What the
committed code costs this read as a whole is the 1 to 3 % above.

The two programs that use `sal_art_ref` directly (`bench_get_cache`,
`bench_write`) are the same code in `R` and in `N`: nothing in them calls
`count_user_read`. Their `R` against `N` is one source built twice.

### `#[inline]` on the wrappers alone

The obvious remedy, tried and measured (the fourth run, `raw/final-4.txt`,
17:49 to 18:18, nine rounds of `A AI R RI N NI`, the machine held awake as
for the third):
`#[inline]` on the methods a caller names (`inline-wrappers.patch`). How
much slower the marked build is than the same source unmarked, median over
the rounds of round N against round N:

| | AI vs A | RI vs R | NI vs N |
|---|---|---|---|
| readers `shared`, 1 thread | +2.5 % | +2.7 % | +3.6 % |
| readers `shared`, 2 threads | +3.0 % | +3.0 % | +3.3 % |
| readers `shared`, 4 threads | +3.6 % | +2.3 % | +3.4 % |
| readers `shared`, 8 threads | +4.0 % | +3.2 % | +2.7 % |
| writers `get`, 1 thread | +4.0 % | +2.1 % | +1.0 % |
| writers `get`, 2 threads | +3.8 % | +2.5 % | +1.3 % |
| writers `get`, 4 threads | +2.9 % | +2.9 % | +2.6 % |
| writers `get`, 8 threads | +3.0 % | +4.9 % | +3.1 % |
| best against best, the eight figures | +2.0 to +5.1 % | +1.4 to +3.5 % | +1.0 to +4.1 % |
| every figure of the five programs, median | +0.4 % | +0.8 % | +0.5 % |

(The unmarked builds' own spread over the nine rounds is 1.3 to 4.6 % on
these figures, and 7.3, 8.9 and 9.8 % on three of the twenty-four.
`tables/final-4-*.md` have
every figure. The same run has `R` 0.8 to 1.3 % slower than `A` on readers
`shared` and `N` between 1.5 % faster and 0.1 % slower, as the third run
had.)

Slower, in all three sources, on both point reads. The attribute does what
it says and no more: the wrappers are inlined, and the generic function
under them, which was inlined into the wrapper before, now stands alone and
is called. `nm -C` on `bench_readers`: in `A` and `N` nothing of the read
stands alone above `OwnedSession::with`; in `R`, `Tree::get_range_with`
(twice, one for each closure); in `AI`, `SessionCore::read` (twice); in `RI`
and `NI`, `SessionCore::read_counted` (twice). In `bench_writers` the
unmarked builds have one `Transaction::get_range_with` standing alone; the
marked ones have, in its place, `OwnedSession::with` over the closure of
`edit_read_range`.

A change that takes the chance out of this read has to mark the whole
generic path from the handle's method to the engine's read
(`SessionCore::read_counted` and `read`, `Gate::with`, `OwnedSession::with`,
the transaction's `edit_read_range` and `edit_read_point`, and the trait
methods of `adb` that forward to them), and move what is rare on that path
out of line (a session's start, the branch for a second session of the
thread, the construction of errors), so that what is inlined is small. That
is a change of its own, with its own measurement; one codegen unit shows
what there is to gain, 5 to 6 % of this read on the baseline.

## The first two runs of the code as committed

Two runs of nine rounds, `rounds.sh <logs> 9 1 A R A1 R1`, 16:06 to 16:29 and
16:31 to 16:50, both slowed for most of their length (see "Contention"):
`raw/final-1.txt`, `raw/final-2.txt`. From the runs near each variant's best
(`tables/final-A-R.md`, `tables/final-A1-R1.md`; "runs" is how many of the
18 those are):

| figure | A, runs | R, runs | R slower than A | A1, runs | R1, runs | R1 slower than A1 |
|---|---|---|---|---|---|---|
| readers `shared`, 1 thread, reads/s | 11,482,920, 4 | 11,343,146, 4 | +1.2 % | 12,111,052, 2 | 11,757,392, 2 | +3.0 % |
| readers `shared`, 2 threads, per thread | 11,383,956, 4 | 11,271,527, 5 | +1.0 % | 12,016,616, 2 | 11,584,534, 3 | +3.7 % |
| readers `shared`, 4 threads, per thread | 11,278,517, 3 | 11,109,346, 3 | +1.5 % | 11,804,301, 2 | 11,536,402, 2 | +2.3 % |
| readers `shared`, 8 threads, per thread | 11,257,830, 3 | (none undisturbed) | | 11,822,053, 1 | 11,442,476, 2 | +3.3 % |
| readers `cursor`, 1 thread, ops/s | 1,834,885, 3 | 1,816,158, 2 | +1.0 % | 1,813,532, 1 | 1,815,104, 2 | -0.1 % |
| scan `psitri::big::Cursor`, ns/key | 35.7, 2 | 36.5, 1 | +2.2 % | 36.4, 1 | 37.1, 2 | +2.1 % |
| get `psitri::big::Tree`, ns/key | 297.9, 2 | 297.3, 1 | -0.2 % | 302.6, 1 | 295.7, 1 | -2.3 % |
| write `psitri::big::Transaction`, ns/key | 565.7, 2 | 561.5, 1 | -0.7 % | 579.0, 1 | 586.6, 2 | +1.3 % |
| writers `insert`, 1 thread, ops/s | 1,871,587, 3 | 1,874,528, 1 | -0.2 % | 1,838,785, 1 | 1,810,665, 1 | +1.6 % |
| writers `update`, 1 thread | 2,018,069, 3 | 2,021,612, 2 | -0.2 % | 2,042,100, 1 | 2,033,662, 2 | +0.4 % |
| writers `get`, 1 thread | 10,797,804, 3 | 10,901,978, 3 | -1.0 % | 11,017,204, 1 | 10,510,546, 3 | +4.8 % |
| writers `insert`, 4 threads, per thread | 1,251,574, 1 | 1,259,254, 1 | -0.6 % | 1,281,710, 1 | 1,245,196, 1 | +2.9 % |
| `sal_art_ref` inserts, ops/s | 1,801,769, 15 | 1,804,058, 15 | -0.1 % | 1,807,204, 13 | 1,806,480, 15 | +0.0 % |
| `sal_art_ref` gets in a transaction | 8,446,008, 11 | 8,481,141, 9 | -0.4 % | 8,372,682, 11 | 8,366,830, 12 | +0.1 % |
| `get_cache`, cache off, ns/op | 191.5, 14 | 192.5, 9 | +0.5 % | 195.4, 10 | 193.8, 12 | -0.8 % |
| `get_cache`, on, no draw wins | 191.6, 13 | 193.8, 12 | +1.2 % | 195.7, 12 | 194.5, 12 | -0.6 % |
| `get_cache`, on, initial difficulty | 190.0, 11 | 194.0, 9 | +2.1 % | 193.8, 12 | 193.9, 12 | +0.1 % |
| `get_cache`, on, every draw wins | 196.0, 12 | 197.3, 6 | +0.7 % | 198.2, 12 | 198.9, 13 | +0.3 % |

What can be said of them:

- `readers shared` is slower in both builds and at every number of threads
  that has undisturbed runs of both: 1 to 1.5 % in the release profile,
  2.3 to 3.7 % as one codegen unit; 1 to 2.5 ns of the 85 a read takes. The
  undisturbed runs of one binary lie within 2 % of each other for this
  figure. `user_read_bytes` is the only counter on that path (the bytes a
  read hands over are summed and added to the session's block after the
  read), and these runs were first taken for its cost; the third run, with
  the count compiled out, shows that it is not the count itself (above).
  (For comparison, counting the operations,
  `logs/2026-12-04_op-count-cost`, cost a scan about 1 ns per key for its
  two counts.)
- `writers get` in the one-codegen-unit build (+4.8 %, +3.5 % at 2 threads,
  +1.9 % at 4) is the same kind of read, through a transaction; it has one
  undisturbed run of `A1` to stand on, and in the release profile it is 1 %
  the other way.
- The sal_art_ref programs, which were not slowed, show nothing: inserts
  (the bytes allocated are counted there), gets, and all four lines of
  `get_cache`, the last of which pays for the estimate of hot and cold reads
  at every read.
- The rest has too few undisturbed runs to show a difference of a few
  percent, and shows none larger. The same source built the two ways (`A`
  against `A1`) differs by -5 to +9 % from figure to figure, best against
  best, which is the size of what the placement of code alone does here.

The third run is this measurement again with the machine held awake, and
agrees with it where these runs have something to stand on.

## The first version, and what it cost

`raw/first-version.txt`: seven rounds of `A B C D`, 14:59 to 15:14,
undisturbed (`A`'s spread is 1 to 5 % for most figures).
`tables/first-version-A-B.md` and the others.

`B` is the first version of the counters (not in the history). Against the
code as committed it carried the bytes read in the structure that carries
the operation counts (`Ops`), counted a read through the session's `Reader`
after the read, and entered either session through one closure. It was
slower than `A` in two places, and nowhere else by more than `A`'s spread:

| figure | A median | B median | A spread | B slower, median of rounds | best against best |
|---|---|---|---|---|---|
| readers `shared`, 1 thread | 11,591,634 | 10,842,460 | 1.9 % | +6.7 % | +5.4 % |
| readers `shared`, 2 threads | 11,410,247 | 10,689,472 | 2.7 % | +7.3 % | +7.5 % |
| readers `shared`, 4 threads | 11,251,345 | 10,565,633 | 2.7 % | +6.6 % | +7.3 % |
| readers `shared`, 8 threads | 11,154,945 | 10,479,152 | 6.7 % | +5.3 % | +6.0 % |
| scan `psitri::big::Cursor`, ns/key | 35.8 | 37.8 | 2.5 % | +6.6 % | +6.8 % |

`raw/ablation.txt` (five rounds of `A B E1 E2 E3`, 15:19 to 15:25,
undisturbed; `tables/ablation-*.md`) takes the additions out of `B` one at a
time: `E1` adds nothing to the counter (everything else stays), `E2` does not
count the key a cursor lands on, `E3` nor the value a cursor hands over from
its batch. With the add itself gone (`E1`), `readers shared` was still 3.3
to 4.4 % slower than `A`, and the scan 5 %: most of the cost was not the
counter but what carrying its argument did to the code around it:

- The larger `Ops` made every caller of the session's read larger, and with
  the release profile's 16 codegen units `Tree::get_range_with` was no longer
  inlined into the benchmark's loop (it is in `A`; in `B` it is a function
  of 2,292 bytes that the loop calls).
- Using the session's `Reader` again after the read kept a copy of it across
  the read.
- One closure entered through either of two sessions is a function with two
  callers, and was no longer inlined into them.

The committed code keeps `Ops` as it was, takes the bytes out of the read
through a counter the closure is handed, counts them through the session it
has entered anyway, and has a closure for each session.

## What telling hot from cold at every read would cost (C)

`C` is `B` with, at every object a read resolves, one word of the pinned map
tested for the object's segment and two adds (the read, its bytes) to hot or
to cold: the exact count, in place of the estimate from the sampled reads.
Against `B`, which differs from it in nothing else
(`tables/first-version-B-C.md`):

| figure | B median | C median | B spread | C slower, median of rounds | best against best |
|---|---|---|---|---|---|
| readers `shared`, 1 thread | 10,842,460 | 10,510,555 | 2.8 % | +3.3 % | +3.5 % |
| readers `shared`, 8 threads | 10,479,152 | 10,157,049 | 2.1 % | +2.8 % | +2.6 % |
| writers `get`, 1 thread | 10,730,731 | 10,250,349 | 2.2 % | +4.6 % | +4.7 % |
| writers `insert`, 1 thread | 1,882,707 | 1,797,839 | 2.9 % | +4.4 % | +4.5 % |
| writers `update`, 1 thread | 2,037,804 | 1,935,910 | 2.8 % | +5.6 % | +5.0 % |
| `sal_art_ref` inserts | 1,797,285 | 1,697,140 | 1.1 % | +5.9 % | +6.0 % |
| write `psitri::big::Transaction`, ns/key | 562.8 | 587.4 | 2.3 % | +4.7 % | +5.5 % |

(An insert reads every node on its way, so it pays as a read does.) This is
why hot and cold are estimated from the reads the cache samples.

## Bytes allocated, counted by the writer (D)

`B` left the bytes allocated to the sampler (the allocation positions in the
segments' footers; given up, see `rust/sal/src/session_io.rs`). `D` is `B`
with the add where the committed code has it for an allocation and for a
writer's copy (the committed code also counts at a compactor's copy and
inside a sync). Against `B` (`tables/first-version-B-D.md`), the figures
that allocate:

| figure | B median | D median | B spread | D slower, median of rounds | best against best |
|---|---|---|---|---|---|
| `sal_art_ref` inserts | 1,797,285 | 1,783,521 | 1.1 % | +1.1 % | +0.3 % |
| writers `insert`, 1 thread | 1,882,707 | 1,888,579 | 2.9 % | -0.5 % | -0.4 % |
| writers `update`, 1 thread | 2,037,804 | 2,021,484 | 2.8 % | +1.0 % | +2.1 % |
| write `psitri::big::Transaction`, ns/key | 562.8 | 563.0 | 2.3 % | +0.0 % | +1.5 % |

## Contention

Two processes of the system (`spindump`, about two cores, and
`mediaanalysisd`, about one) ran through the first four runs, the undisturbed
ones included, and are most of the load average given in the `rounds.txt`
part of each raw file. (They were not looked for during the fifth; its load
average was the same.)

The machine was unattended, its display off. Until 15:28 it stayed awake.
From 15:28 to 16:02, and again from 16:50, its power log shows it entering
maintenance sleep every 49 seconds, for 2 to 5 seconds each time; from 16:02
to 16:49 it was held awake, by a background task of the system's media
analysis among others. Both runs of the committed code fall in that last
stretch, and in both, whole programs ran 25 % to 6 times slower for minutes
on end, all variants alike, with the full speed returning in between (round
1 of the first run is undisturbed in all four variants). The programs that
go through `psitri::big` were hit much harder than the two that use
`sal_art_ref` directly. What it was that slowed them was not found.

The third run of the committed code (17:10 to 17:40) was started as
`caffeinate -i -s ./rounds.sh ...`: the system's own command that keeps the
machine from sleeping for as long as the command it is given runs, and
changes no setting. The power log has its last maintenance sleep at 17:08
and none during the run, and no program of any variant was slowed as in the
two runs before. That the sleeps (or what the machine does between them)
were what slowed those runs is what this suggests; it was not shown.

The fourth run (17:49 to 18:18) was started the same way. The power log has
no maintenance sleep during it; at 18:03:50, in its fifth round, a
notification lit the display for four seconds, which the log calls a wake
and a return to sleep of the display's state, not of the machine.

## Raw output

`raw/*.txt`: the standard output of every invocation, under a line `==
round-N/VARIANT-PROGRAM.txt` each, and the times and load averages of the
rounds under `== rounds.txt`. `rounds.sh` is what ran them; `pack.py` put
each run's directory of logs into its one file.
