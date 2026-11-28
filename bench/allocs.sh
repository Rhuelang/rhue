#!/usr/bin/env bash
# Heap allocations for every script in bench/, from valgrind's DHAT.
#
#   bench/allocs.sh [FILTER]
#
# counts.sh only counts instructions, and malloc doesn't cost many of those
# compared to what it does to the caches, so this is the other half. Same
# rules as counts.sh: the whole process, one run, Linux only.
set -euo pipefail

cd "$(dirname "$0")/.."
command -v valgrind >/dev/null || { echo "needs valgrind" >&2; exit 1; }
cargo build -q --release -p rhue --example bench
bin="${CARGO_TARGET_DIR:-target}/release/examples/bench"

printf '%-12s %12s %15s\n' script allocs bytes
for script in bench/*${1:-}*.rhue; do
  name=$(basename "$script" .rhue)
  # the line is "==pid== Total:     615,072 bytes in 3,952 blocks"
  total=$(valgrind --tool=dhat --dhat-out-file=/dev/null "$bin" --runs 1 "$name" 2>&1 >/dev/null | grep 'Total:')
  bytes=$(awk '{print $3}' <<<"$total" | tr -d ,)
  blocks=$(awk '{print $6}' <<<"$total" | tr -d ,)
  printf '%-12s %12s %15s\n' "$name" "$blocks" "$bytes"
done
