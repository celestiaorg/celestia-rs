#!/usr/bin/env bash
# Tests receipt-seg.sh offline with a fake celestia-rs and a fake vmx-gcs.
# Needs bash, jq, gzip; no cloud or network access.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT
fails=0
eq() { if [[ $2 == "$3" ]]; then echo "ok   $1"; else echo "FAIL $1: want '$2' got '$3'"; fails=$((fails + 1)); fi; }
check() { local name=$1; shift; if "$@" >/dev/null 2>&1; then echo "ok   $name"; else echo "FAIL $name"; fails=$((fails + 1)); fi; }
refute() { local name=$1; shift; if "$@" >/dev/null 2>&1; then echo "FAIL $name"; fails=$((fails + 1)); else echo "ok   $name"; fi; }

mkdir -p "$t/bin"
# Fake celestia-rs: download-genesis writes a genesis; follow logs its
# arguments and writes a ledger that verifies every height from the home's
# saved height + 1 to --stop-at-height (FAKE_FAIL_AT: a mismatch there;
# FAKE_TRANSIENT file: exit 1 once without executing).
cat >"$t/bin/celestia-rs" <<'FAKE'
#!/usr/bin/env bash
cmd=$1; shift
declare -A a; snap=''
while (($#)); do
  case $1 in --snapshot) snap=$2; a[snapshot]=$2; shift 2 ;; --*) a[${1#--}]=${2:-}; shift 2 ;; *) shift ;; esac
done
home=${a[home]}
case $cmd in
  download-genesis) mkdir -p "$home/config"; echo "{\"chain\":\"${a[network]}\"}" >"$home/config/genesis.json"; exit 0 ;;
  follow) ;;
  *) exit 2 ;;
esac
echo "follow snapshot=${snap:-none} trust=${a[trust-hash]:-none} stop=${a[stop-at-height]} receipts=$(basename "${a[receipts]}") candidate=${a[receipt-candidate]} chain=${a[chain-id]} rpc=${a[rpc]}" >>"$FAKE_LOG"
r=${a[receipts]}; stop=${a[stop-at-height]}
[[ ! -e $r ]] || { echo "receipts file exists" >&2; exit 2; }
if [[ -e $FAKE_DIR/transient ]]; then
  rm "$FAKE_DIR/transient"; echo '{"data":{},"event":"run_start"}' >"$r"
  echo "no independent RPC witness retains snapshot height" >&2; exit 1
fi
if [[ -s $home/data/height ]]; then h=$(cat "$home/data/height"); elif [[ -n $snap ]]; then h=${a[snapshot-height]}; else h=0; fi
mkdir -p "$home/data"
{ echo '{"data":{},"event":"run_start"}'; echo "{\"data\":{\"anchor_height\":$h},\"event\":\"baseline\"}"; } >"$r"
((h == 0)) || echo "{\"data\":{\"height\":$h},\"event\":\"anchor_verified\"}" >>"$r"
first=$((h + 1))
while ((h < stop)); do
  h=$((h + 1))
  if [[ -n ${FAKE_FAIL_AT:-} && $h == "$FAKE_FAIL_AT" ]] || [[ -n ${FAKE_RPC_FAIL_AT:-} && $h == "$FAKE_RPC_FAIL_AT" ]]; then
    echo "{\"data\":{\"execution_error\":true,\"last_verified_height\":$((h - 1)),\"status\":\"failed\"},\"event\":\"run_end\"}" >>"$r"
    echo "$((h - 1))" >"$home/data/height"
    if [[ -n ${FAKE_FAIL_AT:-} ]]; then
      echo "ERROR MISMATCH field=app_hash" >&2
      echo "Error: state after block $((h - 1)) diverges from the network (app_hash)" >&2
    else
      echo "Error: fetch block $h: all RPC servers failed" >&2
      rm -f "$FAKE_DIR/rpc_once" 2>/dev/null
    fi
    exit 1
  fi
  echo "{\"data\":{\"executed_height\":$h},\"event\":\"height\"}" >>"$r"
done
echo "$h" >"$home/data/height"
echo "{\"data\":{\"first_execution_height\":$first,\"last_verified_height\":$h,\"status\":\"complete\"},\"event\":\"run_end\"}" >>"$r"
FAKE
cat >"$t/bin/vmx-gcs" <<'FAKE'
#!/usr/bin/env bash
case $1 in
  put) [[ ! -e $FAKE_DIR/gcs_down ]] || exit 1; mkdir -p "$(dirname "$FAKE_GCS/$3")"; cp "$2" "$FAKE_GCS/$3" ;;
  get) [[ -e $FAKE_GCS/$2 ]] && cp "$FAKE_GCS/$2" "$3" ;;
  *) exit 2 ;;
