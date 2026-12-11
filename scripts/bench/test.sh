#!/usr/bin/env bash
# Tests the pure helpers in scripts/bench/lib.sh and a dry run of vm.sh.
# Needs bash, jq, gzip, base64 and awk; no cloud access. CI runs it (ci.yml).
# shellcheck disable=SC2030,SC2031 # fixtures source vm.sh in subshells; it sets the same values
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=scripts/bench/lib.sh
. "$here/lib.sh"
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT
fails=0
check() { # check NAME COMMAND...: the command must succeed
  local name=$1; shift
  if "$@" >/dev/null 2>&1; then echo "ok   $name"; else echo "FAIL $name"; fails=$((fails + 1)); fi
}
refute() { # refute NAME COMMAND...: the command must fail
  local name=$1; shift
  if "$@" >/dev/null 2>&1; then echo "FAIL $name"; fails=$((fails + 1)); else echo "ok   $name"; fi
}
eq() { # eq NAME EXPECTED ACTUAL
  if [[ $2 == "$3" ]]; then echo "ok   $1"; else echo "FAIL $1: want '$2' got '$3'"; fails=$((fails + 1)); fi
}

# --- input validation ---------------------------------------------------------
check  "campaign ok"           bench_valid campaign state-sync
refute "campaign unknown"      bench_valid campaign state
refute "campaign injection"    bench_valid campaign 'bridge;id'
check  "height ok"             bench_valid height 10
refute "height zero"           bench_valid height 0
refute "height too long"       bench_valid height 123456789
refute "height newline"        bench_valid height $'10\n11'
check  "pairs ok"              bench_valid pairs 3
refute "pairs four"            bench_valid pairs 4
check  "commit ok"             bench_valid commit 58be8ae90d00518800df5506b3a1e988f009c1c6
refute "commit short"          bench_valid commit 58be8ae
refute "commit upper"          bench_valid commit 58BE8AE90D00518800DF5506B3A1E988F009C1C6
check  "run id ok"             bench_valid run_id 12345678901
refute "run id alpha"          bench_valid run_id 12a
check  "trust hash ok"         bench_valid trust_hash "$(printf 'A%.0s' {1..64})"
refute "trust hash short"      bench_valid trust_hash ABCD
check  "role ok"               bench_valid role go
refute "role other"            bench_valid role java
check  "minutes ok"            bench_valid minutes 60
refute "minutes big"           bench_valid minutes 1000
peer=0cd6b8188957d18e8326559ee59e86fad4bbc2c0@170.101.101.70:26656
check  "peers one"             bench_valid peers "$peer"
check  "peers hostname"        bench_valid peers "$peer,076c9cc9de3039819a98522aeea39e8c72b49682@peer.celestia.mainnet.dteam.tech:28656"
check  "peers empty"           bench_valid peers ""
refute "peers trailing comma"  bench_valid peers "$peer,"
refute "peers quote"           bench_valid peers "$peer\""
refute "peers space"           bench_valid peers "$peer x"
refute "peers too many"        bench_valid peers "$(printf "$peer,%.0s" {1..40})$peer"
refute "unknown kind"          bench_valid colour red

# --- tip rule: catching_up false, within one block, two polls, advancing ------
tip() { printf '%s\n' "$@" | bench_tip; }
refute "tip never"             tip "5 10 100 true" "10 50 100 true"
eq     "tip first qualifying"  "15 100" "$(tip '5 90 101 true' '10 99 101 false' '15 100 101 false' '20 101 101 false')"
eq     "tip waits for advance" "15 100" "$(tip '10 100 101 false' '15 100 101 false' '20 101 101 false' '25 102 102 false')"
refute "tip single poll"       tip "10 100 100 false" "15 101 103 false"
eq     "tip ahead by one"      "5 101" "$(tip '5 101 100 false' '10 102 101 false')"
refute "tip ahead by two"      tip "5 102 100 false" "10 103 101 false"
refute "tip catching up"       tip "5 100 100 true" "10 101 101 true"
refute "tip malformed breaks"  tip "5 100 100 false" "10 x 101 false" "15 101 101 false"
refute "tip empty reference"   tip "5 100 - false" "10 101 - false"

# --- pair validity ------------------------------------------------------------
eq     "pair same snapshot"    valid "$(bench_pair_check 16200000 16200000)"
eq     "pair different"        discard:different_snapshots "$(bench_pair_check 16200000 16198500 || true)"
eq     "pair missing"          discard:missing_snapshot "$(bench_pair_check '' 16200000 || true)"
refute "pair exits nonzero"    bench_pair_check 1 2

# Exercise collection against the summary.json format emitted by vm.sh.
rs="$t/rust-summary.json"; go="$t/go-summary.json"
jq -n --arg hash "$(printf 'A%.0s' {1..64})" '{
  role:"rs", campaign:"state-sync", outcome:"ok", snapshot:"16200000",
  verify:[{height:"16200099", match:true, chain_id:"celestia",
           local_block_id:$hash, reference_block_id:$hash}]
}' >"$rs"
jq '.role = "go"' "$rs" >"$go"
pair() { bench_pair_verdict "$1" "$rs" "$go"; }
eq "verified pair" valid "$(pair state-sync)"
jq '.outcome = "failed"' "$go" >"$t/failed"
eq "failed run with same snapshot" discard:incomplete_run "$(bench_pair_verdict state-sync "$rs" "$t/failed" || true)"
for invalid in '.verify = []' '.verify[0].match = false' '.verify[0].chain_id = "other"' \
  '.verify[0].local_block_id = ""' '.verify[0].reference_block_id = "different"'; do
  jq "$invalid" "$go" >"$t/unverified"
  eq "unverified tip ($invalid)" discard:unverified_tip "$(bench_pair_verdict state-sync "$rs" "$t/unverified" || true)"
done
jq '.snapshot = "16198500"' "$go" >"$t/different"
eq "verified different snapshots" discard:different_snapshots "$(bench_pair_verdict state-sync "$rs" "$t/different" || true)"
eq "pending collection" discard:missing_or_invalid_summary "$(bench_pair_verdict state-sync "$rs" "$t/absent" || true)"
printf '{' >"$t/partial"
refute "partial summary" bench_pair_verdict state-sync "$rs" "$t/partial"
refute "wrong role" bench_pair_verdict state-sync "$rs" "$rs"

jq --arg digest "$(printf 'a%.0s' {1..64})" '
  .campaign = "bridge" | .bridge = {tail:16200001, start:16200100, end:16200700, requests:32, digest:$digest}
' "$rs" >"$t/bridge"
cp "$t/bridge" "$rs"
jq '.role = "go"' "$rs" >"$go"
eq "same verified bridge work" valid "$(pair bridge)"
for invalid in 'del(.bridge)' '.bridge.requests = 31' '.bridge.end -= 1' '.bridge.digest = ""' \
  '.bridge.tail = (.bridge.start + 1)' '.bridge.start |= tostring'; do
  jq "$invalid" "$go" >"$t/incomplete"
  eq "incomplete bridge ($invalid)" discard:incomplete_bridge_receipt "$(bench_pair_verdict bridge "$rs" "$t/incomplete" || true)"
done
jq '.bridge.tail -= 1' "$go" >"$t/different"
eq "unequal DA range" discard:different_da_ranges "$(bench_pair_verdict bridge "$rs" "$t/different" || true)"
jq '.bridge.digest |= gsub("a"; "b")' "$go" >"$t/different"
eq "unequal share responses" discard:different_workloads "$(bench_pair_verdict bridge "$rs" "$t/different" || true)"
refute "bridge discard exits nonzero" bench_pair_verdict bridge "$rs" "$t/different"

# --- chunking into guest-attribute-sized values -------------------------------
head -c 300000 /dev/urandom >"$t/raw"
n=$(bench_chunk "$t/raw" "$t/c" 100000 8)
eq     "chunk count"           5 "$n"   # 300000 bytes gzip-incompressible, base64 ~400 KB
check  "chunk size bound"      test "$(wc -c <"$t/c.0")" -le 100000
bench_unchunk "$n" "$t/c" >"$t/back"
check  "chunk round trip"      cmp "$t/raw" "$t/back"

# --- log excerpt: what explains a slow or failed sync, small enough to publish
{
  echo "t0 INFO starting node"
  for i in $(seq 1 9000); do echo "t$i INFO p2p::switch: Added peer $i"; done
  echo "t9001 INFO statesync::syncer: Discovering snapshots discovery_time=15s"
  echo "t9002 ERROR light: verification failed"
  echo "t9003 INFO Snapshot restored height=16212000"
  for i in $(seq 1 9000); do echo "t$i INFO consensus: committed block"; done
} >"$t/node.log"
bench_log_excerpt <"$t/node.log" >"$t/excerpt"
check  "excerpt keeps start"     grep -q 'starting node' "$t/excerpt"
check  "excerpt keeps statesync" grep -q 'Discovering snapshots' "$t/excerpt"
check  "excerpt keeps errors"    grep -q 'verification failed' "$t/excerpt"
check  "excerpt keeps restore"   grep -q 'Snapshot restored height=16212000' "$t/excerpt"
check  "excerpt is small"        test "$(wc -l <"$t/excerpt")" -le 4000
# Many late matches must not evict the early ones that explain a long wait.
{
  for i in $(seq 1 300); do echo "t$i INFO p2p::switch: Added peer $i"; done
  echo "t301 ERROR p2p::pex::reactor: Couldn't connect to any seeds"
  for i in $(seq 1 9000); do echo "t$i INFO blocksync: applied block $i"; done
  echo "t9999 ERROR last problem"
} >"$t/node2.log"
bench_log_excerpt <"$t/node2.log" >"$t/excerpt2"
check  "excerpt keeps early match" grep -q "Couldn't connect to any seeds" "$t/excerpt2"
check  "excerpt keeps last match"  grep -q 'last problem' "$t/excerpt2"
check  "excerpt marks the gap"     grep -q 'matching lines omitted' "$t/excerpt2"
check  "excerpt 2 is small"        test "$(wc -l <"$t/excerpt2")" -le 4000
refute "chunk over limit"      bench_chunk "$t/raw" "$t/d" 100000 4
check  "chunk alphabet"        grep -qvE '[^A-Za-z0-9+/=]' "$t/c.0"

