#!/usr/bin/env bash
# The F1.7 consensus volume run (MILESTONES.md F1.7, README.md): every `c_*`
# op of the nightly `consensus` job, in parallel shards on one or more cloud
# VMs, from one exact source commit, until each op has its input target
# (default 10^8) or the run's deadline. In steps that a person or a Claude
# session calls one after the other:
#
#   consensus-cloud.sh plan [OPTIONS]
#   consensus-cloud.sh start NAME --commit SHA [OPTIONS]
#   consensus-cloud.sh status NAME [--vms V]
#   consensus-cloud.sh collect NAME --commit SHA [--vms V] [--inputs N]
#                      [--app-version A] [--out DIR]
#   consensus-cloud.sh delete NAME [--vms V]
#
# OPTIONS (defaults in brackets):
#   --inputs N          input target of each op [100000000]
#   --shards-per-op S   fuzz-diff processes per op; each does ceil(N/S) [16]
#   --vms V             VMs; shard g runs on VM g mod V [2]
#   --jobs J            shards that run at the same time on one VM; one
#                       shard keeps about 2 vCPUs busy [16]
#   --machine-type T    [n2-standard-32]
#   --hours H           VM lifetime, at most 12 (ADR 0013) [12]
#   --speed P           shard speed under load, in percent of the measured
#                       single-shard costs (lib.sh fuzz_consensus_cost);
#                       for the plan only [60]
#   --app-version A     Go oracle conformance/fuzzoracle/vA [11]
#   --seed B            seed of the first shard; shard g has B + g [1000000]
#   --repo DIR          repository that holds SHA [this one]
#
# NAME is <owner>-<session prefix>-cfuzz-<YYYYMMDD>; VM K is named
# <owner>-<session prefix>-cfuzz<K>-<YYYYMMDD>. `plan` prints the shard
# layout, the hours and the cost, and fails if the fuzzing would not end in
# the VM lifetime less 90 minutes (setup and upload). `start` checks out SHA
# on each VM, builds fuzz-diff and the Go oracle there and starts the shards.
# Each VM stops its shards at a deadline 45 minutes before it deletes itself,
# writes its receipt (scripts/quality/consensus_receipt.py) and uploads its
# results to gs://BUCKET/consensus-fuzz/NAME/<vm>.tgz, so `collect` also
# works after the VMs are gone. `collect` sums the shards of all VMs per op
# into OUT/aggregate.{json,md} and exits 0 only if every op reached N
# inputs with zero mismatches and zero crashes. If `start` fails, it deletes
# the VMs again.
#
# Environment: FUZZ_VMEXEC, FUZZ_GCLOUD, FUZZ_GSUTIL (the tools, for tests);
# VMX_PROJECT, VMX_ZONE, VMX_BUCKET as for scripts/vmexec.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
# shellcheck source=scripts/fuzz/lib.sh
. "$here/lib.sh"
vmexec=${FUZZ_VMEXEC:-$root/scripts/vmexec/vmexec}
gcloud=${FUZZ_GCLOUD:-gcloud}
gsutil=${FUZZ_GSUTIL:-gsutil}
project=${VMX_PROJECT:-fibreda}
bucket=${VMX_BUCKET:-fibreda-celestia-rs-genesis}

die() { echo "consensus-cloud.sh: $*" >&2; exit 2; }
usage() { sed -n '2,44p' "$0" | sed 's/^# \{0,1\}//'; }

