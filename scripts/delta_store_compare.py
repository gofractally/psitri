#!/usr/bin/env python3
"""Rust DeltaStore against C++ delta_store: run both benches, keep the raw
output, and print the comparison tables (gofractally/psitri issue 60).

  python3 scripts/delta_store_compare.py run --out logs/<dir> \
      --rust rust/target/release/examples/bench_delta_store \
      --cpp  <build>/bin/delta-store-bench [--passes 3]
  python3 scripts/delta_store_compare.py report logs/<dir>

`run` executes the two binaries one after the other, never at once, for every
configuration, `--passes` times over, each started only once the 1-minute load average is
under `--max-load` (waiting at most `--wait-minutes` in total, then running
anyway); every invocation's stdout and stderr go
to their own file and are never overwritten. `report` takes the median (or, with
`--stat min`, the minimum) over every repetition of every pass.
"""
import argparse
import datetime
import json
import pathlib
import platform
import statistics
import subprocess
import sys
import time

CONFIGS = [(16, 32), (48, 32), (128, 32), (48, 256)]
SIZES = [100, 10_000, 1_000_000]
# In-process repetitions; the million-entry runs are split in two invocations
# so that a failure of the save-every-16 groups cannot lose the others.
REPS = {100: 5, 10_000: 5, 1_000_000: 5}
GROUPS = {100: ["ABCDEFHI"], 10_000: ["ABCDEFHI"], 1_000_000: ["ABCDEF", "HI"]}


def sh(cmd):
    try:
        return subprocess.run(cmd, capture_output=True, text=True, check=False).stdout.strip()
    except OSError as e:
        return f"unavailable: {e}"


def load1():
    try:
        return float(sh(["sysctl", "-n", "vm.loadavg"]).strip("{} ").split()[0])
    except (ValueError, IndexError):
        return -1.0


def run(args):
    # Seconds still allowed for waiting on a calm machine, over the whole run.
    budget = [args.wait_minutes * 60.0]

    def wait_for_calm():
        waited = 0.0
        while load1() >= args.max_load and budget[0] > 0:
            time.sleep(10)
            budget[0] -= 10
            waited += 10
        return waited

    out = pathlib.Path(args.out)
    out.mkdir(parents=True, exist_ok=False)
    meta = {
        "started": datetime.datetime.now().astimezone().isoformat(timespec="seconds"),
        "source_revision": sh(["git", "rev-parse", "HEAD"]),
        "source_dirty": bool(sh(["git", "status", "--porcelain", "--untracked-files=no"])),
        "arch": platform.machine(),
        "cpu": sh(["sysctl", "-n", "machdep.cpu.brand_string"]),
        "cores": sh(["sysctl", "-n", "hw.ncpu"]),
        "memory_bytes": sh(["sysctl", "-n", "hw.memsize"]),
        "os": platform.platform(),
        "load_average_at_start": sh(["sysctl", "-n", "vm.loadavg"]),
        "cxx": sh(["c++", "--version"]),
        "rustc": sh(["rustc", "--version"]),
        "cargo": sh(["cargo", "--version"]),
        "build_cpp": args.build_cpp,
        "build_rust": args.build_rust,
        "durability": "none: in-memory structure, nothing is written to disk",
        "threads": 1,
        "passes": args.passes,
        "max_load_to_start": args.max_load,
        "wait_budget_minutes": args.wait_minutes,
        "configs": CONFIGS,
        "sizes": SIZES,
        "reps_in_process": {str(k): v for k, v in REPS.items()},
        "notes": args.notes,
        "invocations": [],
    }
    bins = {"rust": args.rust, "cpp": args.cpp}
    for p in range(args.passes):
        for n in SIZES:
            for kl, vl in CONFIGS:
                for groups in GROUPS[n]:
                    for lang in ("rust", "cpp"):
                        name = f"pass{p}_{lang}_k{kl}_v{vl}_n{n}_{groups}"
                        cmd = [bins[lang], str(kl), str(vl), str(n), str(REPS[n]), groups]
                        waited = wait_for_calm()
                        before = load1()
                        t = time.time()
                        r = subprocess.run(cmd, capture_output=True, text=True, check=False)
                        (out / f"{name}.stdout").write_text(r.stdout)
                        (out / f"{name}.stderr").write_text(r.stderr)
                        meta["invocations"].append(
                            {
                                "file": f"{name}.stdout",
                                "args": cmd[1:],
                                "language": lang,
                                "exit": r.returncode,
                                "seconds": round(time.time() - t, 2),
                                "waited_for_calm_seconds": waited,
                                "load_1min_before": before,
                                "load_average_after": sh(["sysctl", "-n", "vm.loadavg"]),
                            }
                        )
                        print(name, "exit", r.returncode, f"{time.time() - t:.1f}s", "load", before, flush=True)
                        (out / "metadata.json").write_text(json.dumps(meta, indent=2) + "\n")
    meta["finished"] = datetime.datetime.now().astimezone().isoformat(timespec="seconds")
    (out / "metadata.json").write_text(json.dumps(meta, indent=2) + "\n")