# --- TOML edits ---------------------------------------------------------------
printf 'pruning = "default"\n\n[p2p]\nseeds = ""\n\n[statesync]\nenable = false\n' >"$t/c.toml"
bench_toml_set "$t/c.toml" statesync enable true
bench_toml_set "$t/c.toml" p2p persistent_peers '"a@b:1"'
bench_toml_set "$t/c.toml" "" pruning '"custom"'
bench_toml_set "$t/c.toml" tx_index indexer '"null"'
eq "toml edit" $'pruning = "custom"\n\n[p2p]\nseeds = ""\npersistent_peers = "a@b:1"\n\n[statesync]\nenable = true\n\n[tx_index]\nindexer = "null"' "$(cat "$t/c.toml")"

# --- peers from /net_info -----------------------------------------------------
cat >"$t/net.json" <<EOF
{"result":{"peers":[
 {"node_info":{"id":"0cd6b8188957d18e8326559ee59e86fad4bbc2c0","listen_addr":"tcp://0.0.0.0:26656"},"remote_ip":"170.101.101.70"},
 {"node_info":{"id":"bad","listen_addr":"tcp://0.0.0.0:26656"},"remote_ip":"1.2.3.4"},
 {"node_info":{"id":"54280fb97e7dca08380106c8a3f4fb66ebb58b77","listen_addr":"92.42.111.49:36656"},"remote_ip":"92.42.111.49"},
 {"node_info":{"id":"6d661e1af1f53e7cd34664313df055dc40399795","listen_addr":"tcp://0.0.0.0:26656"},"remote_ip":"2001:db8::1"}]}}
EOF
eq "peers from net_info" "0cd6b8188957d18e8326559ee59e86fad4bbc2c0@170.101.101.70:26656,54280fb97e7dca08380106c8a3f4fb66ebb58b77@92.42.111.49:36656" "$(bench_peers "$t/net.json" 20)"
eq "peers limit" "0cd6b8188957d18e8326559ee59e86fad4bbc2c0@170.101.101.70:26656" "$(bench_peers "$t/net.json" 1)"

# --- column maximum -----------------------------------------------------------
printf '1 2 3\n4 9 1\n7 - 2\n' >"$t/p"
eq "max column"     9 "$(bench_max "$t/p" 2)"
eq "max empty"      "" "$(bench_max /dev/null 2)"

# --- vm.sh dry run: validates metadata and writes the plan, no cloud calls ----
for c in genesis-prefix state-sync bridge; do
  for r in rs go; do
    out=$(env BENCH_DRY_RUN="$t/dry-$c-$r" BENCH_META_campaign=$c BENCH_META_role=$r \
      BENCH_META_height=10 BENCH_META_rust_commit=58be8ae90d00518800df5506b3a1e988f009c1c6 \
      BENCH_META_bridge_start=16205000 BENCH_META_trust_height=16200000 BENCH_META_trust_hash="$(printf 'A%.0s' {1..64})" \
      BENCH_META_peers="$peer" BENCH_META_deadline=4102444800 \
      bash "$here/vm.sh" 2>&1) && rc=0 || rc=$?
    eq "dry run $c $r" 0 "$rc"
    [[ $rc == 0 ]] || printf '%s\n' "$out" | sed 's/^/     | /'
  done
done
check "dry run published"       test -s "$t/dry-state-sync-go/attrs/summary"
check "dry run go multiplexer"  grep -q 'make -C .*celestia-app build' "$t/dry-genesis-prefix-go/plan"
check "dry run rs state sync"   grep -q -- '--statesync-trust-height 16200000' "$t/dry-state-sync-rs/plan"
check "dry run same config"     cmp "$t/dry-state-sync-rs/data/home/config/config.toml" "$t/dry-state-sync-go/data/home/config/config.toml"
check "dry run cgroup slice"    grep -q -- '--slice=benchnode.slice' "$t/dry-state-sync-go/plan"
check "dry run summary outcome" jq -e '.outcome == "dry_run" and .campaign == "state-sync"' "$t/dry-state-sync-go/attrs/summary"
check "dry run rs bridge flags" grep -q -- '--bridge-rpc-listen 127.0.0.1:26658 --bridge-p2p-listen' "$t/dry-bridge-rs/plan"
check "dry run node pinned"     grep -q 'clone -q --depth 1 --branch v0.36.0 .*celestia-node' "$t/dry-bridge-go/plan"
check "dry run go bridge"       grep -q 'celestia bridge start .*--core.port 9090' "$t/dry-bridge-go/plan"
check "dry run DA floor"        grep -q 'SyncFromHeight = 16200001' "$t/dry-bridge-go/bridge-config.toml"
check "dry run bridge workload" jq -e '.workload == "share.GetShare(row=0,col=0) at tail and every 20 blocks" and .bridge == null' "$t/dry-bridge-go/attrs/summary"
check "dry run no bridge on consensus runs" bash -c "! grep -q -- '--bridge-' '$t/dry-state-sync-rs/plan'"
rc=0
env BENCH_DRY_RUN="$t/dry-bad" BENCH_META_campaign='state-sync;reboot' BENCH_META_role=go \
  bash "$here/vm.sh" >/dev/null 2>&1 || rc=$?
check "dry run rejects bad metadata" test "$rc" -ne 0

check "dry run enables bbr"     grep -q 'sysctl -w net.core.default_qdisc=fq net.ipv4.tcp_congestion_control=bbr' "$t/dry-state-sync-go/plan"
check "dry run rs enables bbr"  grep -q 'tcp_congestion_control=bbr' "$t/dry-state-sync-rs/plan"

# The ERR trap must not run in subshells: a failing command substitution or
# process substitution (a poll before the RPC is up, a tip not yet reached)
# once ran finish there and stopped the node.
mkdir -p "$t/trap"
rc=0
# shellcheck disable=SC2016
env BENCH_DRY_RUN="$t/trap" bash -c '
  . "$1/vm.sh"
  finish() { touch "$STATE/finish-ran"; }
  units=() height="" phase=sync reason="" outcome=""
  arm_err_trap
  printf "1.0 - 100 -\n" >"$STATE/polls.tsv"
  at_tip && exit 3
  if st=$(rpc http://127.0.0.1:1/status); then exit 4; fi
  exit 0' _ "$here" >/dev/null 2>&1 || rc=$?
check "trap quiet in subshells" test "$rc" -eq 0
check "trap did not run finish" test ! -e "$t/trap/finish-ran"
rc=0
# shellcheck disable=SC2016
env BENCH_DRY_RUN="$t/trap" bash -c '
  . "$1/vm.sh"
  finish() { touch "$STATE/finish-main"; }
  units=() height="" phase=sync reason="" outcome=""
  arm_err_trap
  false
  exit 0' _ "$here" >/dev/null 2>&1 || rc=$?
check "trap fires in main shell" test "$rc" -eq 1 -a -e "$t/trap/finish-main"

# GCE may start the metadata script concurrently. Exactly one process must
# claim the detached driver; a check followed by touch is racy here.
driver_claim_fixture() (
  STATE=$t/driver-claim
  mkdir -p "$STATE"
  for _ in {1..20}; do (bench_claim_driver "$STATE" && echo won) & done
  wait
)
driver_claim_fixture >"$t/claims"
eq "one startup driver wins" 1 "$(wc -l <"$t/claims")"

# Exercise the fixed-height runner, including JSON-RPC share validation and
# the head/tail checks. The mock advances on WaitForHeight like a live bridge.
bridge_fixture() (
  # shellcheck source=scripts/bench/vm.sh
  . "$here/vm.sh"
  STATE=$t/fixture-$1
  mkdir -p "$STATE"
  local fault=$1
  role=go bridge_tail=900 bridge_start=1000 t0=1 deadline=4102444800 da_token=fixture
  local fixture_share
  fixture_share=$(head -c 512 /dev/zero | base64 -w0)
  echo 999 >"$STATE/head"
  alive() { return 0; }
  poll() { return 0; }
  da_sample() { echo '1 100 20 30 40 50 60' >>"$STATE/da-memory.tsv"; }
  da_rpc() {
    local h
    case $1 in
      header.WaitForHeight)
        h=${2:1:-1}
        echo "$h" >"$STATE/head"
        printf '{"header":{"height":"%d"}}\n' "$h" ;;
      das.SamplingStats)
        read -r h <"$STATE/head"
        printf '{"is_running":true,"head_of_sampled_chain":%d}' "$h" ;;
      header.LocalHead)
        read -r h <"$STATE/head"
        if [[ $fault == late && $h == "$bridge_start" ]]; then h=$((h + 1)); fi
        printf '{"header":{"height":"%d"}}\n' "$h" ;;
      header.Tail)
        read -r h <"$STATE/head"
        local tail=$bridge_tail
        if [[ $fault == pruned && $h -gt $bridge_start ]]; then tail=$((tail + 1)); fi
        printf '{"header":{"height":"%d"}}\n' "$tail" ;;
      share.GetShare)
        if [[ $fault == malformed && $2 == '[1000,0,0]' ]]; then echo null; else jq -n --arg s "$fixture_share" '$s'; fi ;;
      *) return 1 ;;
    esac
  }
  da_window || return 1
  jq -e '.tail==900 and .start==1000 and .end==1600 and .requests==32' "$STATE/bridge.json" &&
    [[ $(awk '{print $1}' "$STATE/da-reads.tsv") == "$(printf '%s\n' 900; seq 1000 20 1600)" ]]
)
check "bridge serves same 32 reads across 600 heights" bridge_fixture matched
refute "bridge rejects missed start" bridge_fixture late
refute "bridge rejects tail moving in window" bridge_fixture pruned
refute "bridge rejects malformed share" bridge_fixture malformed

