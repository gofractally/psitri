#!/usr/bin/env python3
"""pack.py LOGDIR OUT: the raw output of every run of a measurement
(LOGDIR/round-N/VARIANT-PROGRAM.txt and LOGDIR/rounds.txt) in one text file,
each under a line `== round-N/VARIANT-PROGRAM.txt`, in the order of the rounds."""
import sys, glob, os, re
logs, out = sys.argv[1], sys.argv[2]
paths = glob.glob(os.path.join(logs, 'round-*', '*.txt'))
paths.sort(key=lambda p: (int(re.search(r'round-(\d+)', p).group(1)), os.path.basename(p)))
with open(out, 'w') as o:
    o.write('== rounds.txt\n' + open(os.path.join(logs, 'rounds.txt')).read())
    for p in paths:
        o.write('== ' + os.path.relpath(p, logs) + '\n')
        text = open(p).read()
        o.write(text if text.endswith('\n') or not text else text + '\n')
