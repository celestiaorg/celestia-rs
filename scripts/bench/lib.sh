# shellcheck shell=bash disable=SC2034 # constants are used by vm.sh and the workflow
# Pure helpers for the operator sync comparison (docs/benchmarks/operator-sync.md).
# Sourced by vm.sh (on the benchmark VM), by the operator-benchmark workflow
# and by test.sh. No function here touches the network or the cloud.

# Fixed comparison inputs. Changing any of them starts a new series.
# v11.x with lazy binary extraction and pruning (#8861, #8863); the tag is the
# corto pre-release name of the same commit, as no mainnet v11.0.1 tag exists yet.
BENCH_GO_TAG=v11.0.1-corto
BENCH_GO_COMMIT=474efba06c1b08899ed8b7153ca4e302c17b0ad5
BENCH_NODE_TAG=v0.36.0 # celestia-node built against celestia-app v11.0.0
BENCH_NODE_COMMIT=d5dfb21a0885622828e30e8e2daf50e5d1bb72b2
BENCH_GOLANG=go1.26.11 # go.mod of celestia-app v11.x
BENCH_GOLANG_SHA256=9849f4e04ee35303714e34fbc3ac8ab44ea3e448a95aa182f91e3b9b79c710ec
BENCH_GENESIS_URL=https://raw.githubusercontent.com/celestiaorg/networks/master/celestia/genesis.json
BENCH_GENESIS_SHA256=9727aac9bbfb021ce7fc695a92f901986421283a891b89e0af97bc9fad187793
BENCH_REF_RPCS=(https://rpc.celestia.pops.one https://celestia-rpc.polkachu.com)
# Seeds and peers built into celestia-rs (crates/tier-5-node/celestia-rs/src/networks.rs).
BENCH_SEEDS=acca7837e4eb5f9dc7f5a94ed1d82edda6931ff8@seed.celestia.pops.one:26656,12ad7c73c7e1f2460941326937a039139aa78884@celestia-mainnet-seed.itrocket.net:40656,975237ec35350f0643bce6618654cd1c76bf1dc0@consensus-full-seed-1.celestia-bootstrap.net:26656
BENCH_PEERS=d9bfa29e0cf9c4ce0cc9c26d98e5d97228f93b0b@65.109.88.38:12056,fc25a389790d9f1e8dc39496313e1e0fe2b138f7@135.181.138.95:2890,d513f98bb4f8859f94bde2efc6bf18d29f732c48@188.40.102.137:15656,ce99d7da2530f75d05880d13d9eda384d5a1afe4@peer.celestia.node75.org:23356
BENCH_BRIDGE_HEIGHTS=600
BENCH_BRIDGE_STRIDE=20
# The execution campaign replays the B1 recording with the Go tooling of the
# 2026-11-25 B1 run (docs/benchmarks/replay-and-node-benchmarks.md), at v11.0.0.
BENCH_EXEC_APP_VERSION=v11.0.0
BENCH_EXEC_CORE_VERSION=v0.42.8
BENCH_EXEC_GOTOOLCHAIN=go1.26.10
# Recovery schedule, from provisioning: both nodes start state sync together
# after 45 minutes, halt at the height expected after two hours, stay down
# for one hour and restart together. The app hash is checked at the height
# halfway through the downtime.
BENCH_RECOVERY_START_LEAD_S=2700
BENCH_RECOVERY_HALT_LEAD_S=7200
BENCH_RECOVERY_DOWNTIME_S=3600
# Upper-bound price per VM-hour (us-central1 list prices of 2026-11-26, as in
# scripts/bench/cloud.sh). Standard: n2-standard-8 $0.388472/h, 80 + 200 GB
# pd-balanced at $0.000136986/GiB-h, IPv4 $0.005/h, egress capped at 4 Mbit/s
# ($0.153/h). Local NVMe: n2-highcpu-32 $1.147136/h, 4 x 375 GiB local SSD at
# $0.000109589/GiB-h, 80 GB pd-balanced boot, IPv4 and the egress cap.
BENCH_USD_VM_H_STANDARD=0.58482808
BENCH_USD_VM_H_NVME=1.48047838

# bench_claim_driver STATE: cross-process test-and-set for a VM startup script.
# The guest agent can invoke the same metadata script concurrently at boot.
bench_claim_driver() { mkdir "$1/started" 2>/dev/null; }

# bench_valid KIND VALUE: strict format check for every external input.
bench_valid() {
  local peer='[0-9a-f]{40}@[A-Za-z0-9.-]{1,253}:[0-9]{1,5}'
  case $1 in
    campaign) [[ $2 =~ ^(genesis-prefix|state-sync|bridge|block-range|disk|execution|recovery)$ ]] ;;
    arm) [[ $2 =~ ^(custom|default|nofastnode)$ ]] ;;
    blocks) [[ $2 =~ ^[1-9][0-9]{0,3}$ ]] ;;
    long_blocks) [[ $2 =~ ^[1-9][0-9]{0,4}$ ]] ;;
    disk) [[ $2 =~ ^(pd|nvme)$ ]] ;;
    role) [[ $2 =~ ^(rs|go)$ ]] ;;
    height | trust_height) [[ $2 =~ ^[1-9][0-9]{0,7}$ ]] ;;
    pairs) [[ $2 =~ ^[1-3]$ ]] ;;
    minutes) [[ $2 =~ ^[1-9][0-9]{0,2}$ ]] ;;
    commit) [[ $2 =~ ^[0-9a-f]{40}$ ]] ;;
    run_id | deadline | epoch) [[ $2 =~ ^[0-9]{1,20}$ ]] ;;
    trust_hash) [[ $2 =~ ^[0-9A-F]{64}$ ]] ;;
    usd) [[ $2 =~ ^[0-9]{1,4}(\.[0-9]{1,2})?$ ]] ;;
    peers) [[ -z $2 || ($2 =~ ^$peer(,$peer){0,31}$) ]] ;;
    *) return 1 ;;
  esac
}