# --- block-range campaign: a fixed mainnet block window on both sides ---------
check  "campaign block-range"   bench_valid campaign block-range
check  "blocks ok"              bench_valid blocks 1000
refute "blocks zero"            bench_valid blocks 0
refute "blocks too many"        bench_valid blocks 100000
check  "disk pd"                bench_valid disk pd
check  "disk nvme"              bench_valid disk nvme
refute "disk other"             bench_valid disk 'nvme;id'

# range-memory.tsv: uptime_s local_h mem_current_B rss_KiB cpu_usec anon_B file_B disk_used_B
printf '%s\n' '# uptime_s local_h mem_current_B rss_KiB cpu_usec anon_B file_B disk_used_B' \
  '100.0 1000 400 40 5000000 1 2 900' '105.0 1002 600 60 6000000 1 2 950' \
  '110.0 - - - - - - -' '115.0 1006 500 50 7000000 1 2 980' '120.5 1010 300 30 8500000 1 2 990' >"$t/range.tsv"
eq "range stats" '{"entry_h":1000,"exit_h":1010,"elapsed_s":20.5,"cpu_usec":3500000,"samples":4,"mem_peak_B":600,"mem_median_B":450,"rss_peak_KiB":60,"rss_median_KiB":45,"disk_used_peak_B":990}' \
  "$(bench_range_stats "$t/range.tsv")"
refute "range stats empty" bench_range_stats /dev/null

# Pair verdicts for the block-range campaign.
jq -n --arg hash "$(printf 'A%.0s' {1..64})" '{
  role:"rs", campaign:"block-range", outcome:"ok", snapshot:"16200000",
  verify:[{height:"16200099", match:true, chain_id:"celestia", local_block_id:$hash, reference_block_id:$hash}],
  range:{scheduled_start:16201000, blocks:1000, entry_h:16201000, exit_h:16202000, final_app_height:16202000}
}' >"$rs"
jq '.role = "go"' "$rs" >"$go"
eq "block range same height" valid "$(pair block-range)"
jq '.range.final_app_height = 16202003' "$go" >"$t/higher"
eq "block range unequal final heights" "discard:different_final_heights:rs=16202000,go=16202003,diff=-3" \
  "$(bench_pair_verdict block-range "$rs" "$t/higher" || true)"
refute "block range unequal exits nonzero" bench_pair_verdict block-range "$rs" "$t/higher"
jq '.range.scheduled_start = 16200500' "$go" >"$t/other"
eq "block range different schedule" discard:different_range "$(bench_pair_verdict block-range "$rs" "$t/other" || true)"
for invalid in 'del(.range)' '.range.exit_h = 16201999' '.range.final_app_height = null' '.range.entry_h = 16200999'; do
  jq "$invalid" "$go" >"$t/incomplete"
  eq "incomplete range ($invalid)" discard:incomplete_range "$(bench_pair_verdict block-range "$rs" "$t/incomplete" || true)"
done
jq '.outcome = "failed" | .reason = "missed_range_start"' "$go" >"$t/failed"
eq "block range failed side" discard:incomplete_run "$(bench_pair_verdict block-range "$rs" "$t/failed" || true)"

block_range_dry() { # block_range_dry ROLE DIR [ENV...]
  local role=$1 dir=$2; shift 2
  env BENCH_DRY_RUN="$dir" BENCH_META_campaign=block-range BENCH_META_role="$role" \
    BENCH_META_height=10 BENCH_META_rust_commit=58be8ae90d00518800df5506b3a1e988f009c1c6 \
    BENCH_META_range_start=16205000 BENCH_META_range_blocks=1000 \
    BENCH_META_trust_height=16200000 BENCH_META_trust_hash="$(printf 'A%.0s' {1..64})" \
    BENCH_META_peers="$peer" BENCH_META_deadline=4102444800 "$@" bash "$here/vm.sh"
}
for r in rs go; do
  out=$(block_range_dry "$r" "$t/dry-block-range-$r" 2>&1) && rc=0 || rc=$?
  eq "dry run block-range $r" 0 "$rc"
  [[ $rc == 0 ]] || printf '%s\n' "$out" | sed 's/^/     | /'
  check "dry run block-range $r halt height" grep -qx 'halt-height = 16206001' "$t/dry-block-range-$r/data/home/config/app.toml"
  check "dry run block-range $r summary" jq -e '.campaign == "block-range" and .outcome == "dry_run" and
    .range.scheduled_start == 16205000 and .range.blocks == 1000 and .range.halt_height == 16206001 and
    .host.disk_layout == "pd" and (.host | has("cpu_model") and has("gfni") and has("sha_ni") and has("vcpus") and has("mem_KiB"))' \
    "$t/dry-block-range-$r/attrs/summary"
  check "dry run block-range $r keeps unit after halt" grep -q -- '-p RemainAfterExit=yes' "$t/dry-block-range-$r/plan"
done
check "dry run block-range same app config" cmp "$t/dry-block-range-rs/data/home/config/app.toml" "$t/dry-block-range-go/data/home/config/app.toml"
check "dry run block-range rs halt flag" grep -q -- '--halt-height 16206001' "$t/dry-block-range-rs/plan"
check "dry run block-range rs state sync" grep -q -- '--statesync-trust-height 16200000' "$t/dry-block-range-rs/plan"
check "dry run other campaigns keep units default" bash -c "! grep -q RemainAfterExit '$t/dry-state-sync-rs/plan' '$t/dry-bridge-go/plan'"
check "dry run other campaigns no halt height" bash -c "! grep -q halt-height '$t/dry-state-sync-go/data/home/config/app.toml'"
check "dry run default data disk" grep -qx 'mkfs.ext4 -q -m 0 /dev/disk/by-id/google-data' "$t/dry-state-sync-go/plan"
rc=0
block_range_dry go "$t/dry-block-range-bad" BENCH_META_range_start=16199000 >/dev/null 2>&1 || rc=$?
check "dry run rejects range before trust height" test "$rc" -ne 0

# Local NVMe SSDs: one is formatted directly, several are striped.
mkdir -p "$t/nvme4" "$t/nvme1"
touch "$t/nvme4/google-local-nvme-ssd-"{0,1,2,3} "$t/nvme1/google-local-nvme-ssd-0"
block_range_dry rs "$t/dry-nvme4" BENCH_META_disk=nvme BENCH_NVME_DIR="$t/nvme4" >/dev/null 2>&1 && rc=0 || rc=$?
eq "dry run nvme raid" 0 "$rc"
check "nvme raid0 of four" grep -q "mdadm --create /dev/md0 --level=0 --raid-devices=4 --run $t/nvme4/google-local-nvme-ssd-0 " "$t/dry-nvme4/plan"
check "nvme raid formatted" grep -q 'mkfs.ext4 -q -m 0 -E lazy_itable_init=0,lazy_journal_init=0 /dev/md0' "$t/dry-nvme4/plan"
check "nvme layout recorded" jq -e '.host.disk_layout == "nvme-raid0:4"' "$t/dry-nvme4/attrs/summary"
block_range_dry go "$t/dry-nvme1" BENCH_META_disk=nvme BENCH_NVME_DIR="$t/nvme1" >/dev/null 2>&1 && rc=0 || rc=$?
eq "dry run one nvme" 0 "$rc"
check "one nvme formatted directly" grep -q "mkfs.ext4 -q -m 0 -E lazy_itable_init=0,lazy_journal_init=0 $t/nvme1/google-local-nvme-ssd-0" "$t/dry-nvme1/plan"
check "one nvme no raid" bash -c "! grep -q mdadm '$t/dry-nvme1/plan'"
mkdir -p "$t/nvme0"
rc=0
block_range_dry go "$t/dry-nvme0" BENCH_META_disk=nvme BENCH_NVME_DIR="$t/nvme0" >/dev/null 2>&1 || rc=$?
check "no nvme device fails" test "$rc" -ne 0