inputs=100000000
per=16
vms=2
jobs=16
machine=n2-standard-32
hours=12
speed=60
app=11
seed=1000000
repo=$root
commit=''
outdir=''
# Setup (create, ship, build) and the margin between the deadline and the
# VM's self-deletion, in minutes.
setup_min=45
margin_min=45
parse() {
  while (($#)); do
    [[ $# -ge 2 ]] || die "$1 needs a value"
    case $1 in
      --inputs) inputs=$2 ;;
      --shards-per-op) per=$2 ;;
      --vms) vms=$2 ;;
      --jobs) jobs=$2 ;;
      --machine-type) machine=$2 ;;
      --hours) hours=$2 ;;
      --speed) speed=$2 ;;
      --app-version) app=$2 ;;
      --seed) seed=$2 ;;
      --repo) repo=$2 ;;
      --commit) commit=$2 ;;
      --out) outdir=$2 ;;
      *) die "unknown argument $1" ;;
    esac
    shift 2
  done
  [[ $inputs =~ ^[1-9][0-9]{0,11}$ ]] || die "--inputs must be a whole number from 1 to 10^12"
  [[ $per =~ ^[1-9][0-9]{0,2}$ ]] || die "--shards-per-op must be 1 to 999"
  [[ $vms =~ ^[1-9][0-9]?$ ]] || die "--vms must be 1 to 99"
  [[ $jobs =~ ^[1-9][0-9]{0,2}$ ]] || die "--jobs must be 1 to 999"
  if ! [[ $hours =~ ^[1-9][0-9]?$ ]] || ((hours < 2 || hours > 12)); then die "--hours must be 2 to 12 (ADR 0013)"; fi
  [[ $speed =~ ^[1-9][0-9]{0,2}$ ]] || die "--speed must be a percentage from 1 to 999"
  [[ $seed =~ ^[0-9]{1,15}$ ]] || die "--seed must be a whole number"
  [[ $machine =~ ^[a-z0-9-]+$ ]] || die "bad machine type"
  fuzz_core_for_app "$app" >/dev/null || die "--app-version must be 9, 10 or 11"
  [[ -z $commit || $commit =~ ^[0-9a-f]{40}$ ]] || die "--commit must be a full 40-character commit id"
}
name_arg() {
  [[ -n ${1:-} ]] || die "a run name is required"
  fuzz_valid_cfuzz_name "$1" || die "the run name must be <owner>-<session prefix>-cfuzz-<YYYYMMDD> (at most 61 characters), not '$1'"
}
names() { local i; for ((i = 0; i < vms; i++)); do fuzz_cfuzz_vm_name "$1" "$i"; done; }

ops=$(fuzz_consensus_ops "$root/crates/fuzz-diff/nightly.sh")
[[ -n $ops ]] || die "no c_* ops in crates/fuzz-diff/nightly.sh"
nops=$(tr , '\n' <<<"$ops" | grep -c .)

# plan: print the layout; fail if the fuzzing does not fit the window.
plan() {
  local fuzz window cost
  fuzz=$(fuzz_consensus_hours "$ops" "$per" "$inputs" "$vms" "$jobs" "$speed")
  window=$(awk -v h="$hours" -v s="$setup_min" -v m="$margin_min" 'BEGIN { printf "%.2f", h - (s + m) / 60 }')
  cost=$(fuzz_cost_usd "$machine" $((hours * 60 * vms)))
  echo "plan: $nops ops x $per shards = $((nops * per)) shards of $(((inputs + per - 1) / per)) inputs (app version $app, celestia-core $(fuzz_core_for_app "$app"))"
  echo "      on $vms $machine VM(s), $jobs shards at a time per VM, shards at $speed% of the measured speed"
  echo "hours: $fuzz of fuzzing; the window is $window (VM lifetime $hours h less setup and upload)"
  echo "cost: at most $cost USD ($vms VM(s) for $hours h)"
  awk -v f="$fuzz" -v w="$window" 'BEGIN { exit !(f <= w) }' ||
    die "the fuzzing ($fuzz h) does not fit the window ($window h): add --vms or --jobs, or lower --inputs"
}

remove_vm() {
  "$vmexec" delete "$1" || true
  "$gsutil" -q rm -r "gs://$bucket/vmexec/$1/" 2>/dev/null || true
}

# setup_vm NAME VM INDEX DEADLINE SRC: one VM from create to the running job.
setup_vm() {
  local name=$1 vm=$2 i=$3 deadline=$4 src=$5
  "$vmexec" create "$vm" --purpose fuzz --machine-type "$machine" --boot-gb 100 --hours "$hours" --gcs
  "$vmexec" ship "$vm" --repo "$src"
  "$vmexec" build "$vm" -- build --release --locked -p fuzz-diff
  # The status command runs on the VM.
  # shellcheck disable=SC2016
  "$vmexec" job "$vm" start cfuzz \
    --status-cmd 'cat /root/cfuzz/finished 2>/dev/null || echo "$(ls /root/cfuzz/shards/*/exit 2>/dev/null | wc -l) of $(ls -d /root/cfuzz/shards/* 2>/dev/null | wc -l) shards done"' -- \
    bash /opt/celestia-rs/scripts/fuzz/consensus-vm-run.sh --run "$name" --vm "$vm" --commit "$commit" \
    --app-version "$app" --inputs "$inputs" --shards-per-op "$per" --vms "$vms" --vm-index "$i" \
    --jobs "$jobs" --seed "$seed" --deadline "$deadline"
}

