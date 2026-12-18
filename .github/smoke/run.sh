#!/usr/bin/env bash
# Builds and runs every program in this directory with the raven on PATH and
# compares its output with the matching .out file. Used by the release smoke
# jobs against each installed package, so RAVEN_RUNTIME_LIB must not be set:
# the compiler has to find its runtime library the way a real install does.
set -euo pipefail

if [ -n "${RAVEN_RUNTIME_LIB:-}" ]; then
  echo "RAVEN_RUNTIME_LIB is set; unset it so the install's own lookup is tested" >&2
  exit 1
fi

here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

raven --version
fail=0
for src in "$here"/*.rv; do
  name="$(basename "$src" .rv)"
  exe="$work/$name"
  case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*) exe="$exe.exe" ;;
  esac
  if ! raven build "$src" -o "$exe"; then
    echo "FAIL $name: build failed"
    fail=1
    continue
  fi
  actual="$("$exe" | tr -d '\r')"
  expected="$(tr -d '\r' < "$here/$name.out")"
  if [ "$actual" = "$expected" ]; then
    echo "ok   $name"
  else
    echo "FAIL $name"
    echo "  expected: $(printf '%s' "$expected" | tr '\n' '|')"
    echo "  actual:   $(printf '%s' "$actual" | tr '\n' '|')"
    fail=1
  fi
done

# The REPL loads the runtime as a shared library from the install.
repl="$(printf 'let x = 20\nx + 1\n' | RAVEN_FORCE_REPL=1 raven | tr -d '\r')"
if [ "$repl" = "21" ]; then
  echo "ok   repl"
else
  echo "FAIL repl: got '$repl'"
  fail=1
fi
exit "$fail"