# The window runner: a scripted chain advancing one block per poll.
range_fixture() (
  # shellcheck source=scripts/bench/vm.sh
  . "$here/vm.sh"
  STATE=$t/range-$1
  mkdir -p "$STATE"
  local fault=$1
  range_start=1000 range_blocks=20 t0=0 deadline=4102444800 units=(bench-node) role=go
  echo 990 >"$STATE/h"
  [[ $fault != late ]] || echo 1001 >"$STATE/h"
  sleep() { :; }
  mono() { cat "$STATE/h"; }
  alive() { return 0; }
  status() { :; }
  poll() {
    local h; read -r h <"$STATE/h"
    height=$h
    printf '%s %s %s false 1 1 1 1 900 1\n' "$h" "$h" "$h" >>"$STATE/polls.tsv"
    # The node halts before executing block 1021 (halt-height 1021).
    ((h >= 1020)) || echo $((h + 1)) >"$STATE/h"
  }
  range_sample() { echo "$(mono) $height 100 10 $((height * 1000)) 1 1 500" >>"$STATE/range-memory.tsv"; }
  node_app_height() { # "exited": the node left at its halt height before its RPC could be read
    case $fault in runaway) echo 1025 ;; exited) return 1 ;; *) cat "$STATE/h" ;; esac
  }
  node_halt_log_height() { [[ $fault == exited ]] && echo 1021; }
  node_halted() { [[ $fault != runaway ]]; }
  run() { printf '%s\n' "$*" >>"$STATE/plan"; }
  height=$(cat "$STATE/h")
  range_run || return 1
  jq -e '.scheduled_start == 1000 and .blocks == 20 and .entry_h == 1000 and .exit_h == 1020 and
    .final_app_height == (if $f == "runaway" then 1025 else 1020 end) and .halted == ($f != "runaway") and
    .retained_earliest == 900 and .retained_latest == 1020' --arg f "$fault" "$STATE/range.json" &&
    [[ $(awk '!/^#/ {print $2}' "$STATE/range-memory.tsv" | head -1) == 1000 ]] &&
    grep -q 'systemctl stop bench-node' "$STATE/plan"
)
check  "range window from H to H+N" range_fixture matched
check  "range records a missing halt" range_fixture runaway
check  "range recovers the height of an exited node" range_fixture exited
refute "range rejects a late node" range_fixture late

# --- disk campaign: checkpoints a (after restore), b and c on both sides -------
check  "campaign disk"          bench_valid campaign disk
check  "arm custom"             bench_valid arm custom
check  "arm default"            bench_valid arm default
check  "arm nofastnode"         bench_valid arm nofastnode
refute "arm other"              bench_valid arm 'custom;id'
check  "long blocks ok"         bench_valid long_blocks 30000
refute "long blocks too many"   bench_valid long_blocks 100000
refute "long blocks zero"       bench_valid long_blocks 0

eq "name parts bench"    "go custom" "$(bench_name_parts bench-disk-7-p1-custom-go)"
eq "name parts dated"    "rs default" "$(bench_name_parts rootulp-01k7abc-disk-p2-default-rs-20261130)"
eq "name parts no arm"   "go " "$(bench_name_parts bench-block-range-7-p1-go)"
eq "name parts run id"   "rs " "$(bench_name_parts bench-state-sync-20261130-p1-rs)"

printf '100\t90\thome\n40\t30\thome/data/application.db\n' >"$t/du.tsv"
eq "du json" '[{"path":"home","alloc_B":100,"apparent_B":90},{"path":"home/data/application.db","alloc_B":40,"apparent_B":30}]' "$(bench_du_json "$t/du.tsv")"
eq "du json empty" '[]' "$(bench_du_json /dev/null)"

# Per-checkpoint verdicts: a and b need the same snapshot, every checkpoint
# needs the same verified height, and the nodes must start together.
ck() { jq -nc --arg n "$1" --argjson h "$2" --argjson e "$3" '{name:$n, height:$h, verified:true, earliest_block:$e}'; }
jq -n --argjson cps "[$(ck a 16200000 16200001),$(ck b 16206000 16203001),$(ck c 16215000 16212001)]" \
  '{role:"rs", campaign:"disk", snapshot:"16200000", disk:{arm:"custom", node_start_epoch:1000.2, checkpoints:$cps}}' >"$rs"
jq '.role = "go" | .disk.node_start_epoch = 1001.0' "$rs" >"$go"
eq "disk all valid" "a=valid b=valid c=valid" "$(bench_disk_verdict "$rs" "$go")"
jq '.disk.checkpoints[2].height = 16215001' "$go" >"$t/d"
eq "disk height gap" "a=valid b=valid c=discard:different_heights:rs=16215000,go=16215001" "$(bench_disk_verdict "$rs" "$t/d" || true)"
refute "disk height gap exits nonzero" bench_disk_verdict "$rs" "$t/d"
jq '.disk.checkpoints[1].verified = false' "$go" >"$t/d"
eq "disk unverified" "a=valid b=discard:unverified c=valid" "$(bench_disk_verdict "$rs" "$t/d" || true)"
# Checkpoint a is the snapshot height: a state-synced block store starts one
# above it, so only the app hash in header a+1 can be compared.
jq '.disk.checkpoints[0] |= (.verified = false | .block_id = "" | .app_hash_next = "AA" | .reference_app_hash_next = "AA")' "$go" >"$t/d"
eq "disk restore verified by app hash" "a=valid b=valid c=valid" "$(bench_disk_verdict "$rs" "$t/d")"
jq '.disk.checkpoints[0] |= (.verified = false | .block_id = "" | .app_hash_next = "AA" | .reference_app_hash_next = "AB")' "$go" >"$t/d"
eq "disk restore app hash mismatch" "a=discard:unverified b=valid c=valid" "$(bench_disk_verdict "$rs" "$t/d" || true)"
jq '.disk.checkpoints[1] |= (.verified = false | .block_id = "" | .app_hash_next = "AA" | .reference_app_hash_next = "AA")' "$go" >"$t/d"
eq "disk later checkpoints need the block ID" "a=valid b=discard:unverified c=valid" "$(bench_disk_verdict "$rs" "$t/d" || true)"
jq 'del(.disk.checkpoints[2])' "$go" >"$t/d"
eq "disk missing checkpoint" "a=valid b=valid c=discard:missing" "$(bench_disk_verdict "$rs" "$t/d" || true)"
# Different snapshots: a differs in height; b still holds blocks from the
# restore point; c is comparable once both block stores were pruned past it.
jq '.snapshot = "16198500" | .disk.checkpoints[0] |= (.height = 16198500 | .earliest_block = 16198501) | .disk.checkpoints[1].earliest_block = 16198501' "$go" >"$t/d"
eq "disk different snapshots" "a=discard:different_heights:rs=16200000,go=16198500 b=discard:different_snapshots c=valid" "$(bench_disk_verdict "$rs" "$t/d" || true)"
jq '.disk.node_start_epoch = 1090' "$go" >"$t/d"
eq "disk start skew" "a=discard:start_skew:89s b=discard:start_skew:89s c=discard:start_skew:89s" "$(bench_disk_verdict "$rs" "$t/d" || true)"
eq "disk missing summary" "discard:missing_or_invalid_summary" "$(bench_disk_verdict "$rs" "$t/absent" || true)"
eq "disk wrong role" "discard:missing_or_invalid_summary" "$(bench_disk_verdict "$rs" "$rs" || true)"

disk_dry() { # disk_dry ROLE ARM DIR [ENV...]
  local role=$1 arm=$2 dir=$3; shift 3
  env BENCH_DRY_RUN="$dir" BENCH_META_campaign=disk BENCH_META_role="$role" BENCH_META_arm="$arm" \
    BENCH_META_height=10 BENCH_META_rust_commit=58be8ae90d00518800df5506b3a1e988f009c1c6 \
    BENCH_META_range_start=16205000 BENCH_META_disk_b_blocks=1000 BENCH_META_disk_blocks=10000 BENCH_META_start_at=4102444000 \
    BENCH_META_trust_height=16200000 BENCH_META_trust_hash="$(printf 'A%.0s' {1..64})" \
    BENCH_META_peers="$peer" BENCH_META_deadline=4102444800 "$@" bash "$here/vm.sh"
}
for r in rs go; do
  for a in custom default; do
    out=$(disk_dry "$r" "$a" "$t/dry-disk-$a-$r" 2>&1) && rc=0 || rc=$?
    eq "dry run disk $a $r" 0 "$rc"
    [[ $rc == 0 ]] || printf '%s\n' "$out" | sed 's/^/     | /'
  done
  # The first halt is at the trust height, below every snapshot: the node stops right after the restore.
  check "dry run disk $r first halt" grep -qx 'halt-height = 16200000' "$t/dry-disk-custom-$r/data/home/config/app.toml"
  check "dry run disk $r summary" jq -e '.campaign == "disk" and .disk.arm == "custom" and .disk.start_at == 4102444000 and
    .disk.schedule == {a: "restore", b: 16206000, c: 16215000} and .disk.checkpoints == []' "$t/dry-disk-custom-$r/attrs/summary"
  check "dry run disk $r compaction tool" grep -q 'install -m 755 .*bench-compact /usr/local/bin/bench-compact' "$t/dry-disk-custom-$r/plan"
  check "dry run disk $r custom pruning" grep -qx 'pruning = "custom"' "$t/dry-disk-custom-$r/data/home/config/app.toml"
  refute "dry run disk $r default pruning untouched" grep -qE '^(pruning|pruning-keep-recent|pruning-interval|min-retain-blocks) ' "$t/dry-disk-default-$r/data/home/config/app.toml"
  check "dry run disk $r default keeps snapshots off" grep -qx 'snapshot-interval = 0' "$t/dry-disk-default-$r/data/home/config/app.toml"