OPS = [
    ("put_new_random", "put new, random order"),
    ("put_new_ascending", "put new, ascending order"),
    ("replace", "replace (put existing)"),
    ("erase_existing", "erase existing (tombstone over value)"),
    ("erase_absent", "erase absent (new tombstone)"),
    ("find_hit", "find hit"),
    ("find_miss", "find miss"),
    ("at_or_after_absent", "at_or_after, key absent"),
    ("at_or_after_present", "at_or_after, key present"),
    ("walk_forward", "forward walk, per entry"),
    ("walk_reverse", "reverse walk, per entry"),
    ("clear_per_entry", "clear, per entry"),
    ("freeze", "freeze(), per call"),
    ("save", "save(), per call"),
]
VIEW_OPS = [
    ("view_put_new_random", "put new, random order"),
    ("view_replace", "replace"),
    ("view_erase_existing", "erase existing"),
    ("save16_put_new_random", "put new, save() every 16"),
    ("save16_replace", "replace, save() every 16"),
]
MEM = [
    "bytes_after_fill",
    "heap_live_after_fill",
    "bytes_held_after_fill",
    "bytes_after_ascending_fill",
    "bytes_after_fill_replace",
    "heap_live_after_fill_replace",
    "bytes_after_fill_replace_erase_erase",
    "view_put_new_bytes_added",
    "view_replace_bytes_added",
    "view_erase_bytes_added",
    "save16_put_new_bytes_added",
    "save16_replace_bytes_added",
]


def load(d):
    ns, allocs, abytes, checks, mem, inputs = {}, {}, {}, {}, {}, {}
    for f in sorted(pathlib.Path(d).glob("*.stdout")):
        for line in f.read_text().splitlines():
            c = line.split(",")
            if c[0] == "R":
                key = (c[1], int(c[2]), int(c[3]), int(c[4]), c[5])
                ns.setdefault(key, []).append(float(c[7]))
                if c[9]:
                    allocs.setdefault(key, []).append(float(c[9]))
                    abytes.setdefault(key, []).append(float(c[10]))
                checks.setdefault(key[1:], {}).setdefault(c[1], set()).add(c[11])
            elif c[0] == "M":
                mem.setdefault((c[1], int(c[2]), int(c[3]), int(c[4]), c[5]), []).append(int(c[7]))
            elif c[0] == "I":
                inputs.setdefault((int(c[2]), int(c[3]), int(c[4])), {}).setdefault(c[1], set()).add(c[6])
    return ns, allocs, abytes, checks, mem, inputs


def fmt(x):
    if x is None:
        return "-"
    return f"{x:.2f}" if x < 10 else f"{x:.1f}" if x < 100 else f"{x:.0f}"


