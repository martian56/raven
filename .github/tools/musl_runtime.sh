#!/usr/bin/env bash
# Build the runtime for x86_64-unknown-linux-musl and write it to OUT with
# Rust's self-contained libunwind merged in. The Rust staticlib leaves the
# unwinder out, and the libgcc_eh that `musl-gcc -static` would pull instead
# is built for glibc.
#
#   musl_runtime.sh PROFILE OUT     (PROFILE is debug or release)
set -euo pipefail
profile="$1"
out="$(realpath -m "$2")"
flag=()
if [[ "$profile" == release ]]; then flag=(--release); fi
target=x86_64-unknown-linux-musl
CC_x86_64_unknown_linux_musl=musl-gcc \
    cargo build "${flag[@]}" --locked --target "$target" -p raven-runtime
cp "target/$target/$profile/libraven_runtime.a" "$out"
unwind="$(rustc --print sysroot)/lib/rustlib/$target/lib/self-contained/libunwind.a"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
(cd "$work" && ar x "$unwind" && ar rs "$out" ./*.o)