done
check "dry run disk rs halt flag" grep -q -- '--halt-height 16200000' "$t/dry-disk-custom-rs/plan"
check "dry run disk binary sizes" jq -e '.bin_size_B != null and .bin_stripped_B != null' "$t/dry-disk-custom-go/attrs/summary"
check "dry run pinned go commit" grep -q "clone -q --depth 1 --branch $BENCH_GO_TAG .*celestia-app" "$t/dry-disk-custom-go/plan"
check "dry run downloads retry" bash -c "grep 'curl -fsSL' '$t/dry-disk-custom-go/plan' | grep -v -- '--retry 5 --retry-all-errors' | (! grep -q .)"
check "dry run disk same app config" cmp "$t/dry-disk-custom-rs/data/home/config/app.toml" "$t/dry-disk-custom-go/data/home/config/app.toml"
disk_dry go nofastnode "$t/dry-disk-nofast" >/dev/null 2>&1 && rc=0 || rc=$?
eq "dry run disk nofastnode go" 0 "$rc"
check "dry run disk nofastnode key" grep -qx 'iavl-disable-fastnode = true' "$t/dry-disk-nofast/data/home/config/app.toml"
refute "dry run disk fastnode default elsewhere" grep -q iavl-disable-fastnode "$t/dry-disk-custom-go/data/home/config/app.toml"
refute "dry run disk nofastnode is go only" disk_dry rs nofastnode "$t/dry-disk-nofast-rs"
refute "dry run disk bad arm" disk_dry go 'x;y' "$t/dry-disk-badarm"
refute "dry run disk b after c" disk_dry go custom "$t/dry-disk-bad" BENCH_META_disk_b_blocks=10000

# The checkpoint runner against a scripted chain. The node restores snapshot
# 900, halts before 901 (halt-height 800 is below it), then before 1011 and
# 1041. Each checkpoint is verified after the next start; the last one after
# a start without a halt height.
disk_fixture() (
  # shellcheck source=scripts/bench/vm.sh
  . "$here/vm.sh"
  STATE=$t/disk-$1
  mkdir -p "$STATE"
  local fault=$1
  role=go arm=custom trust_height=800 range_start=1000 disk_b_blocks=10 disk_blocks=40 start_at=50 deadline=4102444800
  t0=0 units=() past_units=() node_base=(node) HOMEDIR=$STATE/home DATA=$STATE compact_tool=/usr/local/bin/bench-compact
  mkdir -p "$HOMEDIR/config" "$HOMEDIR/data/application.db"
  touch "$HOMEDIR/config/app.toml" "$HOMEDIR/data/application.db/CURRENT"
  echo 0 >"$STATE/h"; echo 40 >"$STATE/clock"; : >"$STATE/halted"
  [[ $fault != late ]] || echo 60 >"$STATE/clock"
  now() { cat "$STATE/clock"; }
  sleep() { echo $(($(cat "$STATE/clock") + 1)) >"$STATE/clock"; }
  mono() { cat "$STATE/clock"; }
  status() { :; }
  run() { printf '%s\n' "$*" >>"$STATE/plan"; }
  start_unit() { units+=("bench-$1"); echo "start $1 halt=$halt_height" >>"$STATE/plan"; : >"$STATE/halted"; echo x >>"$STATE/starts"; }
  DISK_SYNC_STALL_S=20
  put() { cp "$2" "$STATE/attr-$1"; }
  mkdir -p "$STATE/data.init"; echo init >"$STATE/data.init/priv_validator_state.json"
  poll() { # one block per poll; the node stops one below its halt height (or at the snapshot)
    local h; read -r h <"$STATE/h"
    if ((h == 0)) && [[ $fault == stuck && $(wc -l <"$STATE/starts") -lt 2 ]]; then h=0
    elif ((h == 0)) && [[ $fault == dead ]]; then h=0
    elif ((h == 0)); then h=900; elif ((halt_height == 0 || h + 1 < halt_height)); then h=$((h + 1)); fi
    echo "$h" >"$STATE/h"
    if ((halt_height != 0 && h + 1 >= halt_height)); then echo $((h + 1)) >"$STATE/halted"; height=-; else height=$h; fi
    [[ $fault != crash || $h -lt 1005 ]] || { height=-; : >"$STATE/halted"; echo dead >"$STATE/dead"; }
    printf '%s %s %s false 1 1 1 1 %s 1\n' "$h" "$height" "$h" "$((h > 1000 ? h - 100 : 901))" >>"$STATE/polls.tsv"
  }
  disk_unit_running() { [[ ! -s $STATE/halted && ! -e $STATE/dead ]]; }
  disk_halt_log_height() { [[ -s $STATE/halted ]] && echo "$halt_height"; } # the log names the configured height
  disk_snapshot_log_height() { [[ $fault == nosnapshot ]] || echo 900; }
  rpc() {
    case $1 in
      */status) printf '{"result":{"sync_info":{"latest_block_height":"%s","earliest_block_height":"901"}}}' "$(cat "$STATE/h")" ;;
      "$LOCAL"/block?height=900) echo '{"error":{"message":"height 900 is not available, lowest height is 901"}}' ;;
      "$LOCAL"/block*) [[ $fault == fork ]] && echo '{"result":{"block_id":{"hash":"FF"},"block":{"header":{"app_hash":"AA","last_block_id":{"hash":"FF"}}}}}' ||
        echo '{"result":{"block_id":{"hash":"EE"},"block":{"header":{"app_hash":"AA","last_block_id":{"hash":"EE"}}}}}' ;;
      */block*) echo '{"result":{"block_id":{"hash":"EE"},"block":{"header":{"app_hash":"AA","last_block_id":{"hash":"EE"}}}}}' ;;
      */abci_query*) local q=${1##*height=}; if ((q >= 950)); then echo '{"result":{"response":{"code":0}}}'; else echo '{"result":{"response":{"code":1}}}'; fi ;;
    esac
  }
  run_disk || { cat "$STATE/disk.json" 2>/dev/null; echo "reason=$reason"; return 1; }
  cat "$STATE/disk.json"
)
disk_fixture matched >"$t/disk.out" 2>&1 && rc=0 || rc=$?
eq "disk fixture runs" 0 "$rc"
[[ $rc == 0 ]] || sed 's/^/     | /' "$t/disk.out"
dj() { jq -e "$1" "$t/disk-matched/disk.json"; }
check "disk checkpoint heights" dj '[.checkpoints[] | [.name, .height]] == [["a",900],["b",1010],["c",1040]]'
check "disk checkpoints verified" dj 'all(.checkpoints[]; .verified == true and .block_id == "EE" and .app_hash_next == "AA")'
check "disk du per checkpoint" dj 'all(.checkpoints[]; (.du | map(.path) | index("home/data/application.db")) != null and (.fs_used_B | type == "number"))'
check "disk retained ranges" dj '.checkpoints[0].earliest_block == 901 and .checkpoints[1].earliest_block == 909 and .checkpoints[2].earliest_block == 939'
check "disk app versions" dj '.checkpoints[2].app_versions.earliest == 950 and .checkpoints[2].app_versions.latest >= 1041'
check "disk compaction at c only" dj '(.checkpoints[2].compacted.du | length > 0) and .checkpoints[0].compacted == null and .checkpoints[1].compacted == null'
check "disk compaction runs offline" grep -q 'bench-compact .*/home/data/application.db' "$t/disk-matched/plan"
check "disk start recorded" dj '.node_start_epoch >= 50 and .start_at == 50 and .bin_inside_home == false'
check "disk halts in order" bash -c "[[ \$(grep -o 'halt=[0-9]*' '$t/disk-matched/plan' | tr '\n' ' ') == 'halt=800 halt=1011 halt=1041 halt=0 ' ]]"
check "disk samples" grep -q '^[0-9]* [0-9-]* home ' "$t/disk-matched/disk-samples.tsv"
check "disk publishes checkpoints as they complete" jq -e '.checkpoints | length == 3' "$t/disk-matched/attr-disk"
refute "disk rejects a late start" disk_fixture late
# A state sync without progress is wiped and started again, a limited number of times.
disk_fixture stuck >"$t/stuck.out" 2>&1 && rc=0 || rc=$?
eq "disk retries a stalled state sync" 0 "$rc"
check "disk retry wipes the data" grep -q 'init' "$t/disk-stuck/home/data/priv_validator_state.json"
check "disk retry is recorded" jq -e '.sync_attempts == 2 and (.checkpoints | length == 3)' "$t/disk-stuck/disk.json"
# The start-skew check compares the attempt that produced checkpoint a.
check "disk retry start is recorded" jq -e '(.attempt_starts | length == 2) and .attempt_starts[0] < .attempt_starts[1] and .node_start_epoch == .attempt_starts[1]' "$t/disk-stuck/disk.json"
check "disk first attempt recorded" jq -e '.sync_attempts == 1' "$t/disk-matched/disk.json"
disk_fixture dead >"$t/dead.out" 2>&1 && rc=0 || rc=$?
check "disk gives up after six attempts" grep -q 'reason=stalled' "$t/dead.out"
eq "disk six starts" 6 "$(wc -l <"$t/disk-dead/starts" | tr -d ' ')"
disk_fixture nosnapshot >"$t/nosnap.out" 2>&1 || true
check "disk needs the restored height" grep -q 'reason=no_snapshot_height' "$t/nosnap.out"
disk_fixture crash >"$t/crash.out" 2>&1 && rc=0 || rc=$?
check "disk records a crash" test "$rc" -ne 0
check "disk crash reason" grep -q 'reason=service_exited' "$t/crash.out"
check "disk crash keeps checkpoint a" jq -se '.[0].checkpoints | length == 1 and .[0].name == "a"' <(grep -v '^reason=' "$t/crash.out")
disk_fixture fork >/dev/null 2>&1 || true
check "disk fork is unverified" jq -e 'all(.checkpoints[]; .verified == false)' "$t/disk-fork/disk.json"

