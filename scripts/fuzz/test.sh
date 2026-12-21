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
# `cp` of a consensus result archive: only VM 0 has one.
if [[ $2 == cp && $3 == */consensus-fuzz/*cfuzz0-* && -n ${FAKE_GCS_TGZ:-} ]]; then cp "$FAKE_GCS_TGZ" "$4"; fi
[[ $2 != cp || $3 == */consensus-fuzz/*cfuzz0-* ]]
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


# --- consensus volume helpers (F1.7) ------------------------------------------
nightly=$here/../../crates/fuzz-diff/nightly.sh
ops=$(fuzz_consensus_ops "$nightly")
eq "consensus ops come from the nightly job" 21 "$(tr , '\n' <<<"$ops" | grep -c '^c_[a-z0-9_]*$')"
check "consensus ops include c_vblock" grep -qw c_vblock <<<"${ops//,/ }"
eq "core of app 11" v0.42.8 "$(fuzz_core_for_app 11)"
eq "core of app 10" v0.42.8 "$(fuzz_core_for_app 10)"
eq "core of app 9" v0.40.9 "$(fuzz_core_for_app 9)"
refute "no core for app 8" fuzz_core_for_app 8
check  "cfuzz name ok"          fuzz_valid_cfuzz_name rootulp-01k7rnxx-cfuzz-20261216
refute "cfuzz name: fuzz"       fuzz_valid_cfuzz_name rootulp-01k7rnxx-fuzz-20261216
refute "cfuzz name: indexed"    fuzz_valid_cfuzz_name rootulp-01k7rnxx-cfuzz3-20261216
refute "cfuzz name: injection"  fuzz_valid_cfuzz_name 'rootulp-01k7;id-cfuzz-20261216'
refute "cfuzz name: too long"   fuzz_valid_cfuzz_name "rootulp-$(printf 'a%.0s' {1..39})-cfuzz-20261216"
eq "vm name of index 3" rootulp-01k7rnxx-cfuzz3-20261216 "$(fuzz_cfuzz_vm_name rootulp-01k7rnxx-cfuzz-20261216 3)"
# Shards: every op gets S shards whose inputs add up to at least N, seeds
# are distinct, and the VMs split them without overlap.
all=$(fuzz_consensus_shards c_a,c_b 3 10 500 2 all)
eq "shard lines" 6 "$(wc -l <<<"$all")"
eq "first shard" "c_a 0 500 4" "$(head -n 1 <<<"$all")"
eq "inputs of c_a" 12 "$(awk '$1 == "c_a" { n += $4 } END { print n }' <<<"$all")"
eq "distinct seeds" 6 "$(awk '{ print $3 }' <<<"$all" | sort -u | wc -l)"
vm0=$(fuzz_consensus_shards c_a,c_b 3 10 500 2 0)
vm1=$(fuzz_consensus_shards c_a,c_b 3 10 500 2 1)
eq "vm 0 shards" 3 "$(wc -l <<<"$vm0")"
eq "vms cover every shard once" "$(sort <<<"$all")" "$(sort <<<"$vm0"$'\n'"$vm1")"
eq "exact division" "c_a 0 1 50000000" "$(fuzz_consensus_shards c_a 2 100000000 1 1 all | head -n 1)"
eq "cost of c_vote" 90 "$(fuzz_consensus_cost c_vote)"
eq "an unknown op costs the most" 791 "$(fuzz_consensus_cost c_new)"
check "every nightly op has a measured cost" bash -c ". '$here/lib.sh'; for o in ${ops//,/ }; do case \$o in c_groth16) ;; *) [ \$(fuzz_consensus_cost \$o) -lt 791 ] || exit 1 ;; esac; done"
# Two 5e7-input shards of 90 us on one job: 9,000 s.
eq "plan hours, one job" 2.50 "$(fuzz_consensus_hours c_vote 2 100000000 1 1 100)"
# Work 2 x 9,000 + 2 x 79,100 s at half speed on two jobs: 176,200 / 2 + 79,100 / 2 s.
eq "plan hours, list bound" 35.46 "$(fuzz_consensus_hours c_vote,c_groth16 2 100000000 1 2 50)"
eq "plan hours, two VMs" 1.25 "$(fuzz_consensus_hours c_vote 2 100000000 2 1 100)"

# --- consensus-cloud.sh with fake tools ---------------------------------------
ccloud() { "$here/consensus-cloud.sh" "$@"; }
cvm=rootulp-01k7rnxx-cfuzz-20261216
sha=$(git -C "$here/../.." rev-parse HEAD)
check "plan prints the hours" grep -q "hours" <<<"$(ccloud plan)"
refute "plan refuses more than 12 hours" ccloud plan --hours 13
refute "plan refuses a run that cannot finish" ccloud plan --vms 1 --jobs 4
check "the default plan fits" ccloud plan
refute "plan refuses 0 shards" ccloud plan --shards-per-op 0
refute "plan refuses text inputs" ccloud plan --inputs 1e8
refute "plan refuses an unknown argument" ccloud plan --frobnicate
: >"$FAKE_LOG"
refute "start needs --commit" ccloud start "$cvm"
refute "start refuses a short commit" ccloud start "$cvm" --commit abc123
refute "start refuses a bad name" ccloud start "$vm" --commit "$sha"
refute "start refuses an unknown commit" ccloud start "$cvm" --commit "$(printf 'f%.0s' {1..40})"
refute "start refuses app version 8" ccloud start "$cvm" --commit "$sha" --app-version 8
refute "collect needs --commit" ccloud collect "$cvm"
refute "status refuses a bad name" ccloud status 'x;y'
eq "a refused consensus call reaches no tool" "" "$(cat "$FAKE_LOG")"

check "start two VMs" ccloud start "$cvm" --commit "$sha" --vms 2 --jobs 12
for i in 0 1; do
  n=rootulp-01k7rnxx-cfuzz$i-20261216
  check "start: create $n" grep -q "^vmexec create $n --purpose fuzz --machine-type n2-standard-32 --boot-gb 100 --hours 12 --gcs$" "$FAKE_LOG"
  check "start: ship $n" grep -q "^vmexec ship $n --repo " "$FAKE_LOG"
  check "start: build fuzz-diff on $n" grep -q "^vmexec build $n -- build --release --locked -p fuzz-diff$" "$FAKE_LOG"
  check "start: job on $n" grep -q "^vmexec job $n start cfuzz .*consensus-vm-run.sh --run $cvm --vm $n --commit $sha --app-version 11 --inputs 100000000 --shards-per-op 16 --vms 2 --vm-index $i --jobs 12 --seed 1000000 --deadline [0-9]*$" "$FAKE_LOG"
done
refute "start: a good start deletes nothing" grep -q "delete" "$FAKE_LOG"
: >"$FAKE_LOG"
FAKE_FAIL=build refute "start fails if a build fails" ccloud start "$cvm" --commit "$sha" --vms 2 --jobs 12
check "start: a failed start deletes VM 0" grep -q "^vmexec delete rootulp-01k7rnxx-cfuzz0-20261216$" "$FAKE_LOG"
check "start: a failed start deletes VM 1" grep -q "^vmexec delete rootulp-01k7rnxx-cfuzz1-20261216$" "$FAKE_LOG"
: >"$FAKE_LOG"
FAKE_EXISTS=rootulp-01k7rnxx-cfuzz1-20261216 refute "start refuses a name in use" ccloud start "$cvm" --commit "$sha" --vms 2 --jobs 12
refute "start: a VM that was there before is not touched" grep -q "^vmexec" "$FAKE_LOG"

: >"$FAKE_LOG"
check "status" ccloud status "$cvm" --vms 2
check "status: each VM" grep -q "^vmexec job rootulp-01k7rnxx-cfuzz1-20261216 status cfuzz$" "$FAKE_LOG"
: >"$FAKE_LOG"
check "delete" ccloud delete "$cvm" --vms 2
check "delete: VM 1" grep -q "^vmexec delete rootulp-01k7rnxx-cfuzz1-20261216$" "$FAKE_LOG"
check "delete: transfer files" grep -q "^gsutil -q rm -r gs://fibreda-celestia-rs-genesis/vmexec/rootulp-01k7rnxx-cfuzz0-20261216/$" "$FAKE_LOG"

# collect: the fake gsutil serves one VM's result archive.
mkdir -p "$t/c/run/shards/c_vote-0"
printf '{"op":"c_vote","shard":0,"seed":1000000,"iters":5,"app_version":11}' >"$t/c/run/shards/c_vote-0/meta.json"
printf 'done: 5 inputs in 1s; per op (inputs, Go accepts): {"c_vote": (5, 2)}\n' >"$t/c/run/shards/c_vote-0/err"
echo 0 >"$t/c/run/shards/c_vote-0/exit"
printf '\0\0\0\0' >"$t/c/oracle"
printf 'o: go1.26.10\n\tdep\tgithub.com/cometbft/cometbft\tv1.0.1\n\t=>\tgithub.com/celestiaorg/celestia-core\tv0.42.8\n' >"$t/c/build-info.txt"
python3 "$here/../quality/consensus_receipt.py" vm --vm rootulp-01k7rnxx-cfuzz0-20261216 --run-dir "$t/c/run" \
  --oracle "$t/c/oracle" --build-info "$t/c/build-info.txt" --commit "$sha" --clean --app-version 11 \
  --out "$t/c/run/receipt.json"
tar czf "$t/c/vm0.tgz" -C "$t/c/run" receipt.json shards
export FAKE_GCS_TGZ=$t/c/vm0.tgz
: >"$FAKE_LOG"
out=$(ccloud collect "$cvm" --commit "$sha" --inputs 5 --out "$t/c/out" 2>&1) || true
check "collect: downloads the VM's archive" grep -q "^gsutil -q cp gs://fibreda-celestia-rs-genesis/consensus-fuzz/$cvm/rootulp-01k7rnxx-cfuzz0-20261216.tgz " "$FAKE_LOG"
check "collect: aggregate receipt" test -f "$t/c/out/aggregate.json"
eq "collect: c_vote inputs" 5 "$(jq -r .ops.c_vote.inputs "$t/c/out/aggregate.json")"
eq "collect: not qualified with 18 ops missing" false "$(jq -r .qualified "$t/c/out/aggregate.json")"
check "collect: prints the table" grep -q '^| `c_vote` | 5 | 5 | 2 | 0 | 0 | 1 | yes |$' <<<"$out"

# --- consensus-vm-run.sh with a fake fuzz-diff --------------------------------
# The fake reports exactly the inputs it was asked for; c_vblock mismatches.
cat >"$t/fuzz-diff" <<'FAKE'
#!/usr/bin/env bash
while (($#)); do case $1 in --ops) op=$2 ;; --iters) n=$2 ;; --max-secs) echo "$2" >>"$FAKE_SECS" ;; esac; shift; done
[[ -n ${FUZZ_ORACLE_V11:-} ]] || { echo "no oracle" >&2; exit 3; }
echo "done: $n inputs in 1s; per op (inputs, Go accepts): {\"$op\": ($n, 1)}" >&2
if [[ $op == c_vblock ]]; then echo "       2  c_vblock: go ok rust err:#" >&2; exit 1; fi
FAKE
chmod +x "$t/fuzz-diff"
printf '\0\0\0\0' >"$t/oracle-v11"
chmod +x "$t/oracle-v11"
vmrun() {
  CFUZZ_REPO=$here/../.. CFUZZ_OUT=$1 CFUZZ_FUZZ_DIFF=$t/fuzz-diff CFUZZ_ORACLE=$t/oracle-v11 \
    CFUZZ_BUILD_INFO=$t/c/build-info.txt CFUZZ_NO_UPLOAD=1 FAKE_SECS=$t/secs \
    "$here/consensus-vm-run.sh" --run "$cvm" --vm rootulp-01k7rnxx-cfuzz1-20261216 --commit "$sha" \
    --app-version 11 --inputs 10 --shards-per-op 2 --vms 2 --vm-index 1 --jobs 4 --seed 7 --deadline "$2"
}
check "vm run" vmrun "$t/vr" $(($(date +%s) + 3600))
r=$t/vr/receipt.json
eq "vm run: shards of VM 1" 21 "$(jq '.shards | length' "$r")"
eq "vm run: each shard did its inputs" 5 "$(jq '[.shards[] | .inputs] | unique | .[0]' "$r")"
eq "vm run: c_vblock mismatched" mismatch "$(jq -r '.shards[] | select(.op == "c_vblock") | .status' "$r")"
eq "vm run: the others are ok" 20 "$(jq '[.shards[] | select(.status == "ok")] | length' "$r")"
eq "vm run: odd seeds on VM 1" 0 "$(jq '[.shards[] | select(.seed % 2 == 1)] | length' "$r")"
eq "vm run: oracle core" v0.42.8 "$(jq -r .oracle.celestia_core "$r")"
check "vm run: fuzz-diff stops before the deadline" awk '$1 > 3400 && $1 < 3541 { ok = 1 } END { exit !ok }' "$t/secs"
eq "vm run: the longest shard first" c_groth16 "$(head -n 1 "$t/vr/shards.txt" | cut -d' ' -f1)"
eq "vm run: the shortest shard last" c_params "$(tail -n 1 "$t/vr/shards.txt" | cut -d' ' -f1)"
check "vm run: result archive" tar tzf "$t/vr/result.tgz" receipt.json
check "vm run: finished" grep -q "^done .*mismatch=1 ok=20" "$t/vr/finished"
# A shard that hangs past the deadline (it ignores SIGTERM, and so does its
# oracle child) is killed with its process group; the other shards still
# get their receipt.
cat >"$t/hang-diff" <<'FAKE'
#!/usr/bin/env bash
while (($#)); do case $1 in --ops) op=$2 ;; --iters) n=$2 ;; esac; shift; done
if [[ $op == c_vote ]]; then
  trap '' TERM
  bash -c "trap '' TERM; echo \$\$ >'$FAKE_CHILD'; sleep 300" &
  wait; sleep 300
fi
echo "done: $n inputs in 1s; per op (inputs, Go accepts): {\"$op\": ($n, 1)}" >&2
FAKE
chmod +x "$t/hang-diff"
start=$(date +%s)
check "vm run with a hung shard" env CFUZZ_REPO="$here/../.." CFUZZ_OUT="$t/vh" CFUZZ_FUZZ_DIFF="$t/hang-diff" \
  CFUZZ_ORACLE="$t/oracle-v11" CFUZZ_BUILD_INFO="$t/c/build-info.txt" CFUZZ_NO_UPLOAD=1 CFUZZ_GRACE=1 \
  FAKE_CHILD="$t/child.pid" "$here/consensus-vm-run.sh" --run "$cvm" --vm "$cvm" --commit "$sha" \
  --app-version 11 --inputs 10 --shards-per-op 1 --vms 1 --vm-index 0 --jobs 30 --seed 7 --deadline $((start + 6))
check "vm run with a hung shard: ends near the deadline" test $(($(date +%s) - start)) -lt 15
eq "vm run with a hung shard: timeout" timeout "$(jq -r '.shards[] | select(.op == "c_vote") | .status' "$t/vh/receipt.json")"
eq "vm run with a hung shard: the others are ok" 20 "$(jq '[.shards[] | select(.status == "ok")] | length' "$t/vh/receipt.json")"
# Killed processes may stay zombies until init reaps them.
alive() { [[ -r /proc/$1/stat ]] && [[ $(awk '{ print $3 }' "/proc/$1/stat") != Z ]]; }
refute "vm run with a hung shard: its oracle child is gone" alive "$(cat "$t/child.pid")"
check "vm run after the deadline" vmrun "$t/vr2" "$(date +%s)"
eq "vm run after the deadline: all skipped" 21 "$(jq '[.shards[] | select(.status == "skipped")] | length' "$t/vr2/receipt.json")"
refute "vm run refuses another commit" env CFUZZ_REPO="$here/../.." CFUZZ_OUT="$t/vr3" "$here/consensus-vm-run.sh" --run "$cvm" --vm x \
  --commit "$(printf 'f%.0s' {1..40})" --app-version 11 --inputs 1 --shards-per-op 1 --vms 1 --vm-index 0 --jobs 1 --seed 1 --deadline 1
check "vm run: a refused run says why" grep -q "not f" "$t/vr3/finished"

if ((fails)); then echo "$fails failed"; exit 1; fi
echo "all passed"