esac
FAKE
chmod +x "$t/bin/"*
export PATH="$t/bin:$PATH" FAKE_LOG=$t/follow.log FAKE_GCS=$t/gcs FAKE_DIR=$t
mkdir -p "$t/gcs/go-snapshots/1000/3"
echo '{"chunk_count":2}' >"$t/gcs/go-snapshots/1000/3/metadata.json"
echo c0 >"$t/gcs/go-snapshots/1000/3/0"; echo c1 >"$t/gcs/go-snapshots/1000/3/1"
cand=0123456789abcdef0123456789abcdef01234567
# seg [VAR=VALUE...] CHAIN START STOP
seg() {
  local vars=()
  while [[ ${1:-} == *=* ]]; do vars+=("$1"); shift; done
  env DATA="$t/data" BIN="$t/bin/celestia-rs" CANDIDATE=$cand CHUNK=100 UPLOAD_S=0 GCS_PREFIX=f18/test "${vars[@]}" bash "$here/receipt-seg.sh" "$@"
}
last_line() { tail -n1 "$FAKE_LOG"; }
nfollow() { wc -l <"$FAKE_LOG" | tr -d ' '; }

# --- argument checks ---------------------------------------------------------------
: >"$FAKE_LOG"
refute "rejects a short candidate"   env DATA="$t/data" BIN="$t/bin/celestia-rs" CANDIDATE=abc bash "$here/receipt-seg.sh" celestia 1000 1250
refute "rejects a missing trust hash" seg celestia 1000 1250
refute "rejects an unknown chain"    seg cosmoshub-4 0 10
eq     "no follow on bad arguments"  0 "$(nfollow)"

# --- mainnet segment from a Go checkpoint, in chunks ---------------------------------
: >"$FAKE_LOG"
seg TRUST_HASH=AB12 celestia 1000 1250 >"$t/run1.out" 2>&1 && rc=0 || rc=$?
eq     "segment completes"           0 "$rc"
eq     "three chunk runs"            3 "$(nfollow)"
check  "first run restores snapshot" grep -q "snapshot=$t/data/snap-1000 trust=AB12 stop=1100 " "$FAKE_LOG"
check  "snapshot chunks fetched"     test -s "$t/data/snap-1000/1000/3/1"
check  "later runs resume"           grep -q 'snapshot=none trust=none stop=1200 ' "$FAKE_LOG"
check  "last run stops at STOP"      grep -q 'stop=1250 receipts=0003-to-1250.jsonl' "$FAKE_LOG"
check  "candidate passed"            grep -q "candidate=$cand chain=celestia" "$FAKE_LOG"
check  "mainnet RPCs"                grep -q 'rpc=https://rpc.celestia.pops.one,' "$FAKE_LOG"
check  "genesis downloaded"          test -s "$t/data/celestia-1000/config/genesis.json"
check  "ledgers uploaded gzipped"    test -s "$t/gcs/f18/test/celestia-1000/0002-to-1200.jsonl.gz"
eq     "uploaded ledger intact"      "$(cat "$t/data/celestia-1000/receipts/0001-to-1100.jsonl")" "$(gzip -dc "$t/gcs/f18/test/celestia-1000/0001-to-1100.jsonl.gz")"
eq     "status complete"             complete "$(jq -r .state "$t/gcs/f18/test/celestia-1000/status.json")"
eq     "status last verified"        1250 "$(jq -r .last_verified "$t/gcs/f18/test/celestia-1000/status.json")"
eq     "status candidate"            "$cand" "$(jq -r .candidate "$t/gcs/f18/test/celestia-1000/status.json")"
check  "status binary digest"        grep -Eq '"binary_sha256": *"[0-9a-f]{64}"' "$t/gcs/f18/test/celestia-1000/status.json"

# A finished segment does nothing more when started again (job restart, boot).
: >"$FAKE_LOG"
seg TRUST_HASH=AB12 celestia 1000 1250 >/dev/null 2>&1 && rc=0 || rc=$?
eq     "finished segment exits 0"    0 "$rc"
eq     "finished segment no follow"  0 "$(nfollow)"

# --- a transient start error exits non-zero for a systemd restart, then resumes -----
rm -rf "$t/data/celestia-1000"; : >"$FAKE_LOG"; touch "$t/transient"
seg TRUST_HASH=AB12 celestia 1000 1250 >/dev/null 2>&1 && rc=0 || rc=$?
check  "transient error exits 1"     test "$rc" -eq 1
seg TRUST_HASH=AB12 celestia 1000 1250 >/dev/null 2>&1 && rc=0 || rc=$?
eq     "restart completes"           0 "$rc"
check  "restart restores snapshot"   grep -q 'snapshot=.*/snap-1000 trust=AB12 stop=1100 receipts=0002-to-1100.jsonl' "$FAKE_LOG"
check  "no ledger is overwritten"    test -s "$t/data/celestia-1000/receipts/0001-to-1100.jsonl"