# --- price ceiling: list-price VM-hours, refused above max_usd ------------------
check  "usd ok"                bench_valid usd 25
check  "usd cents"             bench_valid usd 12.50
refute "usd negative"          bench_valid usd -1
refute "usd injection"         bench_valid usd '25;id'
refute "usd empty"             bench_valid usd ''
# "VMs hours usd_per_vm_hour total": two n2-standard-8 with pd-balanced, or
# one n2-highcpu-32 with four local SSDs, for the campaign's lifetime.
eq "price state-sync"          "2 4 0.584828 4.68" "$(bench_price state-sync 1)"
eq "price bridge two pairs"    "4 3 0.584828 7.02" "$(bench_price bridge 2)"
eq "price genesis-prefix"      "2 3 0.584828 3.51" "$(bench_price genesis-prefix 1)"
eq "price execution"           "1 4 1.480478 5.92" "$(bench_price execution 1)"
eq "price recovery"            "2 5 1.480478 14.80" "$(bench_price recovery 1)"
eq "price recovery three"      "6 5 1.480478 44.41" "$(bench_price recovery 3)"
refute "price unknown campaign" bench_price disk 1
refute "price bad pairs"       bench_price recovery 4
check  "price under ceiling"   bench_price_ok 14.80 25
check  "price at ceiling"      bench_price_ok 25.00 25
refute "price over ceiling"    bench_price_ok 29.61 25
refute "price malformed"       bench_price_ok x 25
# Both new campaigns and one retry of each stay within $50.
check  "budget with a retry"   bench_price_ok "$(awk -v e="$(bench_price execution 1 | cut -d' ' -f4)" -v r="$(bench_price recovery 1 | cut -d' ' -f4)" 'BEGIN { printf "%.2f", 2 * (e + r) }')" 50

eq "names state-sync"          "bench-state-sync-9-p1-rs bench-state-sync-9-p1-go" "$(bench_vm_names state-sync 9 1)"
eq "names execution"           "bench-execution-9-p1-both bench-execution-9-p2-both" "$(bench_vm_names execution 9 2)"
eq "names recovery"            "bench-recovery-9-p1-rs bench-recovery-9-p1-go" "$(bench_vm_names recovery 9 1)"
eq "name parts execution"      "both " "$(bench_name_parts bench-execution-9-p1-both)"
check  "campaign execution"    bench_valid campaign execution
check  "campaign recovery"     bench_valid campaign recovery

# --- execution campaign: B1 phase A replay of one recorded chain, both apps ----
mkdir -p "$t/b1"
replay() { # replay MISMATCHES P50: an abci_bench result file
  jq -n --argjson m "$1" --argjson p "$2" '{summary: {heights: 511, txs: 386980, heavy_blocks: 25, max_block_bytes: 29600000,
    app_hash_compared: 511, app_hash_mismatches: $m, exec_blocks_per_s: 6.28, exec_txs_per_s: 4759.0,
    finalize_commit: {n: 511, p50_ms: $p, p99_ms: 458.0, mean_ms: 1}, prepare_heavy: {n: 75, p50_ms: 100.1, p99_ms: 163.0},
    process_heavy: {n: 75, p50_ms: 56.8, p99_ms: 96.5}, prepare_light: {n: 1458, p50_ms: 33.0, p99_ms: 37.3},
    process_light: {n: 1458, p50_ms: 32.4, p99_ms: 38.1}, checktx_new: {txs: 1, secs: 1, tx_per_s: 13288.0},
    checktx_recheck: {txs: 1, secs: 1, tx_per_s: 16755.0}, end_memory: {rss_mb: 1310, hwm_mb: 1634}, state_disk_mb: 307}, heights: []}'
}
replay 0 363.1 >"$t/b1/replay-go.json"
replay 0 153.4 >"$t/b1/replay-rs.json"
check "execution json" jq -e '.go.finalize_commit == {p50_ms: 363.1, p99_ms: 458.0} and .rs.finalize_commit.p50_ms == 153.4 and
  .rs.exec_txs_per_s == 4759.0 and .rs.prepare_heavy.p99_ms == 163.0 and .rs.process_light.p50_ms == 32.4 and
  .rs.checktx_new_tx_per_s == 13288.0 and .rs.checktx_recheck_tx_per_s == 16755.0 and .rs.end_memory.hwm_mb == 1634 and
  .rs.state_disk_mb == 307 and .rs.app_hash_mismatches == 0 and .rs.app_hash_compared == 511 and .rs.heights == 511' \
  <(bench_execution_json "$t/b1")
refute "execution json without results" bench_execution_json "$t/absent"
xs() { # xs OUTCOME RS_MISMATCHES GO_MISMATCHES: an execution summary
  jq -n --arg o "$1" --argjson r "$2" --argjson g "$3" '{role: "both", campaign: "execution", outcome: $o,
    execution: {rs: {app_hash_compared: 511, app_hash_mismatches: $r}, go: {app_hash_compared: 511, app_hash_mismatches: $g}}}' >"$t/xs.json"
  bench_execution_verdict "$t/xs.json"
}
eq "execution valid"           valid "$(xs ok 0 0)"
eq "execution mismatches"      "discard:app_hash_mismatches:rs=0,go=2" "$(xs failed 0 2 || true)"
refute "execution mismatch exits nonzero" xs failed 0 2
eq "execution failed run"      discard:incomplete_run "$(xs failed 0 0 || true)"
eq "execution missing summary" discard:missing_or_invalid_summary "$(bench_execution_verdict "$t/absent" || true)"
jq '.execution.go.app_hash_compared = 0' "$t/xs.json" >"$t/xs0.json"
eq "execution nothing compared" "discard:app_hash_mismatches:rs=0,go=0" "$(bench_execution_verdict "$t/xs0.json" || true)"

exec_dry() { # exec_dry DIR [ENV...]
  local dir=$1; shift
  env BENCH_DRY_RUN="$dir" BENCH_META_campaign=execution BENCH_META_role=both BENCH_META_height=10 \
    BENCH_META_rust_commit=58be8ae90d00518800df5506b3a1e988f009c1c6 BENCH_META_deadline=4102444800 \
    BENCH_META_disk=nvme BENCH_NVME_DIR="$t/nvme4" "$@" bash "$here/vm.sh"
}
out=$(exec_dry "$t/dry-exec" 2>&1) && rc=0 || rc=$?
eq "dry run execution" 0 "$rc"
[[ $rc == 0 ]] || printf '%s\n' "$out" | sed 's/^/     | /'
xp() { grep -q -- "$1" "$t/dry-exec/plan"; }
check "execution go tooling v11.0.0" xp 'APP_VERSION=v11.0.0 CORE_VERSION=v0.42.8 GOTOOLCHAIN=go1.26.10 .*conformance/devnet/build-bins.sh'
check "execution abci-recorder"      xp 'cargo build -q --release --locked -p abci-server --bin abci-recorder'
check "execution bench_load"         xp 'cargo build -q --release --locked -p celestia-rs --example bench_load'
check "execution abci_bench"         xp 'cargo build -q --release --locked -p devnet-conformance --example abci_bench'
check "execution default features"   grep -qE 'cargo build -q --release --locked -p celestia-rs$' "$t/dry-exec/plan"
check "execution records the chain"  xp 'conformance/bench/gen-chain.sh'
check "execution phase A only"       xp 'BENCH_PHASES=A .*conformance/bench/run.sh'
check "execution chain on the data disk" xp "BENCH_DIR=$t/dry-exec/data/b1 "
check "execution bounded by deadline" xp 'timeout --kill-after=60 [0-9]* .*gen-chain.sh'
check "execution nvme raid"          xp 'mdadm --create /dev/md0 --level=0 --raid-devices=4'
refute "execution starts no node"    xp 'systemd-run'
check "execution summary" jq -e '.campaign == "execution" and .role == "both" and .outcome == "dry_run" and
  (.execution | type == "object" and .app_version == "v11.0.0" and .core_version == "v0.42.8" and .phases == "A") and
  .host.disk_layout == "nvme-raid0:4" and (.host | has("cpu_flags"))' "$t/dry-exec/attrs/summary"
