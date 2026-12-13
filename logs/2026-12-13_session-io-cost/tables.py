#!/usr/bin/env python3
"""The tables of README.md from the raw output in raw/*.txt.

  tables.py rounds BEFORE AFTER RAW
      Every figure: the median and the best of the rounds of each of the two
      variants, the spread of BEFORE, and how much slower AFTER is, as the
      median over the rounds of (round N against round N) and as best
      against best.

  tables.py undisturbed BEFORE AFTER BAND RAW...
      For runs taken while the machine's speed came and went. Every figure,
      over all rounds of all the files: each variant's best run, how many of
      its runs lie within BAND percent of that best, their median, and how
      much slower AFTER is: best against best, and median against median of
      those runs.

A raw file is the output of every run of one measurement, each under a line
`== round-N/VARIANT-PROGRAM.txt` (pack.py made them from rounds.sh's
directory of logs)."""
import re, sys, statistics as st

def read(paths, variants):
    """metric -> variant -> [(round, value)], whether higher is better, order"""
    data, higher, order = {}, {}, []
    def put(metric, variant, rnd, value, hi):
        if metric not in data:
            order.append(metric)
        data.setdefault(metric, {}).setdefault(variant, []).append((rnd, float(value)))
        higher[metric] = hi
    for n, path in enumerate(paths):
        variant = bench = rnd = None
        for line in open(path):
            m = re.match(r'== round-(\d+)/([^-]+)-(\w+)\.txt', line)
            if line.startswith('== '):
                variant = None
                if m and m.group(2) in variants:
                    rnd, variant, bench = (n, int(m.group(1))), m.group(2), m.group(3)
                continue
            if variant is None:
                continue
            if bench in ('readers', 'writers'):
                m = re.match(r'(\w+)\s+(\d+) thread\(s\):\s+(\d+) \S+ per thread,\s+(\d+) in all', line)
                if m:
                    put(f'{bench} {m.group(1)}, {m.group(2)} thr, ops/s per thread', variant, rnd, m.group(3), True)
            elif bench == 'scan':
                m = re.match(r'(\w+)\s+(\S+(?: over it)?)\s+([\d.]+) ns/key', line)
                if m:
                    put(f'scan: {m.group(1)} {m.group(2)}, ns/key', variant, rnd, m.group(3), False)
            elif bench == 'write':
                m = re.search(r'inserts in [\d.]+ s \((\d+)/s\), \d+ gets in [\d.]+ s \((\d+)/s\)', line)
                if m:
                    put('write: sal_art_ref inserts, ops/s', variant, rnd, m.group(1), True)
                    put('write: sal_art_ref gets in a transaction, ops/s', variant, rnd, m.group(2), True)
            elif bench == 'get_cache':
                m = re.match(r'best (.+): ([\d.]+) ns/op', line)
                if m:
                    put(f'get_cache: {m.group(1)}, ns/op', variant, rnd, m.group(2), False)
    return data, higher, order

def fmt(x):
    return f'{x:,.1f}' if x < 100000 else f'{x:,.0f}'

def slower(hi, before, after):
    return ((before / after) if hi else (after / before)) * 100 - 100

def rounds(before, after, raw):
    data, higher, order = read([raw], (before, after))
    print(f'| figure | {before} median | {after} median | {before} best | {after} best | {before} spread | slower, median of rounds | slower, best against best |')
    print('|---|---|---|---|---|---|---|---|')
    meds, bests = [], []
    for metric in order:
        a, b = dict(data[metric].get(before, [])), dict(data[metric].get(after, []))
        both = sorted(set(a) & set(b))
        if not both:
            continue
        hi = higher[metric]
        pick = max if hi else min
        av, bv = list(a.values()), list(b.values())
        costs = [slower(hi, a[r], b[r]) for r in both]
        best = slower(hi, pick(av), pick(bv))
        spread = (max(av) - min(av)) / st.median(av) * 100
        meds.append(st.median(costs)); bests.append(best)
        print(f'| {metric} | {fmt(st.median(av))} | {fmt(st.median(bv))} | {fmt(pick(av))} | {fmt(pick(bv))} | {spread:.1f}% | {st.median(costs):+.1f}% | {best:+.1f}% |')
    print()
    print(f'{len(meds)} figures. Median over the figures: {st.median(meds):+.2f}% (median of rounds), {st.median(bests):+.2f}% (best against best). '
          f'Largest: {max(meds):+.1f}% and {max(bests):+.1f}%; smallest: {min(meds):+.1f}% and {min(bests):+.1f}%.')

def undisturbed(before, after, band, raws):
    data, higher, order = read(raws, (before, after))
    print(f'| figure | {before} best | {after} best | {before}: runs near its best, their median | {after}: runs near its best, their median | slower, best against best | slower, median against median |')
    print('|---|---|---|---|---|---|---|')
    bests, meds = [], []
    for metric in order:
        a = [v for _, v in data[metric].get(before, [])]
        b = [v for _, v in data[metric].get(after, [])]
        if not a or not b:
            continue
        hi = higher[metric]
        def near(v):
            top = max(v) if hi else min(v)
            return top, [x for x in v if (x >= top * (1 - band / 100) if hi else x <= top * (1 + band / 100))]
        (ta, ka), (tb, kb) = near(a), near(b)
        best, med = slower(hi, ta, tb), slower(hi, st.median(ka), st.median(kb))
        bests.append(best); meds.append(med)
        print(f'| {metric} | {fmt(ta)} | {fmt(tb)} | {len(ka)} of {len(a)}, {fmt(st.median(ka))} | {len(kb)} of {len(b)}, {fmt(st.median(kb))} | {best:+.1f}% | {med:+.1f}% |')
    print()
    print(f'{len(bests)} figures. Over the figures, best against best: median {st.median(bests):+.2f}%, from {min(bests):+.1f}% to {max(bests):+.1f}%; '
          f'median against median of the runs near the best: median {st.median(meds):+.2f}%, from {min(meds):+.1f}% to {max(meds):+.1f}%.')

if __name__ == '__main__':
    if len(sys.argv) >= 5 and sys.argv[1] == 'rounds':
        rounds(sys.argv[2], sys.argv[3], sys.argv[4])
    elif len(sys.argv) >= 6 and sys.argv[1] == 'undisturbed':
        undisturbed(sys.argv[2], sys.argv[3], float(sys.argv[4]), sys.argv[5:])
    else:
        sys.exit(__doc__)
