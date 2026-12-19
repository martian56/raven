#!/usr/bin/env bash
# Build and time every benchmark in Raven, C, Go, Rust, and Python.
# RAVEN selects the compiler (default: raven on PATH). CC selects a 64-bit C
# compiler (default: clang). SKIP_PYTHON=1 skips Python. RUNS sets how many
# timed runs each program gets (default 3). MD=1 prints a Markdown table.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
out="${OUT:-$here/.build}"
raven="${RAVEN:-raven}"
cc="${CC:-clang}"
if [ -z "${CC:-}" ] && ! command -v clang >/dev/null 2>&1 && [ -x "/c/Program Files/LLVM/bin/clang.exe" ]; then
    cc="/c/Program Files/LLVM/bin/clang.exe"
fi
mkdir -p "$out"

ms() { local s e; s=$(date +%s%N); "$@" > /dev/null; e=$(date +%s%N); echo $(( (e - s) / 1000000 )); }
best() {
    [ -f "$1" ] || { echo "${MISSING:-failed}"; return; }
    local b=999999999 t
    for _ in $(seq "${RUNS:-3}"); do t=$(ms "$@"); [ "$t" -lt "$b" ] && b=$t; done
    echo "$b"
}

if [ "${MD:-0}" = 1 ]; then
    row() { printf "| %s | %s | %s | %s | %s | %s | %s |\n" "$@"; }
    row bench raven c go rust python raven-build
    echo "|---|---:|---:|---:|---:|---:|---:|"
else
    row() { printf "%-10s %10s %10s %10s %10s %10s %10s\n" "$@"; }
    row bench raven c go rust python raven-build
fi
for f in "$here"/raven/*.rv; do
    n=$(basename "$f" .rv)
    rm -f "$out/$n-rv.exe" "$out/$n-c.exe" "$out/$n-go.exe" "$out/$n-rs.exe"
    rb=$(ms "$raven" build "$f" -o "$out/$n-rv.exe")
    [ -f "$out/$n-rv.exe" ] || rb=failed
    if [ -f "$here/c/$n.c" ]; then
        "$cc" -O2 -o "$out/$n-c.exe" "$here/c/$n.c" -lm >/dev/null 2>&1 || "$cc" -O2 -o "$out/$n-c.exe" "$here/c/$n.c" >/dev/null 2>&1 || rm -f "$out/$n-c.exe"
    fi
    (cd "$here/go" && go build -o "$out/$n-go.exe" "$n.go")
    [ -f "$here/rust/$n.rs" ] && rustc -C opt-level=3 -o "$out/$n-rs.exe" "$here/rust/$n.rs" >/dev/null 2>&1
    r=$(best "$out/$n-rv.exe")
    c=$( [ -f "$here/c/$n.c" ] || MISSING=-; best "$out/$n-c.exe")
    g=$(best "$out/$n-go.exe")
    rs=$( [ -f "$here/rust/$n.rs" ] || MISSING=-; best "$out/$n-rs.exe")
    if [ "${SKIP_PYTHON:-0}" = 1 ]; then p=-; else p=$(ms python "$here/python/$n.py"); fi
    row "$n" "$r" "$c" "$g" "$rs" "$p" "$rb"
done
echo
echo "(times in ms, best of ${RUNS:-3}; python single run; raven-build is compile time)"
