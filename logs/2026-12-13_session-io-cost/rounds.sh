#!/bin/bash
# rounds.sh LOGDIR ROUNDS SECONDS VARIANT...
# Runs the five benchmark programs of every variant in turn, ROUNDS times, the
# order of the variants rotated each round. Raw output: LOGDIR/round-N/V-bench.txt
# The programs of a variant are in bin/VARIANT/ beside this script: copies of
# target/release/examples/bench_{readers,writers,scan,write,get_cache} of its build.
set -uo pipefail
B=$(cd "$(dirname "$0")" && pwd)
cd "$B"
L=$1; ROUNDS=$2; SEC=$3; shift 3
variants=("$@"); n=${#variants[@]}
mkdir -p run "$L"
for round in $(seq 1 "$ROUNDS"); do
  out=$L/round-$round; mkdir -p "$out"
  echo "round $round $(date '+%H:%M:%S') load $(sysctl -n vm.loadavg)" | tee -a "$L/rounds.txt"
  for k in $(seq 0 $((n-1))); do
    v=${variants[$(( (k + round) % n ))]}
    bin/$v/bench_readers run/$v-readers "$SEC" > "$out/$v-readers.txt" 2>&1
    bin/$v/bench_writers run/$v-writers "$SEC" > "$out/$v-writers.txt" 2>&1
    bin/$v/bench_scan run/$v-scan 1000000 > "$out/$v-scan.txt" 2>&1
    rm -rf run/$v-w
    bin/$v/bench_write run/$v-w 1000000 > "$out/$v-write.txt" 2>&1
    bin/$v/bench_get_cache run/$v-w/db 2000000 > "$out/$v-get_cache.txt" 2>&1
    rm -rf run/$v-w run/$v-readers run/$v-writers run/$v-scan
  done
done
echo "done $(date '+%H:%M:%S') load $(sysctl -n vm.loadavg)" | tee -a "$L/rounds.txt"