# bench_tip < polls: lines "elapsed local_height ref_height catching_up ...".
# A node is at tip when catching_up is false and it is within one block of
# the reference on two consecutive polls with advancing local heights.
# Prints "elapsed height" of the first such poll; fails if none.
bench_tip() {
  awk '
    function ok(l, r, c) { return l ~ /^[0-9]+$/ && r ~ /^[0-9]+$/ && c == "false" && (l - r <= 1 && r - l <= 1) }
    { q = ok($2, $3, $4)
      if (q && prev && $2 > pl) { print pt, pl; found = 1; exit }
      prev = q; pt = $1; pl = $2 }
    END { exit !found }'
}

# Compare the recorded snapshot heights after verifying both runs.
bench_pair_check() {
  if [[ ! $1 =~ ^[1-9][0-9]*$ || ! $2 =~ ^[1-9][0-9]*$ ]]; then echo discard:missing_snapshot; return 1; fi
  if [[ $1 != "$2" ]]; then echo discard:different_snapshots; return 1; fi
  echo valid
}

# bench_pair_verdict CAMPAIGN RUST_SUMMARY GO_SUMMARY: print one verdict even
# during an early collect, when one VM may not have published its summary yet.
bench_pair_verdict() {
  local campaign=$1 summary role=rs verdict
  local -a snapshots=()
  case $campaign in
    genesis-prefix) echo not_applicable; return 0 ;;
    state-sync | bridge | block-range) ;;
    *) echo discard:unknown_campaign; return 1 ;;
  esac
  for summary in "$2" "$3"; do
    if ! jq -se --arg role "$role" --arg campaign "$campaign" '
      length == 1 and (.[0] | .role == $role and .campaign == $campaign)
    ' "$summary" >/dev/null 2>&1; then
      echo discard:missing_or_invalid_summary; return 1
    fi
    if ! jq -e '.outcome == "ok"' "$summary" >/dev/null; then
      echo discard:incomplete_run; return 1
    fi
    if ! jq -e 'any(.verify[]?;
      .match == true and .chain_id == "celestia" and
      (.height | tostring | test("^[1-9][0-9]*$")) and
      (.local_block_id | type == "string" and test("^[0-9a-fA-F]{64}$")) and
      .local_block_id == .reference_block_id)' "$summary" >/dev/null 2>&1; then
      echo discard:unverified_tip; return 1
    fi
    snapshots+=("$(jq -r '.snapshot // empty' "$summary")")
    role=go
  done
  verdict=$(bench_pair_check "${snapshots[@]}") || { echo "$verdict"; return 1; }
  if [[ $campaign == bridge ]]; then
    verdict=$(jq -nr --slurpfile rs "$2" --slurpfile go "$3" \
      --argjson heights "$BENCH_BRIDGE_HEIGHTS" --argjson stride "$BENCH_BRIDGE_STRIDE" '
      def positive_height: type == "number" and . > 0 and . == floor;
      def complete:
        (.tail | positive_height) and (.start | positive_height) and (.end | positive_height) and
        .tail <= .start and .end == .start + $heights and
        .requests == (2 + $heights / $stride) and
        (.digest | type == "string" and test("^[0-9a-f]{64}$"));
      $rs[0].bridge as $r | $go[0].bridge as $g |
      if ([$r, $g] | all(.[]; complete) | not) then "discard:incomplete_bridge_receipt"
      elif [$r.tail, $r.start, $r.end] != [$g.tail, $g.start, $g.end] then "discard:different_da_ranges"
      elif $r != $g then "discard:different_workloads"
      else "valid" end') || { echo discard:incomplete_bridge_receipt; return 1; }
  fi
  if [[ $campaign == block-range ]]; then
    # Both nodes must cover the same scheduled window and stop at the same
    # committed height. A height gap is reported, never treated as equal.
    verdict=$(jq -nr --slurpfile rs "$2" --slurpfile go "$3" '
      def positive_height: type == "number" and . > 0 and . == floor;
      def complete:
        type == "object" and (.scheduled_start | positive_height) and (.blocks | positive_height) and
        (.entry_h | positive_height) and (.exit_h | positive_height) and (.final_app_height | positive_height) and
        .entry_h >= .scheduled_start and .exit_h >= .scheduled_start + .blocks;
      $rs[0].range as $r | $go[0].range as $g |
      if ([$r, $g] | all(.[]; complete) | not) then "discard:incomplete_range"
      elif [$r.scheduled_start, $r.blocks] != [$g.scheduled_start, $g.blocks] then "discard:different_range"
      elif $r.final_app_height != $g.final_app_height then
        "discard:different_final_heights:rs=\($r.final_app_height),go=\($g.final_app_height),diff=\($r.final_app_height - $g.final_app_height)"
      else "valid" end') || { echo discard:incomplete_range; return 1; }
  fi
  echo "$verdict"
  [[ $verdict == valid ]]
}

# bench_price CAMPAIGN PAIRS: "VMs hours usd_per_vm_hour total" for the
# operator-benchmark workflow, the upper bound if every VM runs to its
# lifetime. The execution campaign has one VM per pair (it runs both apps).
bench_price() {
  local vms hours rate
  bench_valid pairs "$2" || return 1
  case $1 in
    genesis-prefix | bridge) hours=3 vms=$((2 * $2)) rate=$BENCH_USD_VM_H_STANDARD ;;
    state-sync) hours=4 vms=$((2 * $2)) rate=$BENCH_USD_VM_H_STANDARD ;;
    execution) hours=4 vms=$2 rate=$BENCH_USD_VM_H_NVME ;;
    recovery) hours=5 vms=$((2 * $2)) rate=$BENCH_USD_VM_H_NVME ;;
    *) return 1 ;;
  esac
  awk -v n="$vms" -v h="$hours" -v r="$rate" 'BEGIN { printf "%d %d %.6f %.2f\n", n, h, r, n * h * r }'
}

