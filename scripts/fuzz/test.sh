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

# The metrics script asks git for the revision: it must work from any directory.
check "a run started outside the repository" bash -c "cd / && FUZZ_BIN_DIR=$t/bin '$here/run-all.sh' --no-build --only square --out '$t/o6' --corpus '$t/corpus'"
refute "a crash fails the run" run --only "square amino" --out "$t/o2"
eq "crash: exit code kept" 77 "$(cat "$t/o2/amino/exit-code")"
check "crash: artifact kept" test -f "$t/o2/amino/artifacts/crash-1"
check "crash: summary says FAILED" grep -q '^| `amino` | FAILED ' "$t/o2/summary.md"
check "crash: the other target still ran" grep -q '^| `square` | ok ' "$t/o2/summary.md"
refute "an incomplete run fails" run --only txdecode --out "$t/o3"
check "incomplete: summary says FAILED" grep -q '^| `txdecode` | FAILED ' "$t/o3/summary.md"

# An output directory that is used again: old metrics must not make a failed
# target look good, also if the metrics script itself fails.
check "first run into a directory" run --only square --out "$t/o7"
cp "$t/bin/square" "$t/bin/square.good"
cp "$t/bin/amino" "$t/bin/square"
mkdir -p "$t/nopython"
printf '#!/usr/bin/env bash\nexit 1\n' >"$t/nopython/python3"
chmod +x "$t/nopython/python3"
refute "old metrics do not hide a crash" env PATH="$t/nopython:$PATH" FUZZ_BIN_DIR="$t/bin" "$here/run-all.sh" --no-build --only square --out "$t/o7" --corpus "$t/corpus"
check "the crash is in the summary" grep -q '^| `square` | FAILED ' "$t/o7/summary.md"
cp "$t/bin/square.good" "$t/bin/square"

refute "unknown target" run --only no_such_target --out "$t/o4"
refute "seconds 0" run --only square --seconds 0 --out "$t/o4"
refute "unknown argument" run --frobnicate
FUZZ_SECONDS=9 FUZZ_BIN_DIR=$t/bin "$here/run-all.sh" --no-build --only square --out "$t/o5" --corpus "$t/corpus" >/dev/null
eq "FUZZ_SECONDS is the default" 9 "$(jq -r .budget_seconds "$t/o5/square/metrics.json")"

# --- cloud helpers ------------------------------------------------------------
check  "vm name ok"            fuzz_valid_vm_name rootulp-01k7rnxx-fuzz-20261208
refute "vm name: other purpose" fuzz_valid_vm_name rootulp-01k7rnxx-bench-20261208
refute "vm name: no session"   fuzz_valid_vm_name rootulp-fuzz-20261208
refute "vm name: short date"   fuzz_valid_vm_name rootulp-01k7rnxx-fuzz-261208
refute "vm name: upper case"   fuzz_valid_vm_name Rootulp-01k7rnxx-fuzz-20261208
refute "vm name: injection"    fuzz_valid_vm_name 'rootulp-01k7;id-fuzz-20261208'
refute "vm name: 64 characters" fuzz_valid_vm_name "rootulp-$(printf 'a%.0s' {1..42})-fuzz-20261208"
eq "self-delete after 180 min" 5 "$(fuzz_vm_hours 180)"
eq "self-delete after 10 min" 2 "$(fuzz_vm_hours 10)"
eq "self-delete after 30 min" 2 "$(fuzz_vm_hours 30)"
eq "cost of 200 min" 5.17 "$(fuzz_cost_usd n2-standard-32 200)"
eq "cost of an unknown type" unknown "$(fuzz_cost_usd z9-mega-1 200)"