# --- a mismatch stops the segment for good ---------------------------------------------
rm -rf "$t/data/celestia-1000"; : >"$FAKE_LOG"
seg FAKE_FAIL_AT=1150 TRUST_HASH=AB12 celestia 1000 1250 >"$t/fail.out" 2>&1 && rc=0 || rc=$?
eq     "mismatch exits 0 (no restart)" 0 "$rc"
eq     "status failed"               failed "$(jq -r .state "$t/gcs/f18/test/celestia-1000/status.json")"
check  "mismatch marks FAILED"       grep -Eq 'MISMATCH|diverges' "$t/data/celestia-1000/FAILED"
check  "failed ledger uploaded"      test -s "$t/gcs/f18/test/celestia-1000/0002-to-1200.jsonl.gz"
: >"$FAKE_LOG"
seg TRUST_HASH=AB12 celestia 1000 1250 >/dev/null 2>&1 && rc=0 || rc=$?
eq     "failed segment stays stopped" 0 "$(nfollow)"


# --- an RPC failure also ends "failed", but is retried, not a permanent stop -----------
rm -rf "$t/data/celestia-1000" "$t/gcs/f18/test/celestia-1000"; : >"$FAKE_LOG"
seg FAKE_RPC_FAIL_AT=1150 TRUST_HASH=AB12 celestia 1000 1250 >/dev/null 2>&1 && rc=0 || rc=$?
check  "rpc failure exits 1 (restart)" test "$rc" -eq 1
refute "rpc failure is not FAILED"   test -e "$t/data/celestia-1000/FAILED"
eq     "status stopped"              stopped "$(jq -r .state "$t/gcs/f18/test/celestia-1000/status.json")"
seg TRUST_HASH=AB12 celestia 1000 1250 >/dev/null 2>&1 && rc=0 || rc=$?
eq     "rpc failure then resumes"    0 "$rc"
eq     "resumed to complete"         complete "$(jq -r .state "$t/gcs/f18/test/celestia-1000/status.json")"

# --- an execution error that makes no progress stops after five attempts ---------------
rm -rf "$t/data/celestia-1000"; : >"$FAKE_LOG"
for _ in 1 2 3 4 5; do seg FAKE_RPC_FAIL_AT=1001 TRUST_HASH=AB12 celestia 1000 1250 >/dev/null 2>&1 || true; done
check  "stuck segment marked FAILED" grep -q 'no progress' "$t/data/celestia-1000/FAILED"
eq     "stuck status failed"         failed "$(jq -r .state "$t/gcs/f18/test/celestia-1000/status.json")"

# --- a failed upload is retried, and completion waits for every upload -----------------
rm -rf "$t/data/celestia-1000" "$t/gcs/f18/test/celestia-1000"; : >"$FAKE_LOG"; touch "$t/gcs_down"
seg TRUST_HASH=AB12 celestia 1000 1250 >/dev/null 2>&1 && rc=0 || rc=$?
check  "upload outage exits 1"       test "$rc" -eq 1
refute "nothing claims complete"     test -e "$t/gcs/f18/test/celestia-1000/status.json"
rm "$t/gcs_down"
seg TRUST_HASH=AB12 celestia 1000 1250 >/dev/null 2>&1 && rc=0 || rc=$?
eq     "after outage completes"      0 "$rc"
check  "first ledger uploaded later" test -s "$t/gcs/f18/test/celestia-1000/0001-to-1100.jsonl.gz"
check  "last ledger uploaded"        test -s "$t/gcs/f18/test/celestia-1000/0003-to-1250.jsonl.gz"
eq     "status complete after outage" complete "$(jq -r .state "$t/gcs/f18/test/celestia-1000/status.json")"

# --- Mocha from genesis -----------------------------------------------------------------
: >"$FAKE_LOG"
seg mocha-5 0 150 >/dev/null 2>&1 && rc=0 || rc=$?
eq     "mocha completes"             0 "$rc"
check  "mocha never uses a snapshot" grep -q 'snapshot=none trust=none stop=100 receipts=0001-to-100.jsonl' "$FAKE_LOG"
check  "mocha RPCs"                  grep -q 'chain=mocha-5 rpc=https://rpc-mocha.pops.one,' "$FAKE_LOG"
check  "mocha genesis"               grep -q mocha "$t/data/mocha-5-0/config/genesis.json"

((fails == 0)) && echo "all receipt-seg tests passed" || { echo "$fails failed"; exit 1; }