# bench_price_ok TOTAL MAX_USD: the estimate is at most the ceiling.
bench_price_ok() {
  [[ $1 =~ ^[0-9]+(\.[0-9]+)?$ ]] && bench_valid usd "$2" && awk -v t="$1" -v m="$2" 'BEGIN { exit !(t <= m) }'
}

# bench_vm_names CAMPAIGN RUN_ID PAIRS: the workflow's instance names.
bench_vm_names() {
  local p names=()
  for ((p = 1; p <= $3; p++)); do
    if [[ $1 == execution ]]; then names+=("bench-$1-$2-p$p-both"); else names+=("bench-$1-$2-p$p-rs" "bench-$1-$2-p$p-go"); fi
  done
  echo "${names[*]}"
}

# bench_recovery_schedule NOW LATEST SPAN: "start_at halt_height restart_at
# check_height" from the provisioning time, the reference tip and the
# seconds the last 100 blocks took.
bench_recovery_schedule() {
  [[ $3 =~ ^[1-9][0-9]*$ ]] || return 1
  local halt=$(($2 + BENCH_RECOVERY_HALT_LEAD_S * 100 / $3))
  echo "$(($1 + BENCH_RECOVERY_START_LEAD_S)) $halt $(($1 + BENCH_RECOVERY_HALT_LEAD_S + BENCH_RECOVERY_DOWNTIME_S))" \
    "$((halt + BENCH_RECOVERY_DOWNTIME_S * 50 / $3))"
}