# --- cloud.sh with fake tools -------------------------------------------------
cat >"$t/vmexec" <<'FAKE'
#!/usr/bin/env bash
echo "vmexec $*" >>"$FAKE_LOG"
[[ $1 != "${FAKE_FAIL:-}" ]]
FAKE
cat >"$t/gsutil" <<'FAKE'
#!/usr/bin/env bash
echo "gsutil $*" >>"$FAKE_LOG"
FAKE
cat >"$t/gcloud" <<'FAKE'
#!/usr/bin/env bash
echo "gcloud $*" >>"$FAKE_LOG"
case "$*" in
  *describe*) date -u -d '2 hours ago' +%FT%TZ ;;
  *list*) [[ -z ${FAKE_EXISTS:-} ]] || echo "$FAKE_EXISTS" ;;
esac
FAKE
chmod +x "$t/vmexec" "$t/gsutil" "$t/gcloud"
export FAKE_LOG=$t/calls FUZZ_VMEXEC=$t/vmexec FUZZ_GSUTIL=$t/gsutil FUZZ_GCLOUD=$t/gcloud
cloud() { "$here/cloud.sh" "$@"; }
vm=rootulp-01k7rnxx-fuzz-20261208

eq "estimate" "estimated cost: 5.42 USD for about 210 min of VM time (at most 7.75 USD if it runs until it deletes itself)" \
  "$(cloud estimate | tail -n 1)"
: >"$FAKE_LOG"
refute "start refuses a bad name" cloud start my-vm
refute "start refuses 0 minutes" cloud start "$vm" --minutes 0
refute "collect refuses a bad name" cloud collect 'x;y'
eq "a refused call reaches no tool" "" "$(cat "$FAKE_LOG")"

check "start" cloud start "$vm" --minutes 10 --repo /some/repo
eq "start: create" "vmexec create $vm --purpose fuzz --machine-type n2-standard-32 --boot-gb 100 --hours 2 --gcs" "$(sed -n 2p "$FAKE_LOG")"
eq "start: ship" "vmexec ship $vm --repo /some/repo" "$(sed -n 3p "$FAKE_LOG")"
check "start: looks for the name first" grep -q "^gcloud compute instances list .*--filter=name=$vm " <<<"$(sed -n 1p "$FAKE_LOG")"
check "start: the job runs each target for 600 s" grep -q "^vmexec job $vm start fuzz .*/scripts/fuzz/vm-run.sh 600$" "$FAKE_LOG"
refute "start: a good start deletes nothing" grep -q "delete" "$FAKE_LOG"

: >"$FAKE_LOG"
FAKE_FAIL=ship refute "start fails if ship fails" cloud start "$vm"
check "start: a failed start deletes the VM" grep -q "^vmexec delete $vm$" "$FAKE_LOG"
check "start: and its transfer files" grep -q "^gsutil -q rm -r gs://fibreda-celestia-rs-genesis/vmexec/$vm/$" "$FAKE_LOG"
: >"$FAKE_LOG"
# `vmexec create` can fail after the instance exists (its agent does not
# answer): the VM must go too.
FAKE_FAIL=create refute "start fails if create fails" cloud start "$vm"
check "start: a failed create deletes the VM" grep -q "^vmexec delete $vm$" "$FAKE_LOG"
: >"$FAKE_LOG"
FAKE_EXISTS=$vm refute "start refuses a name that is in use" cloud start "$vm"
refute "start: a VM that was there before is not touched" grep -q "^vmexec" "$FAKE_LOG"

: >"$FAKE_LOG"
out=$(cloud delete "$vm")
check "delete: the VM" grep -q "^vmexec delete $vm$" "$FAKE_LOG"
check "delete: the transfer files" grep -q "^gsutil -q rm -r gs://fibreda-celestia-rs-genesis/vmexec/$vm/$" "$FAKE_LOG"
check "delete: prints the VM time" grep -q "^VM time: 2.00 h (about 3.10 USD at 1.55 USD/h)$" <<<"$out"
check "delete: confirms" grep -q "^deleted $vm " <<<"$out"

if ((fails)); then echo "$fails failed"; exit 1; fi
echo "all passed"
