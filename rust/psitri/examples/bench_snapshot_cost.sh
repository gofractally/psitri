#!/bin/sh
# The matrix of bench_snapshot_cost.rs: one process per configuration.
#   bench_snapshot_cost.sh <binary> <scratch dir> <keys> <rounds> <out file>
# Rounds are interleaved (every configuration once, then all again), so a
# change of the machine's load falls on all of them. `uptime` is written
# before every run. The last pass (once) has no compactor: its
# freed_bytes_per_block is the figure to read; its times are not.
set -eu
BIN=$1; DIR=$2; KEYS=$3; ROUNDS=$4; OUT=$5
run() {
    echo "# $(uptime)" >>"$OUT"
    "$BIN" "$DIR/store-$KEYS" --keys "$KEYS" "$@" >>"$OUT"
}
matrix() {
    for txs in 100 1000; do
        if [ "$txs" = 100 ]; then blocks=1000; else blocks=300; fi
        for workload in hot cold; do
            for s in 0 1 8; do
                run --txs $txs --blocks $blocks --workload $workload --mode direct --snapshots $s "$@"
            done
            for s in 1 8; do
                run --txs $txs --blocks $blocks --workload $workload --mode fold --snapshots $s "$@"
            done
        done
    done
}
variants() {
    for txs in 100 1000; do
        if [ "$txs" = 100 ]; then blocks=1000; else blocks=300; fi
        for workload in hot cold; do
            run --txs $txs --blocks $blocks --workload $workload --mode direct --snapshots 8 --retain 2
            for s in 1 8; do
                run --txs $txs --blocks $blocks --workload $workload --mode direct --snapshots $s --publish
            done
        done
    done
}
i=0
while [ $i -lt "$ROUNDS" ]; do
    echo "# round $i" >>"$OUT"
    matrix
    variants
    i=$((i + 1))
done
echo "# no compactor (bytes)" >>"$OUT"
matrix --no-compactor
echo "# done $(uptime)" >>"$OUT"
