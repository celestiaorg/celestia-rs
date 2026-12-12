#!/usr/bin/env bash
# F1.8 receipt replay worker: replays one chain segment with
# `celestia-rs follow --receipts` and uploads every ledger to the bucket.
# Runs as a `vmexec job --restart --boot` on a --gcs VM, so it must be safe
# to start any number of times:
#   receipt-seg.sh CHAIN START STOP
# CHAIN  celestia | mocha-5
# START  Go checkpoint height (go-snapshots/<START>/3/ in the bucket), or 0
#        to replay from genesis
# STOP   last height to execute; follow checks it against header STOP+1
# Environment:
#   CANDIDATE   full lowercase source commit of BIN (required)
#   TRUST_HASH  block ID at START, checked against two archives (START > 0)
#   BIN         celestia-rs binary (/opt/celestia-rs/target/release/celestia-rs)
#   DATA        work directory (/data); the home is DATA/CHAIN-START
#   GCS_PREFIX  bucket prefix for ledgers and status (f18-receipts/CANDIDATE)
#   RPC         comma-separated RPC servers (default: per chain, below)
#   CHUNK       heights per follow invocation (50000)
#   PREFETCH    follow --prefetch (24)
#   UPLOAD_S    seconds between uploads of the running ledger (600; 0: off)
# Each invocation writes a new ledger, receipts/NNNN-to-STOP.jsonl, and its
# output to logs/NNNN.log; no ledger is ever overwritten or deleted. A run
# whose output reports a MISMATCH (follow's app hash, results hash or receipt
# commitment check) stops the segment for good: the worker writes FAILED,
# exits 0 so systemd does not restart it, and status.json says "failed".
# follow also ends a ledger "failed" when the RPC servers give out, so any
# other error exits 1, and systemd restarts the job, which resumes the same
# home. Five runs in a row without progress also stop the segment for good.
# The worker reports "complete" only once every ledger is uploaded.
set -uo pipefail
CHAIN=${1:-} START=${2:-} STOP=${3:-}
BIN=${BIN:-/opt/celestia-rs/target/release/celestia-rs}
DATA=${DATA:-/data}
CHUNK=${CHUNK:-50000} PREFETCH=${PREFETCH:-24} UPLOAD_S=${UPLOAD_S:-600}
CANDIDATE=${CANDIDATE:-}
GCS_PREFIX=${GCS_PREFIX:-f18-receipts/$CANDIDATE}
die() { echo "receipt-seg: $*" >&2; exit 2; }
log() { echo "$(date -u +%FT%TZ) $*"; }

case $CHAIN in
  celestia) net=mainnet; rpc=https://rpc.celestia.pops.one,https://public-celestia-rpc.numia.xyz,https://celestia-mainnet-rpc.itrocket.net ;;
  mocha-5) net=mocha; rpc=https://rpc-mocha.pops.one,https://rpc.celestia-mocha.com ;;
  *) die "unknown chain '$CHAIN' (celestia or mocha-5)" ;;
esac
RPC=${RPC:-$rpc}
[[ $START =~ ^[0-9]+$ && $STOP =~ ^[1-9][0-9]*$ ]] && ((STOP > START)) || die "usage: receipt-seg.sh CHAIN START STOP (START < STOP)"
[[ $CANDIDATE =~ ^[0-9a-f]{40}$ ]] || die "CANDIDATE must be a full lowercase commit"
((START == 0)) || [[ ${TRUST_HASH:-} =~ ^[0-9A-Fa-f]{2,64}$ ]] || die "TRUST_HASH is required from a checkpoint"
[[ $CHUNK =~ ^[1-9][0-9]*$ ]] || die "CHUNK must be a positive number"

home=$DATA/$CHAIN-$START
rdir=$home/receipts
obj=$GCS_PREFIX/$CHAIN-$START
mkdir -p "$rdir" "$home/logs"

