#!/usr/bin/env bash
# A long run of every cargo-fuzz target on one cloud VM, in steps that a
# person or a Claude session calls one after the other (see README.md):
#
#   cloud.sh estimate [--minutes M] [--machine-type T]
#   cloud.sh start NAME [--minutes M] [--machine-type T] [--repo DIR]
#   cloud.sh status NAME
#   cloud.sh collect NAME [--out DIR]
#   cloud.sh delete NAME
#
# NAME is <owner>-<session prefix>-fuzz-<YYYYMMDD>. `start` makes the VM
# (it deletes itself after the fuzz time plus 90 minutes), checks out the
# repository's HEAD on it and starts the run: every target for M minutes
# (default 180), all at the same time, from the corpora that earlier long
# runs saved in the bucket. `collect` saves the grown corpora (made minimal)
# back to the bucket and downloads logs, metrics, crash inputs and corpora.
# `delete` removes the VM and its transfer files and prints the VM hours.
# If `start` fails, it deletes the VM again.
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
zone=${VMX_ZONE:-us-central1-a}
bucket=${VMX_BUCKET:-fibreda-celestia-rs-genesis}

die() { echo "cloud.sh: $*" >&2; exit 2; }
usage() { sed -n '2,22p' "$0" | sed 's/^# \{0,1\}//'; }

minutes=180
machine=n2-standard-32
repo=$root
outdir=''
parse() {
  while (($#)); do
    case $1 in
      --minutes) minutes=$2; shift 2 ;;
      --machine-type) machine=$2; shift 2 ;;
      --repo) repo=$2; shift 2 ;;
      --out) outdir=$2; shift 2 ;;
      *) die "unknown argument $1" ;;
    esac
  done
  if ! [[ $minutes =~ ^[1-9][0-9]{0,3}$ ]] || ((minutes > 1440)); then die "--minutes must be 1 to 1440"; fi
  [[ $machine =~ ^[a-z0-9-]+$ ]] || die "bad machine type"
}
name_arg() {
  [[ -n ${1:-} ]] || die "a VM name is required"
  fuzz_valid_vm_name "$1" || die "the VM name must be <owner>-<session prefix>-fuzz-<YYYYMMDD> (at most 63 characters), not '$1'"
}

estimate() {
  local hours cost
  hours=$(fuzz_vm_hours "$minutes")
  cost=$(fuzz_cost_usd "$machine" $((minutes + 30)))
  echo "plan: every target for $minutes min on one $machine; the VM deletes itself after $hours h"
  echo "estimated cost: $cost USD for about $((minutes + 30)) min of VM time (at most $(fuzz_cost_usd "$machine" $((hours * 60))) USD if it runs until it deletes itself)"
}

remove_vm() {
  "$vmexec" delete "$1" || true
  "$gsutil" -q rm -r "gs://$bucket/vmexec/$1/" 2>/dev/null || true
}

cmd=${1:-help}
shift || true
case $cmd in
  estimate)
    parse "$@"
    estimate
    ;;
  start)
    name_arg "${1:-}"
    name=$1
    shift
    parse "$@"
    estimate
    # Never touch a VM that is there already.
    existing=$("$gcloud" compute instances list --project "$project" --filter="name=$name" --format='value(name)' 2>/dev/null || true)
    [[ -z $existing ]] || die "a VM named $name exists already; delete it first or use another name"
    # A start that fails does not leave a VM behind, also if `create` fails
    # after it made the instance (the agent did not answer). The trap reads
    # `created` and `name` when it runs.
    # shellcheck disable=SC2034
    created=1
    trap 'rc=$?; if ((rc != 0 && created)); then echo "cloud.sh: start failed, deleting $name" >&2; remove_vm "$name"; fi' EXIT
    "$vmexec" create "$name" --purpose fuzz --machine-type "$machine" --boot-gb 100 \
      --hours "$(fuzz_vm_hours "$minutes")" --gcs
    "$vmexec" ship "$name" --repo "$repo"
    # Installs the build tools and rustup; `--version` in place of a build.
    "$vmexec" build "$name" -- --version
    # The status command runs on the VM.
    # shellcheck disable=SC2016
    "$vmexec" job "$name" start fuzz \
      --status-cmd 'cat /root/fuzz-out/finished 2>/dev/null || ls /root/fuzz-out 2>/dev/null | wc -l' -- \
      bash /opt/celestia-rs/scripts/fuzz/vm-run.sh $((minutes * 60))
    echo "started: the run ends in about $((minutes + 15)) min; then: cloud.sh collect $name, cloud.sh delete $name"
    ;;
  status)
    name_arg "${1:-}"
    "$vmexec" job "$1" status fuzz
    # This script runs on the VM.
    # shellcheck disable=SC2016
    "$vmexec" exec "$1" -- 'if [ -f /root/fuzz-out/finished ]; then echo "finished, exit status $(cat /root/fuzz-out/finished)"; elif [ -f /root/fuzz-out/started ]; then echo "fuzzing since $(date -u -d @"$(cat /root/fuzz-out/started)" +%H:%M) UTC"; else echo "installing the toolchain or getting the corpora"; fi; find /root/fuzz-out -path "*/artifacts/*" -type f 2>/dev/null | head -20'
    ;;
  collect)
    name_arg "${1:-}"
    name=$1
    shift
    parse "$@"
    outdir=${outdir:-$root/fuzz/cloud-results/$name}
    mkdir -p "$outdir"
    "$vmexec" exec "$name" --timeout 7200 -f "$here/vm-collect.sh"
    "$vmexec" fetch "$name" /root/fuzz-results.tgz "$outdir/fuzz-results.tgz"
    tar xzf "$outdir/fuzz-results.tgz" -C "$outdir"
    echo "results: $outdir/fuzz-out/summary.md, per target $outdir/fuzz-out/TARGET/{fuzz.log,metrics.json,artifacts/}"
    echo "corpora: $outdir/fuzz-merged/TARGET (also saved to gs://$bucket/fuzz-corpus/TARGET.tgz)"
    crashes=$(find "$outdir/fuzz-out" -path '*/artifacts/*' -type f | wc -l)
    echo "crash inputs: $crashes"
    ;;
  delete)
    name_arg "${1:-}"
    created_at=$("$gcloud" compute instances describe "$1" --project "$project" --zone "$zone" \
      --format='value(creationTimestamp)' 2>/dev/null || true)
    remove_vm "$1"
    if [[ -n $created_at ]]; then
      secs=$(($(date -u +%s) - $(date -u -d "$created_at" +%s)))
      awk -v s="$secs" -v r="$(fuzz_hourly_usd "${2:-n2-standard-32}")" \
        'BEGIN { printf "VM time: %.2f h", s / 3600; if (r != "") printf " (about %.2f USD at %s USD/h)", r * s / 3600, r; print "" }'
    fi
    left=$("$gcloud" compute instances list --project "$project" --filter="name=$1" --format='value(name)' 2>/dev/null || true)
    [[ -z $left ]] || { echo "cloud.sh: $1 still exists" >&2; exit 1; }
    echo "deleted $1 and gs://$bucket/vmexec/$1/"
    ;;
  help | -h | --help) usage ;;
  *) usage >&2; exit 2 ;;
esac