refute "execution needs role both"   exec_dry "$t/dry-exec-go" BENCH_META_role=go
refute "role both only for execution" block_range_dry both "$t/dry-both"

# --- recovery campaign: same-second state sync, common halt, downtime, catch-up ---
# 3 s blocks: H two hours ahead, restart one hour after H, check height halfway through the downtime.
eq "recovery schedule" "1795002700 16207400 1795010800 16208000" "$(bench_recovery_schedule 1795000000 16205000 300)"
refute "recovery schedule no block time" bench_recovery_schedule 1795000000 16205000 0
# The catch-up must fit before the 5 h VM publishes (40 min before deletion).
check "recovery fits the lifetime" test "$(($(bench_recovery_schedule 1795000000 16205000 300 | cut -d' ' -f3) + 2700))" -le "$((1795000000 + 5 * 3600 - 2400))"

rec() { # rec ROLE: a complete, valid recovery summary
  jq -n --arg role "$1" '{role: $role, campaign: "recovery", outcome: "ok", recovery: {
    schedule: {start_at: 1000, halt_height: 5000, restart_at: 9000, check_height: 5600},
    sync: {start_epoch: 1000, tip_s: 300, tip_h: 4000, snapshot: 3500, verify: {match: true, chain_id: "celestia"}},
    at_tip: {final_app_height: 5000, halted_epoch: 6000},
    catchup: {start_epoch: 9000, tip_s: 200, tip_h: 6200, verify: {match: true, chain_id: "celestia"}, check: {height: 5600, match: true}}}}'
}
rec rs >"$rs"
rec go | jq '.recovery.sync.start_epoch = 1001 | .recovery.catchup.start_epoch = 9001' >"$go"
rv() { jq "$1" "$go" >"$t/rv.json"; bench_recovery_verdict "$rs" "$t/rv.json"; }
eq "recovery valid" "sync=valid at_tip=valid downtime=valid catchup=valid" "$(bench_recovery_verdict "$rs" "$go")"
eq "recovery snapshots" "sync=discard:different_snapshots at_tip=valid downtime=valid catchup=valid" "$(rv '.recovery.sync.snapshot = 3400' || true)"
refute "recovery discard exits nonzero" rv '.recovery.sync.snapshot = 3400'
eq "recovery start skew" "sync=discard:start_skew:20s at_tip=valid downtime=valid catchup=valid" "$(rv '.recovery.sync.start_epoch = 1020' || true)"
eq "recovery unverified sync tip" "sync=discard:unverified_tip:go at_tip=valid downtime=valid catchup=valid" "$(rv '.recovery.sync.verify.match = false' || true)"
eq "recovery late tip" "sync=valid at_tip=discard:not_at_tip_before_halt:go downtime=discard:previous_phase catchup=discard:previous_phase" \
  "$(rv '.recovery.sync.tip_h = 5000' || true)"
eq "recovery halt height" "sync=valid at_tip=discard:wrong_halt_height:rs=5000,go=5001 downtime=discard:previous_phase catchup=discard:previous_phase" \
  "$(rv '.recovery.at_tip.final_app_height = 5001' || true)"
eq "recovery halted late" "sync=valid at_tip=valid downtime=discard:halted_late:go catchup=discard:previous_phase" "$(rv '.recovery.at_tip.halted_epoch = 9001' || true)"
eq "recovery restart skew" "sync=valid at_tip=valid downtime=valid catchup=discard:start_skew:30s" "$(rv '.recovery.catchup.start_epoch = 9030' || true)"
eq "recovery early restart" "sync=valid at_tip=valid downtime=valid catchup=discard:early_restart:go" "$(rv '.recovery.catchup.start_epoch = 8999' || true)"
eq "recovery unverified catch-up" "sync=valid at_tip=valid downtime=valid catchup=discard:unverified_tip:go" "$(rv '.recovery.catchup.verify.local_block_id = "x" | .recovery.catchup.verify.match = false' || true)"
eq "recovery app hash check" "sync=valid at_tip=valid downtime=valid catchup=discard:app_hash_check:go" "$(rv '.recovery.catchup.check.match = false' || true)"
eq "recovery missing catch-up" "sync=valid at_tip=valid downtime=valid catchup=discard:missing" "$(rv 'del(.recovery.catchup)' || true)"
eq "recovery different schedule" "sync=discard:different_schedule at_tip=discard:different_schedule downtime=discard:different_schedule catchup=discard:different_schedule" \
  "$(rv '.recovery.schedule.halt_height = 5001' || true)"
eq "recovery missing summary" discard:missing_or_invalid_summary "$(bench_recovery_verdict "$rs" "$t/absent" || true)"
eq "recovery wrong role" discard:missing_or_invalid_summary "$(bench_recovery_verdict "$rs" "$rs" || true)"

recovery_dry() { # recovery_dry ROLE DIR [ENV...]
  local role=$1 dir=$2; shift 2
  env BENCH_DRY_RUN="$dir" BENCH_META_campaign=recovery BENCH_META_role="$role" BENCH_META_height=10 \
    BENCH_META_rust_commit=58be8ae90d00518800df5506b3a1e988f009c1c6 \
    BENCH_META_trust_height=16200000 BENCH_META_trust_hash="$(printf 'A%.0s' {1..64})" \
    BENCH_META_start_at=4102400000 BENCH_META_halt_height=16207400 BENCH_META_restart_at=4102410000 BENCH_META_check_height=16208000 \
    BENCH_META_peers="$peer" BENCH_META_deadline=4102444800 BENCH_META_disk=nvme BENCH_NVME_DIR="$t/nvme4" "$@" bash "$here/vm.sh"
}
for r in rs go; do
  out=$(recovery_dry "$r" "$t/dry-recovery-$r" 2>&1) && rc=0 || rc=$?
  eq "dry run recovery $r" 0 "$rc"
  [[ $rc == 0 ]] || printf '%s\n' "$out" | sed 's/^/     | /'
  # The node commits H and stops before executing H+1.
  check "dry run recovery $r halt height" grep -qx 'halt-height = 16207401' "$t/dry-recovery-$r/data/home/config/app.toml"
  check "dry run recovery $r summary" jq -e '.campaign == "recovery" and .outcome == "dry_run" and
    .recovery.schedule == {start_at: 4102400000, halt_height: 16207400, restart_at: 4102410000, check_height: 16208000}' "$t/dry-recovery-$r/attrs/summary"
  check "dry run recovery $r keeps unit after halt" grep -q -- '-p RemainAfterExit=yes' "$t/dry-recovery-$r/plan"
  check "dry run recovery $r custom pruning" grep -qx 'min-retain-blocks = 3000' "$t/dry-recovery-$r/data/home/config/app.toml"
done
check "dry run recovery same config" cmp "$t/dry-recovery-rs/data/home/config/config.toml" "$t/dry-recovery-go/data/home/config/config.toml"
check "dry run recovery same app config" cmp "$t/dry-recovery-rs/data/home/config/app.toml" "$t/dry-recovery-go/data/home/config/app.toml"
check "dry run recovery rs flags" grep -q -- '--statesync-trust-height 16200000 .*--halt-height 16207401' "$t/dry-recovery-rs/plan"
check "dry run recovery go multiplexer" grep -q "clone -q --depth 1 --branch $BENCH_GO_TAG .*celestia-app" "$t/dry-recovery-go/plan"
refute "dry run recovery check before halt" recovery_dry go "$t/dry-recovery-bad1" BENCH_META_check_height=16207400
refute "dry run recovery restart before start" recovery_dry go "$t/dry-recovery-bad2" BENCH_META_restart_at=4102399999
refute "dry run recovery halt below trust" recovery_dry go "$t/dry-recovery-bad3" BENCH_META_halt_height=16199999