def report(args):
    ns, allocs, abytes, checks, mem, inputs = load(args.dir)
    stat = statistics.median if args.stat == "median" else min
    med = lambda d, k: stat(d[k]) if k in d else None
    meta = json.loads((pathlib.Path(args.dir) / "metadata.json").read_text())
    loads = {}
    for i in meta["invocations"]:
        a = i["args"]
        loads.setdefault((int(a[0]), int(a[1])), []).append(i.get("load_1min_before", -1.0))
    print("statistic:", args.stat)
    bad = [k for k, v in inputs.items() if len(v.get("rust", set()) | v.get("cpp", set())) != 1]
    print("inputs identical in both languages:", "yes" if not bad else f"NO {bad}")
    bad = [k for k, v in checks.items() if len(v) == 2 and (len(v["rust"] | v["cpp"]) != 1)]
    print("check sums identical in both languages:", "yes" if not bad else f"NO {bad}")
    missing = sorted({k[1:] for k in ns if k[0] == "rust"} - {k[1:] for k in ns if k[0] == "cpp"})
    print("measured in Rust but not in C++:", missing or "nothing")
    samples = sorted({len(v) for v in ns.values()})
    print("samples per cell:", samples)
    for kl, vl in CONFIGS:
        for title, ops in (("no view or mark ever taken", OPS), ("a view or mark outstanding during the writes", VIEW_OPS)):
            ld = [x for x in loads.get((kl, vl), []) if x >= 0]
            print(f"\n### {kl}-byte keys, {vl}-byte values: {title} (ns per operation, {args.stat})\n")
            if ld:
                print(f"1-minute load average when each invocation started: {min(ld):.1f} to {max(ld):.1f}\n")
            print("| operation | " + " | ".join(f"{n:,}: Rust | C++ | ratio" for n in SIZES) + " |")
            print("|---|" + "---:|" * (3 * len(SIZES)))
            for op, label in ops:
                row = [label]
                for n in SIZES:
                    r, c = med(ns, ("rust", kl, vl, n, op)), med(ns, ("cpp", kl, vl, n, op))
                    row += [fmt(r), fmt(c), f"{r / c:.1f}x" if r and c else "-"]
                print("| " + " | ".join(row) + " |")
        print(f"\n### {kl}-byte keys, {vl}-byte values: Rust allocations per operation (count / bytes requested)\n")
        print("| operation | " + " | ".join(f"{n:,}" for n in SIZES) + " |")
        print("|---|" + "---:|" * len(SIZES))
        for op, label in OPS + [(o, "with view: " + l) for o, l in VIEW_OPS]:
            row = [label]
            for n in SIZES:
                a, b = med(allocs, ("rust", kl, vl, n, op)), med(abytes, ("rust", kl, vl, n, op))
                row.append("-" if a is None else f"{a:.2f} / {b:.0f}")
            print("| " + " | ".join(row) + " |")
        print(f"\n### {kl}-byte keys, {vl}-byte values: memory, bytes per entry\n")
        print("| figure | " + " | ".join(f"{n:,}: Rust | C++" for n in SIZES) + " |")
        print("|---|" + "---:|" * (2 * len(SIZES)))
        for what in MEM:
            row = [what]
            for n in SIZES:
                for lang in ("rust", "cpp"):
                    v = med(mem, (lang, kl, vl, n, what))
                    row.append("-" if v is None else f"{v / n:.0f}")
            print("| " + " | ".join(row) + " |")


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("--out", required=True)
    r.add_argument("--rust", required=True)
    r.add_argument("--cpp", required=True)
    r.add_argument("--passes", type=int, default=1)
    r.add_argument("--max-load", type=float, default=8.0)
    r.add_argument("--wait-minutes", type=float, default=40.0)
    r.add_argument("--build-cpp", default="")
    r.add_argument("--build-rust", default="")
    r.add_argument("--notes", default="")
    r.set_defaults(fn=run)
    p = sub.add_parser("report")
    p.add_argument("dir")
    p.add_argument("--stat", choices=["median", "min"], default="median")
    p.set_defaults(fn=report)
    args = ap.parse_args()
    args.fn(args)


if __name__ == "__main__":
    sys.exit(main())
