#!/usr/bin/env bash
# A/B rounds of the block sync benchmark (docs/benchmarks/sync-bench.md):
# runs each binary once per round, alternating, on the same inputs, and
# prints one line per run plus the mean per binary.
#
# Usage:
#   scripts/sync-bench/ab.sh <window-dir> <rounds> <out-dir> <name>=<sync_bench binary>... \
#     [-- sync_bench options]
#
# <window-dir> is the output of prepare.sh (base/ and source/). Options
# after `--` go to every run (default: --blocks 2000). Every run must end
# with app_hash_mismatches 0, and all runs must print the same
# responses_digest; the script fails otherwise.
set -euo pipefail

WIN=${1:?usage: $0 <window-dir> <rounds> <out-dir> name=binary... [-- options]}
ROUNDS=${2:?rounds}
OUT=${3:?out-dir}
shift 3
names=() bins=()
while [[ $# -gt 0 && $1 != -- ]]; do
  names+=("${1%%=*}") bins+=("${1#*=}")
  shift
done
[[ ${1:-} == -- ]] && shift
opts=("$@")
[[ ${#opts[@]} -gt 0 ]] || opts=(--blocks 2000)
[[ ${#names[@]} -gt 0 ]] || { echo "give at least one name=binary" >&2; exit 2; }
# Aggregates every *.txt in OUT, so it must not hold earlier runs.
if [[ -e $OUT ]] && [[ -n $(ls -A "$OUT") ]]; then
  echo "$OUT is not empty: give a new output directory" >&2
  exit 2
fi
mkdir -p "$OUT"
ulimit -n 65536 2>/dev/null || true

field() { sed -n "s/^$1: //p" "$2" | head -n 1; }
for ((r = 1; r <= ROUNDS; r++)); do
  for i in "${!names[@]}"; do
    out=$OUT/${names[$i]}-$r.txt
    sync
    echo 3 >/proc/sys/vm/drop_caches 2>/dev/null || true
    "${bins[$i]}" --home "$WIN/base" --source-home "$WIN/source" "${opts[@]}" >"$out" 2>"$out.err" ||
      { echo "run $out failed:" >&2; tail -n 5 "$out.err" >&2; exit 1; }
    [[ $(field app_hash_mismatches "$out") == 0 ]] || { echo "$out: app hash mismatch" >&2; exit 1; }
    printf '%-12s round %d  ms/block %7s  digest %s\n' "${names[$i]}" "$r" \
      "$(field ms_per_block "$out")" "$(field responses_digest "$out" | cut -c1-16)"
  done
done
digests=$(for f in "$OUT"/*.txt; do field responses_digest "$f"; done | sort -u | wc -l)
[[ $digests == 1 ]] || { echo "responses_digest differs between runs" >&2; exit 1; }
for n in "${names[@]}"; do
  awk -v n="$n" '/^ms_per_block: /{s+=$2; c++; v[c]=$2} END {
    m=s/c; for(i=1;i<=c;i++) d+=(v[i]-m)^2;
    printf "%-12s mean ms/block %.2f (sd %.2f, %d runs)\n", n, m, sqrt(d/(c>1?c-1:1)), c }' "$OUT/$n"-*.txt
done
