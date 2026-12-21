#!/usr/bin/env bash
# Builds every cargo-fuzz target one time (all features in one build) and
# runs each target for a fixed time: the nightly smoke run, and the run on a
# cloud VM (scripts/fuzz/cloud.sh).
#
#   scripts/fuzz/run-all.sh [--seconds N] [--jobs N] [--out DIR]
#                           [--corpus DIR] [--only "TARGET..."] [--no-build]
#
# Each target starts from its checked-in seeds (fuzz/corpus/TARGET) and its
# kept corpus (DIR/TARGET, default fuzz/corpus-cache), and saves what it
# finds to the kept corpus. Per target the script writes OUT/TARGET/fuzz.log,
# exit-code, metrics.json and metrics.md (scripts/quality/fuzz_stats.py),
# crash inputs to OUT/TARGET/artifacts/, and a table of all targets to
# OUT/summary.md. It exits with status 1 if a target fails (crash, failed
# assertion, timeout, out of memory) or does not complete.
#
# Environment: FUZZ_SECONDS, FUZZ_JOBS (defaults for --seconds, --jobs);
# FUZZ_BIN_DIR (where the target binaries are, for tests).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
# shellcheck source=scripts/fuzz/lib.sh
. "$here/lib.sh"

seconds=${FUZZ_SECONDS:-60}
jobs=${FUZZ_JOBS:-$(nproc)}
out=$root/fuzz/fuzz-out
corpus=$root/fuzz/corpus-cache
only=''
build=1
while (($#)); do
  case $1 in
    --seconds) seconds=$2; shift 2 ;;
    --jobs) jobs=$2; shift 2 ;;
    --out) out=$2; shift 2 ;;
    --corpus) corpus=$2; shift 2 ;;
    --only) only=$2; shift 2 ;;
    --no-build) build=0; shift ;;
    *) echo "run-all.sh: unknown argument $1" >&2; exit 2 ;;
  esac
done
fuzz_valid_seconds "$seconds" || { echo "run-all.sh: --seconds must be 1 to 86400" >&2; exit 2; }
[[ $jobs =~ ^[1-9][0-9]{0,2}$ ]] || { echo "run-all.sh: --jobs must be 1 to 999" >&2; exit 2; }

manifest=$root/fuzz/Cargo.toml
mapfile -t targets < <(fuzz_targets "$manifest")
if [[ -n $only ]]; then
  read -r -a wanted <<<"$only"
  for t in "${wanted[@]}"; do
    printf '%s\n' "${targets[@]}" | grep -qx -- "$t" || { echo "run-all.sh: no target $t" >&2; exit 2; }
  done
  targets=("${wanted[@]}")
fi
mkdir -p "$out" "$corpus"
out=$(cd "$out" && pwd)
corpus=$(cd "$corpus" && pwd)

bin_dir=${FUZZ_BIN_DIR:-$root/fuzz/target/x86_64-unknown-linux-gnu/release}
if ((build)); then
  build_start=$SECONDS
  (cd "$root/fuzz" && cargo +"${FUZZ_TOOLCHAIN:-nightly}" fuzz build --sanitizer none --features "$(fuzz_features "$manifest")")
  echo "run-all.sh: build took $((SECONDS - build_start)) s"
fi

run_one() {
  local t=$1 dir=$out/$1 rc=0
  mkdir -p "$dir/artifacts" "$corpus/$t" "$root/fuzz/corpus/$t"
  # Nothing of an earlier run in this directory counts for this run.
  rm -f "$dir/metrics.json" "$dir/metrics.md" "$dir/fuzz.log" "$dir/exit-code"
  "$bin_dir/$t" "$corpus/$t" "$root/fuzz/corpus/$t" \
    -max_total_time="$seconds" -rss_limit_mb=2048 -timeout=30 -print_final_stats=1 \
    -artifact_prefix="$dir/artifacts/" >"$dir/fuzz.log" 2>&1 || rc=$?
  echo "$rc" >"$dir/exit-code"
  # In the repository: the metrics hold `git rev-parse HEAD`.
  (cd "$root" && python3 scripts/quality/fuzz_stats.py "$t" --out "$dir" --corpus "$corpus/$t" \
    --budget-seconds "$seconds") || true
}

run_start=$SECONDS
running=0
for t in "${targets[@]}"; do
  run_one "$t" &
  running=$((running + 1))
  if ((running >= jobs)); then
    wait -n || true
    running=$((running - 1))
  fi
done
wait || true
echo "run-all.sh: ${#targets[@]} targets, $seconds s each, $jobs at a time, took $((SECONDS - run_start)) s"

failed=()
{
  echo "## cargo-fuzz: ${#targets[@]} targets, $seconds s each"
  echo
  echo "Edges and features are exploration counts for one target and build, not a coverage percentage."
  echo
  echo "| Target | Result | Executions | Per second | Edges | Features | Peak RSS (MB) | Corpus files |"
  echo "|---|---|---:|---:|---:|---:|---:|---:|"
  for t in "${targets[@]}"; do
    m=$out/$t/metrics.json
    if [[ -f $m ]] && [[ $(jq -r .completed "$m") == true ]] && [[ $(cat "$out/$t/exit-code" 2>/dev/null) == 0 ]]; then
      result=ok
    else
      result=FAILED
      failed+=("$t")
    fi
    if [[ -f $m ]]; then
      jq -r --arg t "$t" --arg r "$result" \
        '"| `\($t)` | \($r) | \(.executions // "?") | \(.average_exec_per_sec // "?") | \(.edges // "?") | \(.features // "?") | \(.peak_rss_mb // "?") | \(.corpus_files // "?") |"' "$m"
    else
      echo "| \`$t\` | $result | ? | ? | ? | ? | ? | ? |"
    fi
  done
} >"$out/summary.md"

if ((${#failed[@]})); then
  for t in "${failed[@]}"; do
    echo "::error::fuzz target $t failed (exit $(cat "$out/$t/exit-code" 2>/dev/null || echo '?')); log tail:" >&2
    tail -n 40 "$out/$t/fuzz.log" >&2 || true
  done
  echo "run-all.sh: FAILED: ${failed[*]}" >&2
  exit 1
fi
echo "run-all.sh: all ${#targets[@]} targets completed"
