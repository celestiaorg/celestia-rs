#!/usr/bin/env bash
# Runs on a VM of the F1.7 consensus volume run (scripts/fuzz/consensus-cloud.sh
# starts it as a vmexec job, after `vmexec build -- build --release --locked
# -p fuzz-diff`): checks the commit, installs the pinned Go toolchain, builds
# the Go oracle, runs this VM's shards (one `fuzz-diff --ops <op>` process
# each, JOBS at a time, none after the deadline), writes the VM's receipt and
# uploads the results to gs://BUCKET/consensus-fuzz/RUN/VM.tgz.
#
#   consensus-vm-run.sh --run RUN --vm VM --commit SHA --app-version A
#     --inputs N --shards-per-op S --vms V --vm-index I --jobs J --seed B
#     --deadline EPOCH_SECONDS
#
# Environment: CFUZZ_REPO (default /opt/celestia-rs), CFUZZ_OUT (default
# /root/cfuzz), CFUZZ_FUZZ_DIFF and CFUZZ_ORACLE (prebuilt binaries: skip the
# Go install and build, for tests), CFUZZ_GRACE (seconds, default 30, see
# shard()), CFUZZ_BUILD_INFO (`go version -m` output
# of CFUZZ_ORACLE, for tests), CFUZZ_NO_UPLOAD=1 (keep the results local).
set -uo pipefail
export HOME=${HOME:-/root}
# shellcheck disable=SC1091
[[ -f /root/.cargo/env ]] && . /root/.cargo/env
repo=${CFUZZ_REPO:-/opt/celestia-rs}
out=${CFUZZ_OUT:-/root/cfuzz}
# shellcheck source=scripts/fuzz/lib.sh
. "$repo/scripts/fuzz/lib.sh"
die() { echo "consensus-vm-run.sh: $*" >&2; mkdir -p "$out"; echo "setup failed: $*" >"$out/finished"; exit 2; }

while (($#)); do
  [[ $# -ge 2 ]] || die "$1 needs a value"
  case $1 in
    --run) run=$2 ;;
    --vm) vm=$2 ;;
    --commit) commit=$2 ;;
    --app-version) app=$2 ;;
    --inputs) inputs=$2 ;;
    --shards-per-op) per=$2 ;;
    --vms) vms=$2 ;;
    --vm-index) index=$2 ;;
    --jobs) jobs=$2 ;;
    --seed) seed=$2 ;;
    --deadline) deadline=$2 ;;
    *) die "unknown argument $1" ;;
  esac
  shift 2
done
for v in run vm commit app inputs per vms index jobs seed deadline; do
  [[ -n ${!v:-} ]] || die "--${v} is required"
done
[[ $commit =~ ^[0-9a-f]{40}$ ]] || die "bad commit"
for v in app inputs per vms index jobs seed deadline; do
  [[ ${!v} =~ ^[0-9]+$ ]] || die "--$v must be a whole number"
done

mkdir -p "$out/shards"
head=$(git -C "$repo" rev-parse HEAD)
[[ $head == "$commit" ]] || die "checkout is $head, not $commit"
clean=--clean
[[ -z $(git -C "$repo" status --porcelain --untracked-files=no) ]] || clean=''

fuzz_diff=${CFUZZ_FUZZ_DIFF:-$repo/target/release/fuzz-diff}
oracle=${CFUZZ_ORACLE:-$repo/target/fuzzoracle/fuzzoracle-v$app}
[[ -x $fuzz_diff ]] || die "no fuzz-diff at $fuzz_diff"
if [[ -z ${CFUZZ_ORACLE:-} ]]; then
  # The Go toolchain that go.mod pins, through Go's own verified toolchain
  # download (GOTOOLCHAIN), as the nightly's setup-go does.
  mod=$repo/conformance/fuzzoracle/v$app/go.mod
  pin=$(sed -n 's/^toolchain \(go[0-9.]*\)$/\1/p' "$mod")
  [[ -n $pin ]] || pin=go$(sed -n 's/^go \([0-9.]*\)$/\1/p' "$mod")
  command -v go >/dev/null || { apt-get -o DPkg::Lock::Timeout=600 -qq update && apt-get -o DPkg::Lock::Timeout=600 -qq install -y golang-go >/dev/null; } ||
    die "cannot install Go"
  export GOTOOLCHAIN=$pin GOFLAGS=-mod=mod GOPROXY=https://proxy.golang.org,direct
  mkdir -p "$(dirname "$oracle")"
  (cd "$repo/conformance/fuzzoracle/v$app" && go build -o "$oracle" .) >"$out/oracle-build.log" 2>&1 ||
    die "oracle build failed (see $out/oracle-build.log)"