# bench_execution_json RESULTS_DIR: the headline metrics of both phase A
# replays (conformance/bench/run.sh writes replay-go.json and replay-rs.json).
bench_execution_json() {
  jq -nc --slurpfile go "$1/replay-go.json" --slurpfile rs "$1/replay-rs.json" '
    def pct: {p50_ms, p99_ms};
    def side: .summary | {heights, txs, heavy_blocks, max_block_bytes, app_hash_compared, app_hash_mismatches,
      exec_blocks_per_s, exec_txs_per_s, finalize_commit: (.finalize_commit | pct),
      prepare_heavy: (.prepare_heavy | pct), process_heavy: (.process_heavy | pct),
      prepare_light: (.prepare_light | pct), process_light: (.process_light | pct),
      checktx_new_tx_per_s: .checktx_new.tx_per_s, checktx_recheck_tx_per_s: .checktx_recheck.tx_per_s,
      end_memory, state_disk_mb};
    {go: ($go[0] | side), rs: ($rs[0] | side)}' 2>/dev/null
}

# bench_execution_verdict SUMMARY: valid only when both apps replayed the
# recording and matched every app hash.
bench_execution_verdict() {
  local v
  v=$(jq -nr --slurpfile s "$1" '$s[0] as $x |
    def ok: type == "object" and (.app_hash_compared | type == "number") and .app_hash_compared > 0 and .app_hash_mismatches == 0;
    if ($x | type) != "object" or $x.campaign != "execution" or $x.role != "both" then "discard:missing_or_invalid_summary"
    elif ($x.execution.rs | type) == "object" and ($x.execution.go | type) == "object" and
      ([$x.execution.rs, $x.execution.go] | all(ok) | not) then
      "discard:app_hash_mismatches:rs=\($x.execution.rs.app_hash_mismatches),go=\($x.execution.go.app_hash_mismatches)"
    elif $x.outcome != "ok" then "discard:incomplete_run"
    elif ([$x.execution.rs, $x.execution.go] | all(ok)) then "valid"
    else "discard:incomplete_run" end' 2>/dev/null) || v=discard:missing_or_invalid_summary
  echo "${v:-discard:missing_or_invalid_summary}"
  [[ $v == valid ]]
}

# bench_recovery_verdict RUST_SUMMARY GO_SUMMARY: one verdict for each phase
# of the recovery campaign, "sync=... at_tip=... downtime=... catchup=...".
# sync: both started within 10 s, verified their tip and restored the same
# snapshot. at_tip: both reached the tip below H and committed exactly H.
# downtime: both halted before the common restart time. catchup: both
# restarted within 10 s, not before that time, verified their tip and the
# app hash at the common check height. Later phases need valid earlier ones
# (except sync). Fails unless every phase is valid.
bench_recovery_verdict() {
  local summary role=rs verdict
  for summary in "$1" "$2"; do
    if ! jq -se --arg role "$role" 'length == 1 and (.[0] | .role == $role and .campaign == "recovery" and (.recovery | type == "object"))' \
      "$summary" >/dev/null 2>&1; then
      echo discard:missing_or_invalid_summary; return 1
    fi
    role=go
  done
  verdict=$(jq -nr --slurpfile rs "$1" --slurpfile go "$2" '
    def num: type == "number";
    def skew(a; b): (a - b) | fabs | floor;
    def tip: (.tip_s | num) and (.tip_h | num) and .verify.match == true and .verify.chain_id == "celestia";
    $rs[0].recovery as $r | $go[0].recovery as $g | $r.schedule as $s |
    def each(f; msg): if ($r | f | not) then "\(msg):rs" elif ($g | f | not) then "\(msg):go" else null end;
    if $s != $g.schedule or ($s | type) != "object" then [range(4) | "discard:different_schedule"] else
    (if ($r.sync.start_epoch | num | not) or ($g.sync.start_epoch | num | not) then "discard:missing"
     elif skew($r.sync.start_epoch; $g.sync.start_epoch) > 10 then "discard:start_skew:\(skew($r.sync.start_epoch; $g.sync.start_epoch))s"
     else (each(.sync | tip; "discard:unverified_tip") //
       (if ($r.sync.snapshot | num) and $r.sync.snapshot == $g.sync.snapshot then "valid" else "discard:different_snapshots" end)) end) as $sync |
    (each(.sync.tip_h | num and . < $s.halt_height; "discard:not_at_tip_before_halt") //
     (if [$r.at_tip.final_app_height, $g.at_tip.final_app_height] == [$s.halt_height, $s.halt_height] then "valid"
      else "discard:wrong_halt_height:rs=\($r.at_tip.final_app_height),go=\($g.at_tip.final_app_height)" end)) as $at |
    (if $at != "valid" then "discard:previous_phase"
     else each(.at_tip.halted_epoch | num and . < $s.restart_at; "discard:halted_late") // "valid" end) as $down |
    (if $down != "valid" then "discard:previous_phase"
     elif ($r.catchup.start_epoch | num | not) or ($g.catchup.start_epoch | num | not) then "discard:missing"
     elif skew($r.catchup.start_epoch; $g.catchup.start_epoch) > 10 then "discard:start_skew:\(skew($r.catchup.start_epoch; $g.catchup.start_epoch))s"
     else (each(.catchup.start_epoch >= $s.restart_at; "discard:early_restart") // each(.catchup | tip; "discard:unverified_tip") //
       each(.catchup.check | .match == true and .height == $s.check_height; "discard:app_hash_check") // "valid") end) as $catch |
    [$sync, $at, $down, $catch] end
    | "sync=\(.[0]) at_tip=\(.[1]) downtime=\(.[2]) catchup=\(.[3])"') || { echo discard:missing_or_invalid_summary; return 1; }
  echo "$verdict"
  [[ $verdict == "sync=valid at_tip=valid downtime=valid catchup=valid" ]]
}

# bench_chunk FILE PREFIX [SIZE] [MAX]: gzip and base64 FILE into PREFIX.0,
# PREFIX.1, ... of at most SIZE bytes each (guest attribute values are
# limited to 256 KiB). Prints the count; fails above MAX chunks.
bench_chunk() {
  local size=${3:-196608} max=${4:-8} n
  gzip -9c "$1" | base64 -w0 | split -d -a 3 -b "$size" - "$2.tmp."
  n=0
  for f in "$2".tmp.*; do mv "$f" "$2.$n"; n=$((n + 1)); done
  if ((n > max)); then rm -f "$2".*; echo "too many chunks: $n > $max" >&2; return 1; fi
  echo "$n"
}

# bench_unchunk COUNT PREFIX: inverse of bench_chunk, to stdout.
bench_unchunk() {
  local i
  for ((i = 0; i < $1; i++)); do cat "$2.$i"; done | base64 -d | gunzip
}

# bench_log_excerpt: stdin is a node log. Prints its first 200 lines, then
# later lines about state sync, snapshots, the light client, block sync or
# problems: the first 1500 and the last 1500 of them, with a marker between.
# A whole node log is too large to publish.
bench_log_excerpt() {
  awk 'NR <= 200 { print; next }
       tolower($0) ~ /snapshot|statesync|state sync|light|blocksync|block sync|chunk|seed|error|warn|panic|fatal/ {
         if (n < 1500) print; else tail[n % 1500] = $0
         n++
       }
       END {
         if (n > 3000) printf "... %d matching lines omitted ...\n", n - 3000
         for (i = (n > 3000 ? n - 1500 : 1500); i < n; i++) print tail[i % 1500]
       }'
}

# bench_toml_set FILE SECTION KEY VALUE: set KEY (VALUE is a TOML literal)
# in [SECTION] ("" = top level), appending the key or section if absent.
bench_toml_set() {
  local tmp
  tmp=$(mktemp)
  awk -v sec="$2" -v key="$3" -v val="$4" '
    BEGIN { in_sec = (sec == "") }
    function put() { if (in_sec && !done) { print key " = " val; done = 1 } }
    /^\[/ { put(); printf "%s", blank; blank = ""; in_sec = ($0 == "[" sec "]"); print; next }
    /^[[:space:]]*$/ { blank = blank $0 "\n"; next }
    { printf "%s", blank; blank = "" }
    in_sec && !done && $1 == key && $2 == "=" { print key " = " val; done = 1; next }
    { print }
    END { put(); printf "%s", blank; if (!done) printf "\n[%s]\n%s = %s\n", sec, key, val }
  ' "$1" >"$tmp" && cat "$tmp" >"$1"
  rm -f "$tmp"
}

# bench_peers NET_INFO_JSON [LIMIT]: persistent peers from a /net_info
# response, IPv4 and well-formed IDs only.
bench_peers() {
  jq -r --argjson n "${2:-20}" '[.result.peers[]
      | {id: .node_info.id, ip: .remote_ip, port: (.node_info.listen_addr | split(":") | last)}
      | select((.id | test("^[0-9a-f]{40}$")) and (.ip | test("^[0-9]{1,3}(\\.[0-9]{1,3}){3}$")) and (.port | test("^[0-9]{1,5}$")))
      | "\(.id)@\(.ip):\(.port)"][:$n] | join(",")' "$1"
}

# bench_max FILE COL: numeric maximum of a whitespace-separated column.
bench_max() {
  awk -v c="$2" '$c ~ /^[0-9]+(\.[0-9]+)?$/ && (!s || $c + 0 > m) { m = $c + 0; s = 1 } END { if (s) printf "%.0f\n", m }' "$1"
}

# bench_range_stats FILE: JSON statistics of a range-memory.tsv (columns
# uptime_s local_h mem_current_B rss_KiB cpu_usec anon_B file_B disk_used_B).
# Rows with a non-numeric field are skipped. Fails without a sample.
bench_range_stats() {
  jq -Rsc '
    def median: sort | length as $n | if $n % 2 == 1 then .[($n - 1) / 2] else (.[$n / 2 - 1] + .[$n / 2]) / 2 end;
    [split("\n")[] | select(test("^[0-9]")) | [splits("[ \t]+")]
      | select(length >= 8 and all(.[:8][]; test("^[0-9]+(\\.[0-9]+)?$"))) | map(tonumber)]
    | select(length > 0)
    | {entry_h: .[0][1], exit_h: .[-1][1], elapsed_s: ((.[-1][0] - .[0][0]) * 10 | round / 10),
       cpu_usec: (.[-1][4] - .[0][4]), samples: length,
       mem_peak_B: (map(.[2]) | max), mem_median_B: (map(.[2]) | median),
       rss_peak_KiB: (map(.[3]) | max), rss_median_KiB: (map(.[3]) | median),
       disk_used_peak_B: (map(.[7]) | max)}' "$1" | grep .
}

# bench_du_json FILE: lines "allocated_bytes apparent_bytes path" as a JSON array.
bench_du_json() {
  jq -Rnc '[inputs | split("\t") | select(length == 3 and (.[0] | test("^[0-9]+$")) and (.[1] | test("^[0-9]+$")))
    | {path: .[2], alloc_B: (.[0] | tonumber), apparent_B: (.[1] | tonumber)}]' "$1"
}

# bench_disk_verdict RUST_SUMMARY GO_SUMMARY: one verdict for each checkpoint
# of the disk campaign, "a=... b=... c=...". A checkpoint is valid when both
# nodes started within 10 s of each other, both verified it and both stopped
# at the same height. Runs before the header-based check left the block ID
# of the restored snapshot height empty; checkpoint a then counts as verified
# by the app hash in header a+1. While a block store still holds blocks from its restore
# point, the two nodes must also have restored the same snapshot. Fails
# unless every checkpoint is valid.
bench_disk_verdict() {
  local summary role=rs verdict
  for summary in "$1" "$2"; do
    if ! jq -se --arg role "$role" 'length == 1 and (.[0] | .role == $role and .campaign == "disk" and (.disk | type == "object"))' \
      "$summary" >/dev/null 2>&1; then
      echo discard:missing_or_invalid_summary; return 1
    fi
    role=go
  done
  verdict=$(jq -nr --slurpfile rs "$1" --slurpfile go "$2" '
    def snap: .snapshot | tostring | if test("^[1-9][0-9]*$") then tonumber else null end;
    ($rs[0].disk.node_start_epoch) as $ra | ($go[0].disk.node_start_epoch) as $ga |
    ([$rs[0], $go[0]] | map(snap)) as $snaps |
    [("a", "b", "c") as $n |
      ($rs[0].disk.checkpoints | map(select(.name == $n))[0]) as $r |
      ($go[0].disk.checkpoints | map(select(.name == $n))[0]) as $g |
      $n + "=" + (
        if ($ra | type) != "number" or ($ga | type) != "number" then "discard:missing_start_time"
        elif (($ra - $ga) | fabs) > 10 then "discard:start_skew:\(($ra - $ga) | fabs | floor)s"
        elif $r == null or $g == null then "discard:missing"
        elif ($r.height | type) != "number" or ($g.height | type) != "number" then "discard:missing"
        elif ([$r, $g] | all(.verified == true or
              ($n == "a" and (.app_hash_next | type == "string" and length > 0) and .app_hash_next == .reference_app_hash_next)) | not)
          then "discard:unverified"
        elif $r.height != $g.height then "discard:different_heights:rs=\($r.height),go=\($g.height)"
        elif $snaps[0] == $snaps[1] and $snaps[0] != null then "valid"
        elif ($snaps | all(. != null)) and ([$r.earliest_block, $g.earliest_block] | all(type == "number" and . > ($snaps | max) + 1)) then "valid"
        else "discard:different_snapshots" end)] | join(" ")') || { echo discard:missing_or_invalid_summary; return 1; }
  echo "$verdict"
  [[ $verdict == "a=valid b=valid c=valid" ]]
}

# bench_name_parts NAME: "role arm" of an instance name
# ...-p<N>[-<arm>]-<role>[-<YYYYMMDD>]. The arm is empty outside the disk campaign.
bench_name_parts() {
  local n=${1%-[0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]} role arm
  role=${n##*-}; arm=${n%-*}; arm=${arm##*-}
  [[ $arm =~ ^(custom|default|nofastnode)$ ]] || arm=''
  echo "$role $arm"
}
