#!/usr/bin/env bash
# Tests scripts/fuzz offline: the pure helpers in lib.sh, then run-all.sh
# with fake target binaries (no cargo, no fuzzing). Needs bash, jq, python3
# and git.
# Markdown table rows and fake scripts are in single quotes on purpose.
# shellcheck disable=SC2016
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=scripts/fuzz/lib.sh
. "$here/lib.sh"
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT
fails=0
check() { local name=$1; shift; if "$@" >/dev/null 2>&1; then echo "ok   $name"; else echo "FAIL $name"; fails=$((fails + 1)); fi; }
refute() { local name=$1; shift; if "$@" >/dev/null 2>&1; then echo "FAIL $name"; fails=$((fails + 1)); else echo "ok   $name"; fi; }
eq() { if [[ $2 == "$3" ]]; then echo "ok   $1"; else echo "FAIL $1: want '$2' got '$3'"; fails=$((fails + 1)); fi; }

# --- lib.sh -------------------------------------------------------------------
cat >"$t/Cargo.toml" <<'TOML'
[package]
name = "x"

[features]
# A comment = with an equals sign.
default = []
net = ["dep:p2p"]
fibre-upload = [
  "fibre",
]
rpc_2 = []

[dependencies]
later = "1"

[[bin]]
name = "zeta"
path = "fuzz_targets/zeta.rs"
required-features = ["net"]

[[bin]]
name = "alpha_1"
path = "fuzz_targets/alpha_1.rs"
TOML
eq "features without default" "net,fibre-upload,rpc_2" "$(fuzz_features "$t/Cargo.toml")"
eq "targets sorted" "alpha_1 zeta" "$(fuzz_targets "$t/Cargo.toml" | xargs)"
check  "seconds 60"     fuzz_valid_seconds 60
check  "seconds 86400"  fuzz_valid_seconds 86400
refute "seconds 0"      fuzz_valid_seconds 0
refute "seconds 86401"  fuzz_valid_seconds 86401
refute "seconds text"   fuzz_valid_seconds '60;id'
# The real manifest: every target of the nightly smoke run comes from here.
manifest=$here/../../fuzz/Cargo.toml
check "real manifest has targets" test "$(fuzz_targets "$manifest" | wc -l)" -ge 39
check "real manifest has features" test -n "$(fuzz_features "$manifest")"
refute "real features hold no default" grep -qw default <<<"$(fuzz_features "$manifest" | tr , '\n')"

# --- run-all.sh with fake targets --------------------------------------------
mkdir -p "$t/bin"
# A fake libFuzzer binary: records its arguments, saves one corpus file,
# prints the final statistics.
cat >"$t/bin/square" <<'FAKE'
#!/usr/bin/env bash
echo "$*" >"$(dirname "$0")/square.args"
touch "$1/found-by-run"
echo "#2 INITED cov: 7 ft: 9 corp: 1/1b exec/s: 0 rss: 20Mb"
echo "#123 DONE cov: 27 ft: 39 corp: 8/80b lim: 4 exec/s: 61 rss: 22Mb"
echo "stat::number_of_executed_units: 123"
echo "stat::average_exec_per_sec:     61"
echo "stat::peak_rss_mb:             22"
FAKE
# A fake target that crashes.
cat >"$t/bin/amino" <<'FAKE'
#!/usr/bin/env bash
echo "#2 INITED cov: 7 ft: 9 corp: 1/1b exec/s: 0 rss: 20Mb"
echo "==1== ERROR: libFuzzer: deadly signal"
for a in "$@"; do case $a in -artifact_prefix=*) echo boom >"${a#-artifact_prefix=}crash-1" ;; esac; done
exit 77
FAKE
# A fake target that stops without the final statistics.
cat >"$t/bin/txdecode" <<'FAKE'
#!/usr/bin/env bash
echo "#2 INITED cov: 7 ft: 9 corp: 1/1b exec/s: 0 rss: 20Mb"
FAKE
chmod +x "$t/bin"/*
run() { FUZZ_BIN_DIR=$t/bin "$here/run-all.sh" --no-build --jobs 2 --corpus "$t/corpus" "$@"; }

check "a clean target passes" run --only square --seconds 7 --out "$t/o1"
eq "metrics: completed" true "$(jq -r .completed "$t/o1/square/metrics.json")"
eq "metrics: edges" 27 "$(jq -r .edges "$t/o1/square/metrics.json")"
eq "metrics: budget" 7 "$(jq -r .budget_seconds "$t/o1/square/metrics.json")"
eq "metrics: corpus files" 1 "$(jq -r .corpus_files "$t/o1/square/metrics.json")"
check "kept corpus comes first" grep -q "^$t/corpus/square " "$t/bin/square.args"
check "checked-in seeds follow" grep -q "/fuzz/corpus/square " "$t/bin/square.args"
for flag in -max_total_time=7 -rss_limit_mb=2048 -timeout=30 -print_final_stats=1; do
  check "flag $flag" grep -q -- " $flag" "$t/bin/square.args"
done
check "summary row" grep -q '^| `square` | ok | 123 | 61 | 27 | 39 | 22 | 1 |$' "$t/o1/summary.md"

refute "a crash fails the run" run --only "square amino" --out "$t/o2"
eq "crash: exit code kept" 77 "$(cat "$t/o2/amino/exit-code")"
check "crash: artifact kept" test -f "$t/o2/amino/artifacts/crash-1"
check "crash: summary says FAILED" grep -q '^| `amino` | FAILED ' "$t/o2/summary.md"
check "crash: the other target still ran" grep -q '^| `square` | ok ' "$t/o2/summary.md"
refute "an incomplete run fails" run --only txdecode --out "$t/o3"
check "incomplete: summary says FAILED" grep -q '^| `txdecode` | FAILED ' "$t/o3/summary.md"

refute "unknown target" run --only no_such_target --out "$t/o4"
refute "seconds 0" run --only square --seconds 0 --out "$t/o4"
refute "unknown argument" run --frobnicate
FUZZ_SECONDS=9 FUZZ_BIN_DIR=$t/bin "$here/run-all.sh" --no-build --only square --out "$t/o5" --corpus "$t/corpus" >/dev/null
eq "FUZZ_SECONDS is the default" 9 "$(jq -r .budget_seconds "$t/o5/square/metrics.json")"

if ((fails)); then echo "$fails failed"; exit 1; fi
echo "all passed"