# The four phases against a scripted chain: restore at 4900 (one block below
# the reference), tip, halt before 5001, downtime, catch-up from 5000.
recovery_fixture() (
  # shellcheck source=scripts/bench/vm.sh
  . "$here/vm.sh"
  STATE=$t/recovery-$1
  mkdir -p "$STATE"
  local fault=$1
  role=rs start_at=100 halt_h=5000 halt_height=5001 restart_at=2000 check_h=5300 deadline=4102444800 trust_height=4000
  t0=0 units=() past_units=() HOMEDIR=$STATE/home DATA=$STATE
  node_base=(node --statesync-trust-height 4000 --halt-height 5001) node_cmd=("${node_base[@]}") node_plain=(node)
  mkdir -p "$HOMEDIR/config"
  printf '[statesync]\nenable = true\n' >"$HOMEDIR/config/config.toml"
  printf 'halt-height = 5001\n' >"$HOMEDIR/config/app.toml"
  echo 0 >"$STATE/h"; echo 50 >"$STATE/clock"; : >"$STATE/halted"
  [[ $fault != late ]] || echo 150 >"$STATE/clock"
  [[ $fault != slowhalt ]] || restart_at=500
  now() { cat "$STATE/clock"; }
  sleep() { echo $(($(cat "$STATE/clock") + ${1%.*})) >"$STATE/clock"; }
  mono() { cat "$STATE/clock"; }
  status() { :; }
  put() { cp "$2" "$STATE/attr-$1"; }
  run() { printf '%s\n' "$*" >>"$STATE/plan"; }
  alive() { return 0; }
  disk_unit_running() { return 0; }
  start_unit() { units+=("bench-$1"); shift; echo "start ${units[-1]} $*" >>"$STATE/plan"; now >"$STATE/started"; }
  unit_usage() { echo "${#units[0]}000 2000000"; }
  recovery_log_epoch() { case $1 in *Offering*) echo $(($(cat "$STATE/started") + 60)) ;; *restored*) echo $(($(cat "$STATE/started") + 90)) ;; esac; }
  disk_snapshot_log_height() { echo 4900; }
  disk_halt_log_height() { [[ -s $STATE/halted ]] && cat "$STATE/halted"; }
  node_app_height() { [[ $fault == rsexit ]] && return 1; cat "$STATE/h"; }
  poll() { # sync: 4900, +1 per poll to the halt; catch-up: +100 per poll to the reference
    local h ref; read -r h <"$STATE/h"
    ref=$(($(now) / 5 + 4880))
    if [[ ${units[-1]} == bench-node-sync ]]; then
      if ((h == 0)); then h=4900; [[ $fault != slow ]] || h=5000; elif ((h < halt_h)); then h=$((h + 1)); fi
      [[ $fault != overshoot ]] || ((h < halt_h)) || h=$((halt_h + 1))
      ((h < halt_h)) || [[ -s $STATE/halted ]] || echo "$halt_height" >"$STATE/halted"
      ((h > halt_h)) || ref=$((h + ($(now) < 1000 ? 0 : 1)))
    else
      ref=$((ref + 1000)); h=$((h + 100 > ref ? ref : h + 100))
    fi
    echo "$h" >"$STATE/h"; height=$h
    printf '%s %s %s false 1 %s 1 1 900 1\n' "$(now)" "$h" "$ref" "$((h % 7 + 10))" >>"$STATE/polls.tsv"
  }
  rpc() {
    case $1 in
      "$LOCAL"/status) printf '{"result":{"node_info":{"network":"celestia"},"sync_info":{"latest_block_height":"%s"}}}' "$(cat "$STATE/h")" ;;
      "$LOCAL"/block?height=5301) [[ $fault == fork ]] && echo '{"result":{"block":{"header":{"app_hash":"BB","last_block_id":{"hash":"EE"}}}}}' ||
        echo '{"result":{"block_id":{"hash":"EE"},"block":{"header":{"app_hash":"AA","last_block_id":{"hash":"EE"}}}}}' ;;
      *) echo '{"result":{"block_id":{"hash":"EE"},"block":{"header":{"app_hash":"AA","last_block_id":{"hash":"EE"}}}}}' ;;
    esac
  }
  run_recovery || { cat "$STATE/recovery.json" 2>/dev/null; echo "reason=$reason"; return 1; }
  cat "$STATE/recovery.json"
)
recovery_fixture matched >"$t/rec.out" 2>&1 && rc=0 || rc=$?
eq "recovery fixture runs" 0 "$rc"
[[ $rc == 0 ]] || sed 's/^/     | /' "$t/rec.out"
rj() { jq -e "$1" "$t/recovery-matched/recovery.json"; }
check "recovery sync phase" rj '.sync.start_epoch == 100 and .sync.tip_h < 5000 and .sync.snapshot == 4900 and
  .sync.discovery_s == 60 and .sync.restore_s == 30 and .sync.verify.match == true and .sync.mem_peak_B > 0 and .sync.cpu_usec == 2000000 and .sync.rss_peak_KiB == 11'
check "recovery halts at H" rj '.at_tip.final_app_height == 5000 and .at_tip.halt_log_height == 5001 and .at_tip.halted_epoch < 2000'
check "recovery restarts at the common time" rj '.catchup.start_epoch == 2000 and .catchup.from_height == 5000'
check "recovery catch-up tip" rj '.catchup.verify.match == true and .catchup.tip_h > 5000 and .catchup.blocks == .catchup.tip_h - 5000 and
  .catchup.blocks_per_s > 0 and .catchup.cpu_usec == 2000000'
check "recovery app hash at the common height" rj '.catchup.check == {height: 5300, block_id: "EE", reference_block_id: "EE", app_hash_next: "AA", reference_app_hash_next: "AA", match: true}'
check "recovery keeps the sync polls" test -s "$t/recovery-matched/polls-sync.tsv"
check "recovery catch-up without state sync" grep -qx 'enable = false' "$t/recovery-matched/home/config/config.toml"
check "recovery catch-up without halt" grep -qx 'halt-height = 0' "$t/recovery-matched/home/config/app.toml"
check "recovery catch-up command" grep -qx 'start bench-node-catchup node' "$t/recovery-matched/plan"
check "recovery stops the halted node" grep -q 'systemctl stop bench-node-sync' "$t/recovery-matched/plan"
check "recovery publishes phases" jq -e '.catchup.check.match == true' "$t/recovery-matched/attr-recovery"
recovery_fixture rsexit >/dev/null 2>&1 && rc=0 || rc=$?
eq "recovery height of an exited node" 0 "$rc"
check "recovery exited node at H" jq -e '.at_tip.final_app_height == 5000' "$t/recovery-rsexit/recovery.json"
recovery_fixture late >"$t/rec-late.out" 2>&1 || true
check "recovery rejects a late start" grep -q 'reason=missed_start_time' "$t/rec-late.out"
recovery_fixture slow >"$t/rec-slow.out" 2>&1 || true
check "recovery rejects a tip after H" grep -q 'reason=not_at_tip_before_halt' "$t/rec-slow.out"
recovery_fixture overshoot >"$t/rec-over.out" 2>&1 || true
check "recovery rejects a wrong halt" grep -q 'reason=wrong_halt_height' "$t/rec-over.out"
recovery_fixture slowhalt >"$t/rec-slowhalt.out" 2>&1 || true
check "recovery rejects a halt after the restart time" grep -q 'reason=halted_after_restart_time' "$t/rec-slowhalt.out"
recovery_fixture fork >"$t/rec-fork.out" 2>&1 || true
check "recovery reports an app hash mismatch" grep -q 'reason=app_hash_check_mismatch' "$t/rec-fork.out"
check "recovery keeps the failed check" jq -e '.catchup.check.match == false' "$t/recovery-fork/recovery.json"

# --- the workflow's input and price gate (bench job), run locally ---------------
awk '/- name: Validate inputs/ {f = 1; next} f && /run: \|/ {r = 1; next} r && /^      - / {exit} r {sub(/^          /, ""); print}' \
  "$here/../../.github/workflows/operator-benchmark.yml" >"$t/validate.sh"
validate() { # validate ACTION CAMPAIGN PAIRS MAX_USD: the step with a fresh GITHUB_ENV and summary
  : >"$t/gh-env"; : >"$t/gh-summary"
  (cd "$here/../.." && env ACTION="$1" CAMPAIGN="$2" PAIRS="$3" MAX_USD="$4" HEIGHT=10 RUN_ID=77 EXTRA_PEERS='' \
    RUST_COMMIT=58be8ae90d00518800df5506b3a1e988f009c1c6 GITHUB_ENV="$t/gh-env" GITHUB_STEP_SUMMARY="$t/gh-summary" bash "$t/validate.sh")
}
check  "workflow step extracted"        grep -q 'bench_price' "$t/validate.sh"
check  "workflow recovery within budget" validate provision recovery 1 25
check  "workflow recovery names"        grep -qx 'VM_NAMES=bench-recovery-77-p1-rs bench-recovery-77-p1-go' "$t/gh-env"
check  "workflow recovery lifetime"     grep -qx 'VM_HOURS=5' "$t/gh-env"
check  "workflow prints the price"      grep -qF "Upper-bound price: \$14.80 for 2 VM(s) x 5 h" "$t/gh-summary"
refute "workflow refuses over budget"   validate provision recovery 2 25
check  "workflow says why"              grep -qF "Refusing: \$29.61 exceeds max_usd \$25" "$t/gh-summary"
refute "workflow preflight over budget" validate preflight recovery 2 25
check  "workflow collect not priced"    validate collect recovery 2 25
check  "workflow execution one VM"      validate provision execution 1 25
check  "workflow execution names"       grep -qx 'VM_NAMES=bench-execution-77-p1-both' "$t/gh-env"
check  "workflow existing campaign"     validate provision state-sync 3 25
check  "workflow state-sync names"      grep -qx 'VM_NAMES=bench-state-sync-77-p1-rs bench-state-sync-77-p1-go bench-state-sync-77-p2-rs bench-state-sync-77-p2-go bench-state-sync-77-p3-rs bench-state-sync-77-p3-go' "$t/gh-env"
refute "workflow bad max_usd"           validate provision recovery 1 '25;id'
refute "workflow four pairs"            validate provision recovery 4 100

# The local dispatcher and the report have their own tests.
bash "$here/cloud-test.sh" || fails=$((fails + 1))
python3 -m unittest discover -s "$here" -p 'test_*.py' || fails=$((fails + 1))

[[ $fails == 0 ]] || { echo "$fails failed"; exit 1; }
echo "all passed"
