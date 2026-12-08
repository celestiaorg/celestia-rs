#!/usr/bin/env bash
# Runs on the fuzz VM after the fuzz job (scripts/fuzz/cloud.sh collect):
# makes each corpus minimal, saves it to the bucket for the next long run,
# makes crash inputs smaller where that is quick, and packs the results.
set -uo pipefail
export HOME=/root
repo=/opt/celestia-rs
out=/root/fuzz-out
corpus=/root/fuzz-corpus
bin=$repo/fuzz/target/x86_64-unknown-linux-gnu/release
[[ -f $out/finished ]] || { echo "the fuzz job has not finished" >&2; exit 3; }
# shellcheck source=scripts/fuzz/lib.sh
. "$repo/scripts/fuzz/lib.sh"
mapfile -t targets < <(fuzz_targets "$repo/fuzz/Cargo.toml")
merged=/root/fuzz-merged
rm -rf "$merged"
mkdir -p "$merged"
one() {
  local t=$1
  mkdir -p "$merged/$t"
  # libFuzzer keeps only the inputs that add coverage.
  "$bin/$t" -merge=1 -rss_limit_mb=2048 -timeout=30 "$merged/$t" "$corpus/$t" "$repo/fuzz/corpus/$t" \
    >"$out/$t/merge.log" 2>&1 || { echo "$t: merge failed, corpus not saved" >&2; return 0; }
  tar czf "/root/$t.tgz" -C "$merged" "$t" && vmx-gcs put "/root/$t.tgz" "fuzz-corpus/$t.tgz" >/dev/null
  # At most three crash inputs for each target, one minute each.
  local n=0 f
  for f in "$out/$t/artifacts"/crash-* "$out/$t/artifacts"/timeout-* "$out/$t/artifacts"/oom-*; do
    [[ -f $f ]] || continue
    n=$((n + 1))
    ((n > 3)) && break
    [[ $f == */crash-* ]] || continue
    "$bin/$t" -minimize_crash=1 -max_total_time=60 -exact_artifact_path="$f.min" "$f" >>"$out/$t/minimize.log" 2>&1 || true
  done
}
for t in "${targets[@]}"; do one "$t" & done
wait
tar czf /root/fuzz-results.tgz -C /root fuzz-out fuzz-merged
ls -l /root/fuzz-results.tgz
cat "$out/summary.md"
