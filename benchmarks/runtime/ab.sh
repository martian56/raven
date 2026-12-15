#!/usr/bin/env bash
# Runtime A/B: build every benchmark with two raven binaries and time both
# programs on the same machine, alternating runs so runner noise hits both.
#
#   ab.sh BASE_RAVEN NEW_RAVEN
#
# Prints a Markdown table. Each binary links the runtime library next to it.
#   RAVEN_AB_RUNS   timed runs per program (default 5, best kept)
set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BASE="$1"
NEW="$2"
RUNS="${RAVEN_AB_RUNS:-5}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

ms() {
    local s e
    s=$(date +%s%N)
    "$1" >/dev/null 2>&1 || { echo fail; return; }
    e=$(date +%s%N)
    echo $(((e - s) / 1000000))
}

echo "| Benchmark | main (ms) | PR (ms) | PR / main |"
echo "|-----------|----------:|--------:|----------:|"
for f in "$here"/raven/*.rv; do
    n=$(basename "$f" .rv)
    "$BASE" build "$f" -o "$work/$n-base" >/dev/null 2>&1 || { echo "| $n | build failed | | |"; continue; }
    "$NEW" build "$f" -o "$work/$n-new" >/dev/null 2>&1 || { echo "| $n | | build failed | |"; continue; }
    bb=999999999
    bn=999999999
    for ((i = 0; i < RUNS; i++)); do
        if ((i % 2 == 0)); then
            tb=$(ms "$work/$n-base"); tn=$(ms "$work/$n-new")
        else
            tn=$(ms "$work/$n-new"); tb=$(ms "$work/$n-base")
        fi
        [[ "$tb" == fail || "$tn" == fail ]] && { bb=fail; break; }
        ((tb < bb)) && bb=$tb
        ((tn < bn)) && bn=$tn
    done
    if [[ "$bb" == fail ]]; then
        echo "| $n | run failed | | |"
        continue
    fi
    ratio=$(awk -v n="$bn" -v b="$bb" 'BEGIN { printf "%.2f", (b > 0 ? n / b : 1) }')
    # Multi-threaded benchmarks swing more between runs on a shared runner.
    band=0.10
    [[ "$n" == channels || "$n" == locks ]] && band=0.25
    mark=""
    awk -v r="$ratio" -v b="$band" 'BEGIN { exit !(r >= 1 + b) }' && mark=" slower"
    awk -v r="$ratio" -v b="$band" 'BEGIN { exit !(r <= 1 - b) }' && mark=" faster"
    echo "| $n | $bb | $bn | ${ratio}${mark} |"
done