fi
[[ -x $oracle ]] || die "no oracle at $oracle"
if [[ -n ${CFUZZ_BUILD_INFO:-} ]]; then
  cp "$CFUZZ_BUILD_INFO" "$out/build-info.txt"
else
  go version -m "$oracle" >"$out/build-info.txt" 2>&1
fi
[[ -s $out/build-info.txt ]] || die "no build info of $oracle"
export "FUZZ_ORACLE_V$app=$oracle"

ops=$(fuzz_consensus_ops "$repo/crates/fuzz-diff/nightly.sh")
# The longest shards first, so that the last ones to end are short.
fuzz_consensus_shards "$ops" "$per" "$inputs" "$seed" "$vms" "$index" |
  while read -r op k s n; do echo "$((n * $(fuzz_consensus_cost "$op"))) $op $k $s $n"; done |
  sort -k1,1nr -k3,3n | cut -d' ' -f2- >"$out/shards.txt"
date -u +%s >"$out/started"

# shard OP K SEED ITERS: one fuzz-diff process. `--max-secs` stops it
# between batches GRACE x 2 seconds before the deadline; a batch that hangs
# is killed GRACE seconds before it, with its process group (the Go oracle
# too), so the VM still writes and uploads its receipt (exit 124 / 137:
# status `timeout`).
grace=${CFUZZ_GRACE:-30}
shard() {
  local dir=$out/shards/$1-$2 left
  mkdir -p "$dir"
  printf '{"op":"%s","shard":%d,"seed":%d,"iters":%d,"app_version":%d}\n' "$1" "$2" "$3" "$4" "$app" >"$dir/meta.json"
  left=$((deadline - $(date -u +%s)))
  if ((left < 4 * grace)); then
    echo "deadline" >"$dir/skipped"
    return
  fi
  local rc=0 pid
  # `timeout` signals its whole process group, the Go oracle included. The
  # group is new (setsid; in a background job it does not fork, so its id is
  # $!), and is killed once more after the wait for anything left in it.
  setsid timeout --signal=TERM --kill-after="$grace" $((left - grace)) \
    "$fuzz_diff" --app-version "$app" --ops "$1" --iters "$4" --seed "$3" --max-secs $((left - 2 * grace)) \
    --findings "$dir/findings" >"$dir/out" 2>"$dir/err" &
  pid=$!
  wait "$pid" || rc=$?
  kill -KILL -- "-$pid" 2>/dev/null || true
  echo "$rc" >"$dir/exit"
}

running=0
while read -r op k s n; do
  shard "$op" "$k" "$s" "$n" &
  running=$((running + 1))
  if ((running >= jobs)); then
    wait -n || true
    running=$((running - 1))
  fi
done <"$out/shards.txt"
wait || true

# shellcheck disable=SC2086
python3 "$repo/scripts/quality/consensus_receipt.py" vm --vm "$vm" --run-dir "$out" --oracle "$oracle" \
  --build-info "$out/build-info.txt" --commit "$commit" $clean --app-version "$app" \
  --out "$out/receipt.json" || die "receipt failed"
tar czf "$out/result.tgz" -C "$out" receipt.json build-info.txt shards.txt shards
if [[ -z ${CFUZZ_NO_UPLOAD:-} ]]; then
  vmx-gcs put "$out/result.tgz" "consensus-fuzz/$run/$vm.tgz" || die "upload failed"
fi
echo "done $(jq -r '[.shards[] | .status] | group_by(.) | map("\(.[0])=\(length)") | join(" ")' "$out/receipt.json" 2>/dev/null)" >"$out/finished"
