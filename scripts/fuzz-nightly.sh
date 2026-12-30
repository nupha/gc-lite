#!/usr/bin/env bash
# Nightly short-batch fuzz for the gc-lite core (#546).
#
# Target: gc_graph — build-graph / cut-graph / mark / sweep sequences over
# GcHeap (deterministic op stream; see fuzz/README.md).
#
# Usage: scripts/fuzz-nightly.sh [seconds]   (default 600)
# Env:
#   FUZZ_ASAN=1      build with AddressSanitizer
#   FUZZ_OFFLINE=1   pass --offline to cargo
#
# The build always uses the nightly toolchain with libFuzzer's coverage
# instrumentation (sancov-module, inline 8-bit counters) — plain `cargo build`
# produces a binary with no coverage feedback.
set -euo pipefail
cd "$(dirname "$0")/.."

secs="${1:-600}"
offline=()
[ "${FUZZ_OFFLINE:-0}" = 1 ] && offline=(--offline)

host=$(rustup run nightly rustc -vV | sed -n 's/^host: //p')

flags="-Cpasses=sancov-module -Cllvm-args=-sanitizer-coverage-level=3 \
 -Cllvm-args=-sanitizer-coverage-trace-compares \
 -Cllvm-args=-sanitizer-coverage-inline-8bit-counters \
 -Cllvm-args=-sanitizer-coverage-pc-table \
 -Cllvm-args=-sanitizer-coverage-prune-blocks=0 \
 -Cdebug-assertions -Coverflow-checks"

if [ "${FUZZ_ASAN:-0}" = 1 ]; then
    flags="$flags -Zsanitizer=address -C llvm-args=-asan-globals=0"
    export ASAN_OPTIONS="${ASAN_OPTIONS:-detect_leaks=0}"
fi

if [ "$(uname -s)" = "Darwin" ]; then
    flags="$flags -C link-arg=-Wl,-undefined,dynamic_lookup"
fi

RUSTFLAGS="$flags" rustup run nightly cargo build --release \
    --manifest-path fuzz/Cargo.toml --target "$host" "${offline[@]}"
bin_dir="fuzz/target/$host/release"

mkdir -p fuzz/artifacts
echo "== fuzz gc_graph (${secs}s)"
"$bin_dir/gc_graph" -max_total_time="$secs" -max_len=512 \
    -artifact_prefix=fuzz/artifacts/ fuzz/corpus/gc_graph
