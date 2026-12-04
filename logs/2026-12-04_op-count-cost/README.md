# What counting the Large Engine's operations costs (2026-12-04)

For gofractally/psibase#2396: the public operations of the Large Engine now add
one to their kind in the session's own row of `session_ops.bin` (a load and a
store on a cache line no other session writes). This is the measurement of
that, before and after, in both implementations.

A smoke measurement on a developer machine that was in use (load average
about 6 of 18 cores throughout): the spread between runs of the same binary
is larger than most of the differences. Not release evidence.

## Conditions

- Apple M5 Max, 18 cores, 128 GiB, macOS 26.3.1, APFS, the system temporary
  directory. One thread. `sync_mode` none.
- before: psitri 7259faf8. after: the `health-stats` branch at the commit that
  adds this directory's parent change (C++ counting as committed in 3c52146,
  Rust counting as in the commit that adds this file).
- ucc 2c124eb with one uncommitted local change to
  `include/ucc/hierarchical_bitmap.hpp` (the co-development checkout CMake
  picks up; the same for before and after). psio 7e1d35b.
- C++: Apple clang 17.0.0, `-O3 -DNDEBUG` (CMake Release, Ninja).
  Rust: rustc 1.100.0, `--release`.

## C++

`benchmarks/op_count_cost_bench.cpp` (in this change; the "before" binary is
the same source built at 7259faf8):

    op-count-cost-bench 1000000 3 <dir>

1,000,000 8-byte keys with 16-byte values through `psitri::big_engine`:
insert (1,000 upserts to a commit), update (the same again), 4,000,000 random
`cursor.get`, 8 scans with `cursor.next`, 1,000,000 `lower_bound`. Six
invocations of each binary, alternating, three repetitions each: 18 rates per
phase and binary.

| phase | before, median | after, median | before, best | after, best |
|---|---|---|---|---|
| insert, ops/s | 1,292,000 | 1,283,000 | 1,357,000 | 1,352,000 |
| update | 1,002,000 | 1,008,000 | 1,037,000 | 1,031,000 |
| get | 3,129,000 | 3,216,000 | 3,484,000 | 3,364,000 |
| next | 45,781,000 | 45,641,000 | 48,272,000 | 48,486,000 |
| lower_bound | 4,309,000 | 4,236,000 | 4,649,000 | 4,663,000 |

No phase differs by more than the runs of one binary differ among
themselves (the signs go both ways).

## Rust

`rust/psitri/examples/bench_scan.rs` (unchanged by this work):

    bench_scan <dir> 1000000

Five invocations of each build, alternating. ns per key:

| line | before, median | after, median | before, best | after, best |
|---|---|---|---|---|
| write psitri::big::Transaction | 744.6 | 758.4 | 720.1 | 721.8 |
| scan psitri::big::Cursor (next + get_value per key) | 36.0 | 37.1 | 35.7 | 36.8 |
| scan MergedCursor over it | 44.3 | 41.8 | 42.2 | 41.3 |
| get psitri::big::Tree | 539.8 | 539.1 | 515.0 | 512.7 |
| scan sal_art_ref::Cursor (not counted) | 23.9 | 23.6 | 23.2 | 23.3 |
| get sal_art_ref::Tree (not counted) | 527.7 | 523.1 | 508.6 | 512.3 |

The scan through `psitri::big::Cursor` is about 1 ns per key slower (3%), in
the median and in the best run alike: two operations are counted per key
(`next` and `get_value`), each an increment in the cursor that is written to
the session's row when the cursor next enters its session. The other lines do
not differ by more than their spread.

## Raw output

`raw/cpp-{before,after}-N.txt`, `raw/rust-scan-{base,fix}-N.txt`: standard
output of each invocation, in the order they were run (before 1, after 1,
before 2, ...).
