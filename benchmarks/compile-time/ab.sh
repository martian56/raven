#!/usr/bin/env bash
# Compile-time gate: compare two raven binaries on the same machine.
#
#   ab.sh BASE_RAVEN NEW_RAVEN
#
# Every case is compiled by both binaries and scored on the compiler's own
# work, with the external linker left out:
#
#   instructions  instructions the compiler process retires, counted by
#                 valgrind (the linker runs as a child and is not traced).
#                 Stable to well under 1% across runners. Default when
#                 valgrind is installed.
#   time          the sum of the RAVEN_TIMINGS phases before `link`, with
#                 the two binaries run in alternating pairs so runner noise
#                 hits both alike.
#
# The gate fails when NEW/BASE for any case exceeds the allowance, or when
# NEW's cost on the 124 module corpus is more than about twice its cost on
# the 62 module one (growth faster than linear).
#
#   RAVEN_AB_METRIC      instructions or time
#   RAVEN_AB_PAIRS       runs per binary and case (default 1 for
#                        instructions, 7 for time; the median is kept)
#   RAVEN_AB_MAX_RATIO   allowed NEW/BASE (default 1.03 for instructions,
#                        1.10 for time)
#   RAVEN_AB_MAX_GROWTH  allowed cost(124 modules) / cost(62 modules)
#                        (default 2.3)
#   PYTHON               python interpreter for the case generator
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BASE="$1"
NEW="$2"
if [[ -z "${RAVEN_AB_METRIC:-}" ]]; then
    if command -v valgrind >/dev/null; then RAVEN_AB_METRIC=instructions; else RAVEN_AB_METRIC=time; fi
fi
METRIC="$RAVEN_AB_METRIC"
if [[ "$METRIC" == instructions ]]; then
    PAIRS="${RAVEN_AB_PAIRS:-1}"
    MAX_RATIO="${RAVEN_AB_MAX_RATIO:-1.03}"
    UNIT="Minstr"
else
    PAIRS="${RAVEN_AB_PAIRS:-7}"
    MAX_RATIO="${RAVEN_AB_MAX_RATIO:-1.10}"
    UNIT="ms"
fi
MAX_GROWTH="${RAVEN_AB_MAX_GROWTH:-2.3}"
PY="${PYTHON:-python3}"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

echo "ab: metric $METRIC, $PAIRS run(s) per binary and case"
RAVEN="$NEW" RAVEN_CORPUS_DIR="$WORK/corpus124" bash "$SCRIPT_DIR/generate.sh" 124 >/dev/null
"$PY" "$SCRIPT_DIR/gen_cases.py" diamond 10 "$WORK/diamond"
"$PY" "$SCRIPT_DIR/gen_cases.py" samename 300 "$WORK/samename"
"$PY" "$SCRIPT_DIR/gen_cases.py" strmatch 3000 "$WORK/strmatch"

NAMES=(corpus62 corpus124 diamond samename strmatch)
declare -A ENTRY=(
    [corpus62]="$SCRIPT_DIR/corpus/main.rv"
    [corpus124]="$WORK/corpus124/main.rv"
    [diamond]="$WORK/diamond/main.rv"
    [samename]="$WORK/samename/main.rv"
    [strmatch]="$WORK/strmatch/main.rv"
)

# The compiler's cost for one build of `entry`.
measure() {
    local bin="$1" entry="$2"
    if [[ "$METRIC" == instructions ]]; then
        valgrind --tool=cachegrind --cache-sim=no --cachegrind-out-file=/dev/null \
            "$bin" build "$entry" -o "$WORK/out" 2>&1 >/dev/null |
            awk '/I *refs:/ { gsub(",", "", $NF); printf "%.3f\n", $NF / 1e6 }'
    else
        RAVEN_TIMINGS=1 "$bin" build "$entry" -o "$WORK/out" 2>&1 >/dev/null |
            awk '/^ *[a-z+ ]+: *[0-9.]+ ms$/ {
                     sub(/^ */, ""); split($0, a, ":")
                     if (a[1] != "link") { sub(/ ms$/, "", a[2]); s += a[2] }
                 }
                 END { printf "%.1f\n", s }'
    fi
}

median() {
    printf '%s\n' "$@" | sort -g |
        awk '{ a[NR] = $1 } END { print (NR % 2 ? a[(NR + 1) / 2] : (a[NR / 2] + a[NR / 2 + 1]) / 2) }'
}

status=0
declare -A NEW_COST
for name in "${NAMES[@]}"; do
    entry="${ENTRY[$name]}"
    for bin in "$BASE" "$NEW"; do
        if ! "$bin" build "$entry" -o "$WORK/out" >/dev/null; then
            echo "ab: $name failed to compile with $bin" >&2
            exit 1
        fi
    done
    bases=()
    news=()
    for ((p = 0; p < PAIRS; p++)); do
        if ((p % 2 == 0)); then
            b="$(measure "$BASE" "$entry")"
            n="$(measure "$NEW" "$entry")"
        else
            n="$(measure "$NEW" "$entry")"
            b="$(measure "$BASE" "$entry")"
        fi
        bases+=("$b")
        news+=("$n")
    done
    mb="$(median "${bases[@]}")"
    mn="$(median "${news[@]}")"
    ratio="$(awk -v n="$mn" -v b="$mb" 'BEGIN { printf "%.3f", (b > 0 ? n / b : 1) }')"
    NEW_COST[$name]="$mn"
    printf 'ab: %-10s base %10.1f %s  new %10.1f %s  new/base %s\n' "$name" "$mb" "$UNIT" "$mn" "$UNIT" "$ratio"
    if awk -v r="$ratio" -v m="$MAX_RATIO" 'BEGIN { exit !(r > m) }'; then
        echo "ab: FAIL $name costs ${ratio}x the base compiler (allowed ${MAX_RATIO})" >&2
        status=1
    fi
done

growth="$(awk -v a="${NEW_COST[corpus124]}" -v b="${NEW_COST[corpus62]}" 'BEGIN { printf "%.3f", a / b }')"
echo "ab: corpus growth from 62 to 124 modules: ${growth}x (allowed ${MAX_GROWTH})"
if awk -v g="$growth" -v m="$MAX_GROWTH" 'BEGIN { exit !(g > m) }'; then
    echo "ab: FAIL compile cost grows faster than linearly with corpus size" >&2
    status=1
fi
exit "$status"