cmd=${1:-help}
shift || true
case $cmd in
  plan)
    parse "$@"
    plan
    ;;
  start)
    name_arg "${1:-}"
    name=$1
    shift
    parse "$@"
    [[ -n $commit ]] || die "--commit SHA is required: the run checks out exactly that commit"
    git -C "$repo" cat-file -e "$commit^{commit}" 2>/dev/null || die "commit $commit is not in $repo"
    plan
    mapfile -t vm_names < <(names "$name")
    # Never touch a VM that is there already.
    for vm in "${vm_names[@]}"; do
      existing=$("$gcloud" compute instances list --project "$project" --filter="name=$vm" --format='value(name)' 2>/dev/null || true)
      ! grep -qx -- "$vm" <<<"$existing" || die "a VM named $vm exists already; delete it first or use another name"
    done
    deadline=$(($(date -u +%s) + hours * 3600 - margin_min * 60))
    tmp=$(mktemp -d)
    src=$tmp/src
    git -C "$repo" worktree add -q --detach "$src" "$commit"
    # A start that fails leaves no VM behind. The trap reads these when it runs.
    # shellcheck disable=SC2034
    created=1
    trap 'rc=$?; git -C "$repo" worktree remove --force "$src" 2>/dev/null; rm -rf "$tmp"
      if ((rc != 0 && created)); then for vm in "${vm_names[@]}"; do echo "consensus-cloud.sh: start failed, deleting $vm" >&2; remove_vm "$vm"; done; fi' EXIT
    pids=()
    for i in "${!vm_names[@]}"; do
      setup_vm "$name" "${vm_names[$i]}" "$i" "$deadline" "$src" >"$tmp/setup-$i.log" 2>&1 &
      pids+=($!)
    done
    failed=0
    for i in "${!pids[@]}"; do
      if ! wait "${pids[$i]}"; then
        failed=1
        echo "consensus-cloud.sh: setup of ${vm_names[$i]} failed:" >&2
        tail -n 40 "$tmp/setup-$i.log" >&2
      fi
    done
    ((failed == 0)) || exit 1
    echo "started $vms VM(s); shards stop by $(date -u -d "@$deadline" +%FT%TZ)"
    echo "then: consensus-cloud.sh collect $name --commit $commit --vms $vms --inputs $inputs; consensus-cloud.sh delete $name --vms $vms"
    ;;
  status)
    name_arg "${1:-}"
    name=$1
    shift
    parse "$@"
    for vm in $(names "$name"); do
      echo "== $vm"
      "$vmexec" job "$vm" status cfuzz || echo "(no status: the VM may be gone; its results are in gs://$bucket/consensus-fuzz/$name/)"
    done
    ;;
  collect)
    name_arg "${1:-}"
    name=$1
    shift
    parse "$@"
    [[ -n $commit ]] || die "--commit SHA is required: the receipt checks every VM ran it"
    outdir=${outdir:-$root/fuzz/cloud-results/$name}
    mkdir -p "$outdir"
    receipts=()
    for vm in $(names "$name"); do
      if ! "$gsutil" -q cp "gs://$bucket/consensus-fuzz/$name/$vm.tgz" "$outdir/$vm.tgz"; then
        echo "consensus-cloud.sh: no results of $vm yet (still running, or it failed)" >&2
        continue
      fi
      mkdir -p "$outdir/$vm"
      tar xzf "$outdir/$vm.tgz" -C "$outdir/$vm"
      receipts+=("$outdir/$vm/receipt.json")
    done
    ((${#receipts[@]})) || die "no VM results in gs://$bucket/consensus-fuzz/$name/"
    rc=0
    python3 "$root/scripts/quality/consensus_receipt.py" aggregate --target "$inputs" --ops "$ops" \
      --expect-core "$(fuzz_core_for_app "$app")" --expect-commit "$commit" \
      --out-json "$outdir/aggregate.json" --out-md "$outdir/aggregate.md" "${receipts[@]}" || rc=$?
    echo "results: $outdir/aggregate.md; per shard: $outdir/<vm>/shards/<op>-<k>/{meta.json,err,out,exit,findings/}"
    exit "$rc"
    ;;
  delete)
    name_arg "${1:-}"
    name=$1
    shift
    parse "$@"
    for vm in $(names "$name"); do remove_vm "$vm"; done
    echo "deleted $(names "$name" | xargs) and their transfer files; results stay in gs://$bucket/consensus-fuzz/$name/"
    ;;
  help | -h | --help) usage ;;
  *) usage >&2; exit 2 ;;
esac