# Highest height any ledger verified: executed and checked against H+1, or a
# resumed anchor checked the same way.
last_verified() {
  local best=$START f h
  for f in "$rdir"/*.jsonl; do
    [[ -e $f ]] || continue
    h=$(grep -oE '"(executed_height|height)":[0-9]+' "$f" | grep -oE '[0-9]+$' | sort -n | tail -1)
    [[ -n $h ]] && ((h > best)) && best=$h
  done
  echo "$best"
}
# The status of a ledger's run_end record. Parse whole records: follow
# serializes keys in sorted order, so "data" comes before "event".
run_status() { grep '"run_end"' "$1" 2>/dev/null | jq -r 'select(.event == "run_end") | .data.status' 2>/dev/null | tail -1; }
# follow's messages for a divergence from the network, as opposed to RPC or
# I/O errors: compare_header logs MISMATCH and bails "diverges from the
# network"; the receipt recorder bails "commitment mismatch".
mismatch_in() { grep -Eq 'MISMATCH|diverges from the network|commitment mismatch' "$1" 2>/dev/null; }
bootstrapped() { grep -lq '"event":"baseline"' "$rdir"/*.jsonl 2>/dev/null; }
upload() { # ledger
  if gzip -c "$1" >"$1.gz.tmp" && vmx-gcs put "$1.gz.tmp" "$obj/$(basename "$1").gz"; then
    rm -f "$1.gz.tmp"
  else
    rm -f "$1.gz.tmp"; log "upload of $(basename "$1") failed; retried later"; return 1
  fi
}
# Upload every finished ledger not yet uploaded in its final form (marker
# file LEDGER.uploaded). Fails if any upload fails.
upload_pending() {
  local f rc=0
  for f in "$rdir"/*.jsonl; do
    [[ -e $f && ! -e $f.uploaded ]] || continue
    if upload "$f"; then touch "$f.uploaded"; else rc=1; fi
  done
  return "$rc"
}
put_status() { # state
  local s=$home/status.json
  jq -n --arg chain "$CHAIN" --argjson start "$START" --argjson stop "$STOP" --arg state "$1" \
    --argjson last "$(last_verified)" --arg candidate "$CANDIDATE" --arg sha "$bin_sha" \
    --arg host "$(hostname)" --arg time "$(date -u +%FT%TZ)" --arg rpc "$RPC" \
    '{chain:$chain,start:$start,stop:$stop,state:$state,last_verified:$last,candidate:$candidate,
      binary_sha256:$sha,rpc:$rpc,host:$host,time_utc:$time}' >"$s" && vmx-gcs put "$s" "$obj/status.json" ||
    log "status upload failed"
}
bin_sha=$(sha256sum "$BIN" | cut -d' ' -f1) || die "cannot read $BIN"

# A segment that already ended stays ended.
# Every ledger here is finished: no follow of this home is running.
finish() { # state: upload everything, then report the state
  upload_pending || { put_status stopped; exit 1; }
  put_status "$1"
}
fail() { # reason
  echo "$(date -u +%FT%TZ) $1" >"$home/FAILED"
  log "segment failed: $1"
  finish failed
  exit 0
}
if [[ -e $home/FAILED ]]; then log "segment failed earlier: $(cat "$home/FAILED")"; finish failed; exit 0; fi
if (($(last_verified) >= STOP)); then finish complete; log "segment complete at $STOP"; exit 0; fi
upload_pending || exit 1

[[ -s $home/config/genesis.json ]] || "$BIN" download-genesis --network "$net" --home "$home" || { log "download-genesis failed"; exit 1; }

snap_args=()
if ((START > 0)) && ! bootstrapped; then
  sd=$DATA/snap-$START
  mkdir -p "$sd/$START/3"
  vmx-gcs get "go-snapshots/$START/3/metadata.json" "$sd/meta.json" || { log "no checkpoint go-snapshots/$START/3"; exit 1; }
  n=$(jq -r .chunk_count "$sd/meta.json")
  for ((i = 0; i < n; i++)); do
    [[ -s $sd/$START/3/$i ]] || vmx-gcs get "go-snapshots/$START/3/$i" "$sd/$START/3/$i" || { log "chunk $i failed"; exit 1; }
  done
  snap_args=(--snapshot "$sd" --snapshot-height "$START" --trust-hash "$TRUST_HASH")
fi

child=''
stop_child() { [[ -z $child ]] || kill -INT "$child" 2>/dev/null; }
trap 'stop_child' TERM INT
uploader=''
trap '[[ -z $uploader ]] || kill "$uploader" 2>/dev/null' EXIT

while :; do
  from=$(last_verified)
  ((from >= STOP)) && break
  to=$(((from / CHUNK + 1) * CHUNK)); ((to > STOP)) && to=$STOP
  seq=$(($(find "$rdir" -maxdepth 1 -name '*.jsonl' | wc -l) + 1))
  ledger=$rdir/$(printf '%04d' "$seq")-to-$to.jsonl
  runlog=$home/logs/$(printf '%04d' "$seq").log
  [[ ! -e $ledger ]] || die "ledger $ledger exists"
  log "follow $CHAIN from $from to $to, ledger $(basename "$ledger")"
  put_status running
  if ((UPLOAD_S > 0)); then (while sleep "$UPLOAD_S"; do upload "$ledger"; done) & uploader=$!; fi
  "$BIN" follow --home "$home" --chain-id "$CHAIN" --rpc "$RPC" "${snap_args[@]}" \
    --stop-at-height "$to" --trust-period-hours 200000 --prefetch "$PREFETCH" \
    --receipts "$ledger" --receipt-candidate "$CANDIDATE" >>"$runlog" 2>&1 &
  child=$!
  # Copy follow's output to the job log while it runs; the run log is the
  # complete record that the checks below read.
  tail -n +1 -F --pid="$child" "$runlog" 2>/dev/null &
  wait "$child"; rc=$?
  # A signal interrupts `wait`; wait again for follow to write its run_end.
  kill -0 "$child" 2>/dev/null && { wait "$child"; rc=$?; }
  child=''
  [[ -z $uploader ]] || { kill "$uploader" 2>/dev/null; wait "$uploader" 2>/dev/null; uploader=''; }
  status=$(run_status "$ledger")
  log "follow exited $rc, status ${status:-none}, verified through $(last_verified)"
  if mismatch_in "$runlog"; then
    fail "$(basename "$ledger") rc=$rc: $(grep -Em1 'diverges from the network|commitment mismatch|MISMATCH' "$runlog")"
  fi
  if (($(last_verified) > from)); then
    rm -f "$home/noprogress"
  else
    n=$(($(cat "$home/noprogress" 2>/dev/null || echo 0) + 1))
    echo "$n" >"$home/noprogress"
    log "no progress from $from ($n in a row)"
    ((n < 5)) || fail "no progress from $from in 5 runs in a row; last $(basename "$runlog"): $(tail -n1 "$runlog")"
  fi
  if ((rc != 0)) || [[ $status != complete ]]; then upload_pending; put_status stopped; exit 1; fi
  upload_pending || { put_status stopped; exit 1; }
  ((START > 0)) && bootstrapped && snap_args=()
done
finish complete
log "segment complete at $STOP"
