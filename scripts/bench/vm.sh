#!/usr/bin/env bash
# Unattended VM-side run of one side of the operator sync comparison
# (docs/benchmarks/operator-sync.md). The operator-benchmark workflow passes
# lib.sh + this file as the startup script and the run inputs as bench-*
# instance metadata. The instance name ends in -rs or -go. Progress, the
# summary and compressed raw data go to guest attributes in namespace
# "bench", which the workflow's collect mode reads.
#
#   BENCH_DRY_RUN=DIR bash scripts/bench/vm.sh   # inputs from BENCH_META_<key>;
#   commands are written to DIR/plan and attributes to DIR/attrs instead.
set -Eeuo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=scripts/bench/lib.sh
declare -F bench_valid >/dev/null || . "$here/lib.sh"

DRY=${BENCH_DRY_RUN:-}
STATE=${DRY:-/var/lib/bench}
DATA=${DRY:+$DRY/data}
DATA=${DATA:-/data}
HOMEDIR=$DATA/home
MD=http://metadata.google.internal/computeMetadata/v1/instance
LOCAL=http://127.0.0.1:26657
SLICE=/sys/fs/cgroup/benchnode.slice
EGRESS_CAP=4mbit # bounds egress charges; see the price table in the workflow

meta() { # meta KEY: instance attribute bench-KEY (or BENCH_META_KEY in a dry run)
  if [[ -n $DRY ]]; then local v="BENCH_META_${1//-/_}"; printf '%s' "${!v:-}"; return; fi
  curl -fsS -m 10 -H Metadata-Flavor:Google "$MD/attributes/bench-$1" 2>/dev/null || true
}
run() { if [[ -n $DRY ]]; then printf '%s\n' "$*" >>"$STATE/plan"; else "$@"; fi; }
as_bench() { run runuser -u bench -- env HOME="$DATA/userhome" "$@"; }
now() { date +%s; }
mono() { awk '{print $1}' /proc/uptime; }
put() { # put KEY FILE: one guest attribute; the API allows ~10 writes a minute
  if [[ -n $DRY ]]; then mkdir -p "$STATE/attrs" && cp "$2" "$STATE/attrs/$1"; return; fi
  curl -fsS -m 30 -X PUT --data-binary "@$2" -H Metadata-Flavor:Google \
    "$MD/guest-attributes/bench/$1" >/dev/null || echo "guest attribute $1 not written" >&2
  sleep 7
}
last_status=0
status() { # status PHASE [force]: progress line, published at most every 5 minutes
  phase=$1
  printf '%s %s height=%s\n' "$(date -u +%FT%TZ)" "$phase" "${height:-}" | tee -a "$STATE/status.log" >"$STATE/status"
  if [[ ${2:-} == force ]] || (($(now) - last_status >= 300)); then last_status=$(now); put status "$STATE/status"; fi
}

# --- inputs -----------------------------------------------------------------
read_inputs() {
  campaign=$(meta campaign); height_target=$(meta height); rust_commit=$(meta rust-commit)
  trust_height=$(meta trust-height); trust_hash=$(meta trust-hash); peers=$(meta peers); deadline=$(meta deadline)
  if [[ -n $DRY ]]; then role=$(meta role); arm=$(meta arm); name=bench-dry-${arm:+$arm-}$role; else
    name=$(curl -fsS -m 10 -H Metadata-Flavor:Google "$MD/name")
    read -r role arm < <(bench_name_parts "$name")
  fi
  if ! { bench_valid campaign "$campaign" && bench_valid height "$height_target" &&
    bench_valid commit "$rust_commit" && bench_valid peers "$peers" && bench_valid deadline "$deadline"; }; then
    echo "invalid bench-* metadata" >&2; return 1
  fi
  # The execution campaign runs both apps on one VM; every other VM runs one node.
  if [[ $campaign == execution ]]; then [[ $role == both ]]; else bench_valid role "$role"; fi || { echo "invalid role" >&2; return 1; }
  if [[ ! $campaign =~ ^(genesis-prefix|execution)$ ]] && ! { bench_valid trust_height "$trust_height" && bench_valid trust_hash "$trust_hash"; }; then
    echo "invalid trust inputs" >&2; return 1
  fi
  window_min=30
  if [[ $campaign == bridge ]]; then
    bridge_start=$(meta bridge-start)
    if ! bench_valid height "$bridge_start" || ((bridge_start <= trust_height)); then echo "invalid DA window start" >&2; return 1; fi
    window_min='' # bridge duration is defined in blocks
  fi
  if [[ $campaign == block-range ]]; then
    range_start=$(meta range-start); range_blocks=$(meta range-blocks)
    if ! { bench_valid height "$range_start" && bench_valid blocks "$range_blocks"; } || ((range_start <= trust_height)); then
      echo "invalid block range" >&2; return 1
    fi
    range_end_h=$((range_start + range_blocks))
    # Both implementations stop before executing this block: Go checkHalt and
    # celestia-rs --halt-height. The last committed height is range_end_h.
    halt_height=$((range_end_h + 1))
    window_min='' # defined in blocks
  fi
  if [[ $campaign == recovery ]]; then
    start_at=$(meta start-at); halt_h=$(meta halt-height); restart_at=$(meta restart-at); check_h=$(meta check-height)
    if ! { bench_valid epoch "$start_at" && bench_valid height "$halt_h" && bench_valid epoch "$restart_at" && bench_valid height "$check_h"; } ||
      ((halt_h <= trust_height || check_h <= halt_h || restart_at <= start_at)); then
      echo "invalid recovery schedule" >&2; return 1
    fi
    # Both implementations commit H and stop before executing H+1.
    halt_height=$((halt_h + 1))
    window_min=''
  fi
  if [[ $campaign == disk ]]; then
    range_start=$(meta range-start); disk_b_blocks=$(meta disk-b-blocks); disk_blocks=$(meta disk-blocks); start_at=$(meta start-at)
    if ! { bench_valid arm "$arm" && bench_valid height "$range_start" && bench_valid long_blocks "$disk_b_blocks" &&
      bench_valid long_blocks "$disk_blocks" && bench_valid epoch "$start_at"; } ||
      ((range_start <= trust_height || disk_b_blocks >= disk_blocks)) || [[ $arm == nofastnode && $role != go ]]; then
      echo "invalid disk campaign inputs" >&2; return 1
    fi
    window_min='' # defined in blocks
  else
    arm=''
  fi
  disk_layout=$(meta disk)
  disk_layout=${disk_layout:-pd}
  bench_valid disk "$disk_layout" || { echo "invalid data disk layout" >&2; return 1; }
  outcome=running reason='' height='' t0='' tip_t='' tip_h=''
}

# --- setup and build (not timed) --------------------------------------------
setup() {
  status setup force
  run apt-get update -q
  run env DEBIAN_FRONTEND=noninteractive apt-get install -yq build-essential clang libclang-dev cmake \
    pkg-config git jq python3 curl wget ca-certificates
  local dev=/dev/disk/by-id/google-data
  if [[ $disk_layout == pd ]]; then
    run mkfs.ext4 -q -m 0 "$dev"
    disk_desc=pd
  else
    nvme_device || return 1
    dev=$nvme_dev
  fi
  run mkdir -p "$DATA" && run mount -o noatime "$dev" "$DATA"
  run useradd --system --home-dir "$DATA/userhome" bench
  mkdir -p "$HOMEDIR" "$DATA/userhome"
  run chown -R bench:bench "$DATA"
  local dev_if
  dev_if=$(ip route show default 2>/dev/null | awk '{print $5; exit}' || true)
  run tc qdisc replace dev "${dev_if:-ens4}" root tbf rate "$EGRESS_CAP" burst 64kb latency 400ms
  # celestia-app refuses to start without BBR. Both sides get it.
  run modprobe tcp_bbr
  run sysctl -w net.core.default_qdisc=fq net.ipv4.tcp_congestion_control=bbr
  host_info
}

# nvme_device: format the local NVMe SSDs as the data filesystem, striped
# (RAID 0) when there are several. Sets nvme_dev and disk_desc.
nvme_device() {
  local -a devs=()
  local d
  for d in "${BENCH_NVME_DIR:-/dev/disk/by-id}"/google-local-nvme-ssd-*; do [[ -e $d ]] && devs+=("$d"); done
  if ((${#devs[@]} == 0)); then reason=no_local_ssd; return 1; fi
  if ((${#devs[@]} == 1)); then
    nvme_dev=${devs[0]} disk_desc=nvme:1
  else
    run env DEBIAN_FRONTEND=noninteractive apt-get install -yq mdadm
    run mdadm --create /dev/md0 --level=0 --raid-devices="${#devs[@]}" --run "${devs[@]}"
    nvme_dev=/dev/md0 disk_desc=nvme-raid0:${#devs[@]}
  fi
  # Initialise inode tables now: lazy init would write in the background during the run.
  run mkfs.ext4 -q -m 0 -E lazy_itable_init=0,lazy_journal_init=0 "$nvme_dev"
}

# host_info: machine, CPU features and data disk layout for the summary.
host_info() {
  local flags model
  flags=$(grep -m1 '^flags' /proc/cpuinfo 2>/dev/null || true)
  model=$(grep -m1 '^model name' /proc/cpuinfo 2>/dev/null | sed 's/^[^:]*: *//' || true)
  jq -n --arg cpu_model "$model" --arg vcpus "$(nproc 2>/dev/null || true)" \
    --arg mem_KiB "$(awk '/MemTotal/ {print $2}' /proc/meminfo 2>/dev/null || true)" \
    --arg machine_type "$(curl -fsS -m 5 -H Metadata-Flavor:Google "$MD/machine-type" 2>/dev/null | sed 's,.*/,,' || true)" \
    --arg disk_layout "$disk_desc" --arg cpu_flags "${flags#*: }" \
    --arg data_fs_B "$(df -B1 --output=size "$DATA" 2>/dev/null | tail -1 | tr -d ' ' || true)" \
    --argjson gfni "$([[ $flags == *" gfni"* ]] && echo true || echo false)" \
    --argjson sha_ni "$([[ $flags == *" sha_ni"* ]] && echo true || echo false)" \
    --argjson avx512f "$([[ $flags == *" avx512f"* ]] && echo true || echo false)" \
    --argjson vaes "$([[ $flags == *" vaes"* ]] && echo true || echo false)" \
    '$ARGS.named' >"$STATE/host.json"
}

fetch_commit() { # fetch_commit URL COMMIT DIR
  run git init -q "$3" && run git -C "$3" fetch -q --depth 1 "$1" "$2" && run git -C "$3" checkout -q FETCH_HEAD
  [[ -n $DRY || $(git -C "$3" rev-parse HEAD) == "$2" ]]
}
fetch_tag() { # fetch_tag URL TAG COMMIT DIR: the tag must still name COMMIT
  run git clone -q --depth 1 --branch "$2" "$1" "$4"
  [[ -n $DRY || $(git -C "$4" rev-parse HEAD) == "$3" ]]
}

build() {
  status build force
  export HOME=/root PATH=/root/.cargo/bin:/usr/local/go/bin:$PATH
  local src=/opt/src
  fetch_commit https://github.com/celestiaorg/celestia-rs "$rust_commit" "$src/celestia-rs"
  if [[ $role == rs ]]; then
    install_rust
    # rust-toolchain.toml applies to the working directory.
    run env -C "$src/celestia-rs" cargo build -q --release --locked -p celestia-rs --features bridge-p2p
    run install -m 755 "$src/celestia-rs/target/release/celestia-rs" /usr/local/bin/celestia-rs
    bin=/usr/local/bin/celestia-rs
    toolchain=$(env -C "$src/celestia-rs" rustc -V 2>/dev/null || echo dry)
  else
    install_go
    fetch_tag https://github.com/celestiaorg/celestia-app "$BENCH_GO_TAG" "$BENCH_GO_COMMIT" "$src/celestia-app"
    run make -C "$src/celestia-app" build # multiplexer: embeds the v3-v10 binaries
    run install -m 755 "$src/celestia-app/build/celestia-appd" /usr/local/bin/celestia-appd
    bin=/usr/local/bin/celestia-appd
    toolchain=$BENCH_GOLANG
    if [[ $campaign == bridge ]]; then
      fetch_tag https://github.com/celestiaorg/celestia-node "$BENCH_NODE_TAG" "$BENCH_NODE_COMMIT" "$src/celestia-node"
      run make -C "$src/celestia-node" build
      run install -m 755 "$src/celestia-node/build/celestia" /usr/local/bin/celestia
      node_commit=$BENCH_NODE_COMMIT
      node_sha=$(sha256sum /usr/local/bin/celestia 2>/dev/null | cut -d' ' -f1 || echo dry)
    fi
  fi
  bin_sha=$(sha256sum "$bin" 2>/dev/null | cut -d' ' -f1 || echo dry)
  # Executable size as installed and without symbols (the binary-size comparison).
  bin_size=$(stat -c %s "$bin" 2>/dev/null || echo dry)
  bin_stripped=$( { strip -o "$STATE/stripped.bin" "$bin" && stat -c %s "$STATE/stripped.bin"; } 2>/dev/null || echo dry)
  rm -f "$STATE/stripped.bin"
  [[ $campaign != disk ]] || build_compact_tool "$src" || compact_tool=''
  check_apphash=$src/celestia-rs/packaging/check-apphash.sh
  (($(now) < deadline)) || { reason=deadline_before_start; return 1; }
}

install_rust() {
  run curl -fsSL --retry 5 --retry-all-errors --proto =https https://sh.rustup.rs -o /tmp/rustup-init.sh
  run sh /tmp/rustup-init.sh -y --profile minimal --default-toolchain none
}
install_go() {
  run curl -fsSL --retry 5 --retry-all-errors -o /tmp/go.tgz "https://go.dev/dl/$BENCH_GOLANG.linux-amd64.tar.gz"
  [[ -n $DRY ]] || echo "$BENCH_GOLANG_SHA256  /tmp/go.tgz" | sha256sum -c --quiet
  run tar -C /usr/local -xzf /tmp/go.tgz
}

# build_execution: the B1 tooling (docs/benchmarks/replay-and-node-benchmarks.md).
# Go celestia-appd and cometbft come from build-bins.sh at the pinned
# versions; abci-recorder, bench_load, abci_bench and celestia-rs (default
# features, as in B1) from rust_commit.
build_execution() {
  status build force
  export HOME=/root PATH=/root/.cargo/bin:/usr/local/go/bin:$PATH
  exec_src=/opt/src/celestia-rs exec_bin=/opt/src/devnet-bin
  fetch_commit https://github.com/celestiaorg/celestia-rs "$rust_commit" "$exec_src"
  install_rust
  install_go
  run env -C "$exec_src" APP_VERSION="$BENCH_EXEC_APP_VERSION" CORE_VERSION="$BENCH_EXEC_CORE_VERSION" \
    GOTOOLCHAIN="$BENCH_EXEC_GOTOOLCHAIN" DEVNET_BIN="$exec_bin" bash conformance/devnet/build-bins.sh
  run env -C "$exec_src" cargo build -q --release --locked -p abci-server --bin abci-recorder
  run install -m 755 "$exec_src/target/release/abci-recorder" "$exec_bin/abci-recorder"
  run env -C "$exec_src" cargo build -q --release --locked -p celestia-rs --example bench_load
  run env -C "$exec_src" cargo build -q --release --locked -p devnet-conformance --example abci_bench
  run env -C "$exec_src" cargo build -q --release --locked -p celestia-rs
  toolchain=$(env -C "$exec_src" rustc -V 2>/dev/null || echo dry)
  bin=$exec_src/target/release/celestia-rs
  bin_sha=$(sha256sum "$bin" 2>/dev/null | cut -d' ' -f1 || echo dry)
  go_commit=$(jq -r .source_commit "$exec_bin/celestia-appd.build.json" 2>/dev/null || echo dry)
  local f
  : >"$STATE/execution-bins.tsv"
  for f in "$exec_bin/celestia-appd" "$exec_bin/cometbft" "$exec_bin/abci-recorder" "$bin" \
    "$exec_src/target/release/examples/abci_bench" "$exec_src/target/release/examples/bench_load"; do
    printf '%s\t%s\n' "${f##*/}" "$(sha256sum "$f" 2>/dev/null | cut -d' ' -f1 || echo dry)" >>"$STATE/execution-bins.tsv"
  done
  (($(now) < deadline)) || { reason=deadline_before_start; return 1; }
}

# build_compact_tool SRC: bench-compact DIR..., a full manual compaction of
# each database directory with the node's own storage library. Neither node
# has a command that compacts its application database. Not fatal: without
# the tool the run records no compacted measurement.
build_compact_tool() {
  local d
  compact_tool=/usr/local/bin/bench-compact
  if [[ $role == rs ]]; then
    d=$1/bench-compact
    mkdir -p "$d/src"
    cat >"$d/Cargo.toml" <<EOF
[package]
name = "bench-compact"
version = "0.0.0"
edition = "2021"

[dependencies]
kvdb = { path = "$1/celestia-rs/crates/tier-2-state-and-store/kvdb", features = ["rocksdb"] }

[workspace]
EOF
    cat >"$d/src/main.rs" <<'EOF'
use kvdb::{RocksBackend, RocksOptions};

fn main() {
    for dir in std::env::args().skip(1) {
        let db = RocksBackend::open(&dir, RocksOptions::default()).expect("open");
        db.compact().expect("compact");
        println!("compacted {dir}");
    }
}
EOF
    # The node's lock file and toolchain, and its target directory to reuse the RocksDB build.
    run cp "$1/celestia-rs/Cargo.lock" "$1/celestia-rs/rust-toolchain.toml" "$d/" || return 1
    run env -C "$d" CARGO_TARGET_DIR="$1/celestia-rs/target" cargo build -q --release || return 1
    run install -m 755 "$1/celestia-rs/target/release/bench-compact" "$compact_tool"
  else
    d=$1/celestia-app/tools/bench-compact # inside the module: the pebble version of the node
    mkdir -p "$d"
    cat >"$d/main.go" <<'EOF'
package main

import (
	"fmt"
	"os"

	"github.com/cockroachdb/pebble"
)

func compact(dir string) error {
	db, err := pebble.Open(dir, &pebble.Options{})
	if err != nil {
		return err
	}
	defer db.Close()
	it, err := db.NewIter(nil)
	if err != nil {
		return err
	}
	if !it.First() {
		return it.Close()
	}
	first := append([]byte{}, it.Key()...)
	it.Last()
	last := append(append([]byte{}, it.Key()...), 0)
	if err := it.Close(); err != nil {
		return err
	}
	if err := db.Flush(); err != nil {
		return err
	}
	return db.Compact(first, last, true)
}

func main() {
	for _, dir := range os.Args[1:] {
		if err := compact(dir); err != nil {
			fmt.Fprintln(os.Stderr, dir, err)
			os.Exit(1)
		}
		fmt.Println("compacted", dir)
	}
}
EOF
    run env -C "$1/celestia-app" go build -o "$d/bench-compact" ./tools/bench-compact || return 1
    run install -m 755 "$d/bench-compact" "$compact_tool"
  fi
}

# --- node configuration (identical on both sides) --------------------------
configure() {
  status configure force
  run curl -fsSL --retry 5 --retry-all-errors -o "$DATA/genesis.json" "$BENCH_GENESIS_URL"
  [[ -n $DRY ]] || echo "$BENCH_GENESIS_SHA256  $DATA/genesis.json" | sha256sum -c --quiet
  if [[ $role == rs ]]; then
    as_bench celestia-rs init bench --network mainnet --no-download --home "$HOMEDIR"
  else
    as_bench celestia-appd init bench --chain-id celestia --home "$HOMEDIR"
  fi
  mkdir -p "$HOMEDIR/config"
  [[ -z $DRY ]] || touch "$HOMEDIR/config/config.toml" "$HOMEDIR/config/app.toml"
  run install -o bench -g bench -m 644 "$DATA/genesis.json" "$HOMEDIR/config/genesis.json"
  local c=$HOMEDIR/config/config.toml a=$HOMEDIR/config/app.toml all_peers=$BENCH_PEERS${peers:+,$peers}
  bench_toml_set "$c" p2p seeds "\"$BENCH_SEEDS\""
  bench_toml_set "$c" p2p persistent_peers "\"$all_peers\""
  bench_toml_set "$c" tx_index indexer "\"${indexer:-null}\""
  if [[ $arm != default ]]; then # the default arm keeps each implementation's own pruning and block retention
    bench_toml_set "$a" "" pruning '"custom"'
    bench_toml_set "$a" "" pruning-keep-recent '"100"'
    bench_toml_set "$a" "" pruning-interval '"10"'
    bench_toml_set "$a" "" min-retain-blocks 3000
  fi
  [[ $arm != nofastnode ]] || bench_toml_set "$a" "" iavl-disable-fastnode true
  bench_toml_set "$a" state-sync snapshot-interval 0
  bench_toml_set "$a" grpc enable true # celestia-node reads blocks over gRPC
  bench_toml_set "$a" grpc address '"127.0.0.1:9090"'
  [[ ! $campaign =~ ^(block-range|recovery)$ ]] || bench_toml_set "$a" "" halt-height "$halt_height"
  rpcs="${BENCH_REF_RPCS[0]}:443,${BENCH_REF_RPCS[1]}:443"
  if [[ $campaign == genesis-prefix ]]; then
    bench_toml_set "$c" statesync enable false
  else
    bench_toml_set "$c" statesync enable true
    bench_toml_set "$c" statesync rpc_servers "\"$rpcs\""
    bench_toml_set "$c" statesync trust_height "$trust_height"
    bench_toml_set "$c" statesync trust_hash "\"$trust_hash\""
    bench_toml_set "$c" statesync trust_period '"168h0m0s"'
  fi
  if [[ $role == rs ]]; then
    node_cmd=(/usr/local/bin/celestia-rs start --home "$HOMEDIR")
    node_plain=("${node_cmd[@]}")
    [[ $campaign == genesis-prefix ]] || node_cmd+=(--statesync-rpc-servers "$rpcs"
      --statesync-trust-height "$trust_height" --statesync-trust-hash "$trust_hash")
    [[ ! $campaign =~ ^(block-range|recovery)$ ]] || node_cmd+=(--halt-height "$halt_height")
  else
    node_cmd=(/usr/local/bin/celestia-appd start --home "$HOMEDIR")
    node_plain=("${node_cmd[@]}")
  fi
  node_base=("${node_cmd[@]}")
  [[ $campaign != disk ]] || disk_set_halt "$trust_height"
  run cp "$c" "$a" "$STATE/"
}

start_unit() { # start_unit NAME CMD...: a dedicated service in benchnode.slice
  local unit=bench-$1; shift
  units+=("$unit")
  run systemd-run --unit="$unit" --slice=benchnode.slice --uid=bench --gid=bench \
    -p LimitNOFILE=65536 -p MemoryAccounting=yes -p CPUAccounting=yes -p WorkingDirectory="$DATA" \
    ${unit_props[@]+"${unit_props[@]}"} --setenv=HOME="$DATA/userhome" "$@"
}

# --- measurement -------------------------------------------------------------
rpc() { curl -fsS -m 4 "$1" 2>/dev/null; }
ref_height() {
  local r
  [[ $campaign != genesis-prefix ]] || { echo -; return; } # 1 s polls; the reference is not needed
  for r in "${BENCH_REF_RPCS[@]}"; do
    rpc "$r/status" | jq -er '.result.sync_info.latest_block_height' 2>/dev/null && return
  done
  echo -
}
rss_kib() {
  local f
  find "$SLICE" -name cgroup.procs -exec cat {} + 2>/dev/null | while read -r p; do
    awk '/^VmRSS:/ {print $2}' "/proc/$p/status" 2>/dev/null
  done | awk '{s += $1} END {print s + 0}'
}
POLL_COLUMNS="elapsed_s local_h ref_h catching_up mem_current_B rss_KiB disk_used_B cpu_usec earliest_h mem_peak_B"
poll() { # appends one line of POLL_COLUMNS; the peak survives a crashed unit
  [[ -s $STATE/polls.tsv ]] || echo "# $POLL_COLUMNS" >"$STATE/polls.tsv"
  local st lh=- cu=- er=-
  if st=$(rpc "$LOCAL/status"); then
    lh=$(jq -r '.result.sync_info.latest_block_height' <<<"$st"); cu=$(jq -r '.result.sync_info.catching_up' <<<"$st")
    er=$(jq -r '.result.sync_info.earliest_block_height' <<<"$st")
  fi
  [[ $lh =~ ^[0-9]+$ ]] || lh=-
  height=$lh
  printf '%.1f %s %s %s %s %s %s %s %s %s\n' "$(awk -v a="$(mono)" -v b="$t0" 'BEGIN{print a - b}')" "$lh" "$(ref_height)" "$cu" \
    "$(cat "$SLICE/memory.current" 2>/dev/null || echo -)" "$(rss_kib)" \
    "$(df -B1 --output=used "$DATA" | tail -1 | tr -d ' ')" \
    "$(awk '/^usage_usec/ {print $2}' "$SLICE/cpu.stat" 2>/dev/null || echo -)" "$er" \
    "$(cat "$SLICE/memory.peak" 2>/dev/null || echo -)" >>"$STATE/polls.tsv"
}
alive() { local u; for u in "${units[@]}"; do systemctl is-active --quiet "$u" || return 1; done; }
# measure INTERVAL STALL_S UNTIL_FN: poll until UNTIL_FN succeeds; fail on a
# stopped service, the deadline or no height change for STALL_S seconds.
measure() {
  local best=0 since=$SECONDS
  while :; do
    poll
    status "$phase"
    if [[ $height =~ ^[0-9]+$ ]] && ((height > best)); then best=$height since=$SECONDS; fi
    "$3" && return 0
    alive || { reason="service_exited"; return 1; }
    (($(now) < deadline)) || { reason="deadline"; return 1; }
    ((SECONDS - since < $2)) || { reason="stalled"; return 1; }
    sleep "$1"
  done
}
reached_h() { [[ $height =~ ^[0-9]+$ ]] && ((height >= height_target)); }
at_tip() { read -r tip_t tip_h < <(bench_tip <"$STATE/polls.tsv") && [[ -n $tip_t ]]; }
window_done() { (($(now) >= window_end)); }

run_genesis_prefix() {
  phase=sync; t0=$(mono)
  start_unit node "${node_cmd[@]}" || { reason=start_failed; return 1; }
  [[ -z $DRY ]] || return 0
  poll_s=1; measure 1 1800 reached_h || return 1
  # Comet commits H+1 only after checking header H+1's app hash against its
  # own state after H; wait for that, then compare H+1 with the reference.
  phase=verify; local _
  for _ in {1..60}; do poll; [[ $height =~ ^[0-9]+$ ]] && ((height > height_target)) && break; sleep 2; done
  local ours theirs
  ours=$(rpc "$LOCAL/block?height=$((height_target + 1))" | jq -r '.result.block.header.app_hash // empty')
  theirs=$(rpc "${BENCH_REF_RPCS[0]}/block?height=$((height_target + 1))" | jq -r '.result.block.header.app_hash // empty')
  jq -nc --arg o "$ours" --arg t "$theirs" '{header_height_checked: $ARGS.named.h, local_app_hash: $o, reference_app_hash: $t, match: ($o != "" and $o == $t)}' \
    --argjson h "$((height_target + 1))" >"$STATE/verify-h.json"
  bash "$check_apphash" "$LOCAL" "${BENCH_REF_RPCS[0]}" --json >"$STATE/verify-latest.json" || true
  jq -e .match "$STATE/verify-h.json" >/dev/null || { reason=app_hash_mismatch_or_unavailable; return 1; }
}

run_state_sync() {
  phase=sync; t0=$(mono)
  start_unit node "${node_cmd[@]}" || { reason=start_failed; return 1; }
  [[ -z $DRY ]] || return 0
  poll_s=5; measure 5 3600 at_tip || return 1
  phase=at-tip; verify_block_id || { reason=tip_block_id_mismatch_or_unavailable; return 1; }
  window_end=$(($(now) + window_min * 60))
  measure 5 600 window_done || return 1
}

# Both consensus nodes reach verified tip with DA disabled. Each bridge then
# indexes from the first retained block. A pair is comparable only if its
# snapshots, actual tails, window endpoints and read receipts all agree.
run_bridge() {
  phase=sync; t0=$(mono)
  start_unit node "${node_cmd[@]}" || { reason=start_failed; return 1; }
  if [[ -z $DRY ]]; then
    poll_s=5; measure 5 3600 at_tip || return 1
    verify_block_id || { reason=tip_block_id_mismatch_or_unavailable; return 1; }
    if ! bridge_tail=$(rpc "$LOCAL/status" | jq -er '.result.sync_info.earliest_block_height | tonumber') ||
      ! bench_valid height "$bridge_tail" || ((bridge_tail >= bridge_start)); then reason=invalid_bridge_base; return 1; fi
    # Same endpoint for the consensus-only state-sync memory comparison, before any DA service starts.
    if ! sync_peak=$(cat "$SLICE/memory.peak") || ! sync_rss=$(rss_kib); then reason=missing_sync_memory; return 1; fi
  else
    bridge_tail=$((trust_height + 1))
  fi
  if [[ $role == go ]]; then
    local net=(--p2p.network celestia --node.store "$DATA/bridge")
    as_bench celestia bridge init "${net[@]}" --core.ip 127.0.0.1 --core.port 9090 || { reason=bridge_init_failed; return 1; }
    local cfg=$DATA/bridge/config.toml
    if [[ -n $DRY ]]; then mkdir -p "$DATA/bridge"; printf '  [Header.Syncer]\n    SyncFromHeight = 0\n' >"$cfg"; fi
    sed -i -E "s/^([[:space:]]*)SyncFromHeight = [0-9]+$/\1SyncFromHeight = $bridge_tail/" "$cfg"
    # Reject unexpected encoder layout or an overriding hash in the pinned Go config.
    python3 -c 'import sys,tomllib; s=tomllib.load(open(sys.argv[1], "rb"))["Header"]["Syncer"]; sys.exit(s.get("SyncFromHeight") != int(sys.argv[2]) or bool(s.get("SyncFromHash")))' \
      "$cfg" "$bridge_tail" || { reason=bridge_config_failed; return 1; }
    cp "$cfg" "$STATE/bridge-config.toml"
    start_unit bridge /usr/local/bin/celestia bridge start "${net[@]}" --core.ip 127.0.0.1 --core.port 9090 \
      --rpc.addr 127.0.0.1 --rpc.port 26658 || { reason=bridge_start_failed; return 1; }
  else
    # Preserve the consensus-only measurements across restarting with DA enabled.
    if [[ -z $DRY ]]; then
      sync_unit_peak=$(cat "$SLICE/bench-node.service/memory.peak")
      sync_cpu=$(awk '/^usage_usec/ {print $2}' "$SLICE/cpu.stat")
      sync_slice=$(stat -c %i "$SLICE")
    fi
    run systemctl stop bench-node || { reason=stop_failed; return 1; }
    units=()
    start_unit stack "${node_cmd[@]}" --bridge-rpc-listen 127.0.0.1:26658 --bridge-p2p-listen /ip4/0.0.0.0/tcp/2121 || { reason=bridge_start_failed; return 1; }
    if [[ -z $DRY && $(stat -c %i "$SLICE") != "$sync_slice" ]]; then cpu_offset=$sync_cpu; fi
  fi
  [[ -z $DRY ]] || return 0
  phase=da-catchup; da_token=""
  if [[ $role == rs ]]; then
    token_cmd=(runuser -u bench -- celestia-rs da-auth read --home "$HOMEDIR")
  else
    token_cmd=(runuser -u bench -- env HOME="$DATA/userhome" celestia bridge auth read "${net[@]}")
  fi
  measure 5 600 da_ready || return 1
  da_window || return 1
}

da_rpc() { # METHOD JSON_PARAMS [TIMEOUT]; output must be a successful result
  curl -fsS -m "${3:-10}" http://127.0.0.1:26658 -H "Authorization: Bearer $da_token" -H 'Content-Type: application/json' \
    --data "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"$1\",\"params\":$2}" |
    jq -ce 'select(.id == 1 and (.error == null)) | .result'
}
da_height() { da_rpc "$@" | jq -er '.header.height | tonumber'; }
da_ready() {
  # Warm up before the common start. WaitForHeight then wakes at the exact block.
  [[ $height =~ ^[0-9]+$ ]] && ((height >= bridge_start - 30)) || return 1
  # Stop waiting if the consensus chain passes the scheduled window before DA catches up.
  if ((height > bridge_start + 5)); then return 0; fi
  da_token=$("${token_cmd[@]}") && [[ -n $da_token ]] || return 1
  local tail head
  tail=$(da_height header.Tail '[]') && head=$(da_height header.LocalHead '[]') || return 1
  echo "$height $tail $head" >>"$STATE/da-ready.tsv"
  [[ $tail == "$bridge_tail" ]] && ((head >= bridge_start - 30))
}
da_read() { # One request, no retries. Commit the canonical 512-byte share to the receipt.
  local h=$1 share
  share=$(da_rpc share.GetShare "[$h,0,0]" | jq -er 'select(type=="string" and length==684 and test("^[A-Za-z0-9+/]{682}[AEIMQUYcgkosw048]=$"))') || return 1
  printf '%s 0 0 %s\n' "$h" "$share" >>"$STATE/da-reads.tsv"
}
da_sample() {
  local current rss cpu anon file disk
  current=$(cat "$SLICE/memory.current") && rss=$(rss_kib) &&
    cpu=$(awk '/^usage_usec/ {print $2}' "$SLICE/cpu.stat") &&
    read -r anon file < <(awk '$1=="anon"{a=$2} $1=="file"{f=$2} END{print a,f}' "$SLICE/memory.stat") || return 1
  [[ $current =~ ^[0-9]+$ && $rss =~ ^[1-9][0-9]*$ && $cpu =~ ^[0-9]+$ && $anon =~ ^[0-9]+$ && $file =~ ^[0-9]+$ ]] || return 1
  disk=$(df -B1 --output=used "$DATA" | tail -1 | tr -d ' ') || return 1
  echo "$(mono) $current $rss $cpu $anon $file $disk" >>"$STATE/da-memory.tsv"
}
da_boundary() {
  local h=$1 waited head tail sampled=-
  waited=$(da_height header.WaitForHeight "[$h]" 180) && [[ $waited == "$h" ]] || return 1
  if [[ $role == go ]]; then
    # The header store can be at tip while the separate DASer is still filling
    # earlier EDSs. Require its contiguous sampled chain to cover the boundary.
    local until_s=$((SECONDS + 10))
    until sampled=$(da_rpc das.SamplingStats '[]' | jq -er --argjson h "$h" \
      'select(.is_running == true and (.failed // {} | length == 0)) | .head_of_sampled_chain | numbers | select(. >= $h)'); do
      ((SECONDS < until_s)) || return 1
      sleep 0.2
    done
  fi
  head=$(da_height header.LocalHead '[]') && tail=$(da_height header.Tail '[]') || return 1
  echo "$h $head $tail $sampled" >>"$STATE/da-boundaries.tsv"
  [[ $head == "$h" && $tail == "$bridge_tail" ]]
}
da_workload() {
  local h waited stop=$((bridge_start + BENCH_BRIDGE_HEIGHTS))
  da_read "$bridge_tail" && da_read "$bridge_start" || return 1
  for ((h = bridge_start + BENCH_BRIDGE_STRIDE; h < stop; h += BENCH_BRIDGE_STRIDE)); do
    (($(now) < deadline)) && alive || return 1
    waited=$(da_height header.WaitForHeight "[$h]" 120) && [[ $waited == "$h" ]] || return 1
    da_read "$h" || return 1
  done
  da_boundary "$stop" && da_read "$stop"
}
da_window() {
  local sampler rc=0 count digest stop=$((bridge_start + BENCH_BRIDGE_HEIGHTS))
  if [[ -z $da_token ]] || ! da_boundary "$bridge_start"; then reason=missed_da_window_start; return 1; fi

  phase=bridge-window; window_start_s=$(awk -v a="$(mono)" -v b="$t0" 'BEGIN{print a-b}')
  echo '# uptime_s mem_current_B rss_KiB cpu_usec anon_B file_B disk_used_B' >"$STATE/da-memory.tsv"
  da_sample || { reason=missing_da_memory; return 1; }
  (while sleep 5; do da_sample || exit 1; done) & sampler=$!
  da_workload || rc=1
  kill "$sampler" 2>/dev/null || rc=1
  wait "$sampler" 2>/dev/null || true
  da_sample || rc=1
  ((rc == 0)) || { reason=incomplete_da_window; return 1; }
  count=$(wc -l <"$STATE/da-reads.tsv")
  digest=$(sha256sum "$STATE/da-reads.tsv" | cut -d' ' -f1)
  jq -n --argjson tail "$bridge_tail" --argjson start "$bridge_start" --argjson end "$stop" \
    --argjson requests "$count" --arg digest "$digest" '$ARGS.named' >"$STATE/bridge.json"
  # Preserve the endpoint poll separately from the exact DA boundary receipt.
  poll
}

# Both consensus nodes reach verified tip as in state-sync, then wait for a
# common scheduled height H, measure the window H..H+N and halt before
# executing H+N+1. Disk is measured after a graceful stop at that height.
run_block_range() {
  phase=sync; t0=$(mono)
  unit_props=(-p RemainAfterExit=yes) # a clean halt leaves the unit active (exited), not gone
  start_unit node "${node_cmd[@]}" || { reason=start_failed; return 1; }
  if [[ -n $DRY ]]; then range_json; return 0; fi
  poll_s=5; measure 5 3600 at_tip || return 1
  phase=at-tip; verify_block_id || { reason=tip_block_id_mismatch_or_unavailable; return 1; }
  range_run
}

range_run() {
  range_end_h=$((range_start + range_blocks)) halt_height=$((range_start + range_blocks + 1))
  # A node not at tip before H is a recorded failure, not an extrapolation.
  if [[ ! $height =~ ^[0-9]+$ ]] || ((height >= range_start)); then reason=missed_range_start; return 1; fi
  phase=pre-range; range_loop range_entered || return 1
  phase=range; range_begin; range_loop range_finished || return 1
  range_exit_t=$(mono) range_exit_h=$height
  local last u
  last=$(awk '$2 ~ /^[0-9]+$/ {l = $0} END {print l}' "$STATE/polls.tsv")
  retained_latest=$(awk '{print $2}' <<<"$last") retained_earliest=$(awk '{print $9}' <<<"$last")
  range_slice_peak=$(cat "$SLICE/memory.peak" 2>/dev/null || true)
  range_halt
  phase=stopped
  for u in "${units[@]}"; do run systemctl stop "$u" || true; done
  sync || true
  du -sB1 "$HOMEDIR" "$HOMEDIR"/data/* 2>/dev/null >"$STATE/range-du.txt" || true
  home_bytes=$(awk 'NR == 1 {print $1}' "$STATE/range-du.txt")
  fs_used=$(df -B1 --output=used "$DATA" 2>/dev/null | tail -1 | tr -d ' ' || true)
  range_json
}
range_entered() { [[ $height =~ ^[0-9]+$ ]] && ((height >= range_start)); }
range_finished() { [[ $height =~ ^[0-9]+$ ]] && ((height >= range_end_h)); }
range_interval() { # 1 s within three blocks of either boundary, so entry and exit land on H and H+N
  if [[ $height =~ ^[0-9]+$ ]] && { ((height >= range_start - 3 && height <= range_start)) || ((height >= range_end_h - 3)); }; then
    echo 1
  else echo 5; fi
}
# range_loop UNTIL_FN: like measure, with the boundary poll interval and a
# memory/CPU/disk sample on every poll inside the window.
range_loop() {
  local best=0 since=$SECONDS
  while :; do
    poll
    status "$phase"
    [[ $phase != range ]] || range_sample || true
    if [[ $height =~ ^[0-9]+$ ]] && ((height > best)); then best=$height since=$SECONDS; fi
    "$1" && return 0
    alive || { reason=service_exited; return 1; }
    (($(now) < deadline)) || { reason=deadline; return 1; }
    ((SECONDS - since < 600)) || { reason=stalled; return 1; }
    sleep "$(range_interval)"
  done
}
range_begin() {
  range_t0=$(mono) range_entry_h=$height
  echo '# uptime_s local_h mem_current_B rss_KiB cpu_usec anon_B file_B disk_used_B' >"$STATE/range-memory.tsv"
  range_sample || true
}
range_sample() {
  local current rss cpu anon file disk
  current=$(cat "$SLICE/memory.current" 2>/dev/null) || current=-
  rss=$(rss_kib) || rss=-
  cpu=$(awk '/^usage_usec/ {print $2}' "$SLICE/cpu.stat" 2>/dev/null) || cpu=-
  read -r anon file < <(awk '$1=="anon"{a=$2} $1=="file"{f=$2} END{print a+0,f+0}' "$SLICE/memory.stat" 2>/dev/null) || anon=- file=-
  disk=$(df -B1 --output=used "$DATA" 2>/dev/null | tail -1 | tr -d ' ') || disk=-
  echo "$(mono) ${height:--} ${current:--} ${rss:--} ${cpu:--} ${anon:--} ${file:--} ${disk:--}" >>"$STATE/range-memory.tsv"
}
node_app_height() { rpc "$LOCAL/abci_info" | jq -er '.result.response.last_block_height | tonumber' 2>/dev/null; }
node_halted() { # celestia-rs exits cleanly at its halt height; Go stays up after "CONSENSUS FAILURE"
  local u=${units[0]}
  [[ $(systemctl show -p SubState --value "$u" 2>/dev/null) != running ]] && return 0
  journalctl -u "$u" --no-pager -n 3000 2>/dev/null | grep -q 'halt per configuration'
}
# node_halt_log_height: the height in the node's "halt per configuration
# height N" log line. The node halts before it executes N.
node_halt_log_height() {
  journalctl -u "${units[0]}" --no-pager -n 3000 2>/dev/null |
    sed -n 's/.*halt per configuration height \([0-9][0-9]*\).*/\1/p' | tail -1
}
# range_halt: wait up to three minutes for the configured halt, recording the
# last committed app height. Without a halt the node is stopped anyway and
# its actual final height is reported.
range_halt() {
  phase=halt; final_app_h='' halted=false
  local h until_s=$((SECONDS + 180))
  while ((SECONDS < until_s)); do
    poll
    if h=$(node_app_height) && [[ $h =~ ^[0-9]+$ ]]; then final_app_h=$h; fi
    if node_halted; then halted=true; break; fi
    if [[ $final_app_h =~ ^[0-9]+$ ]] && ((final_app_h > halt_height)); then break; fi
    sleep 1
  done
  # A node that exited at its halt height before its RPC was read left no
  # app height; its last committed height is one below the logged halt.
  if [[ $halted == true && ! $final_app_h =~ ^[0-9]+$ ]] && h=$(node_halt_log_height) && [[ $h =~ ^[0-9]+$ ]]; then
    final_app_h=$((h - 1))
  fi
  final_status_h=$(awk '$2 ~ /^[0-9]+$/ {h = $2} END {print h}' "$STATE/polls.tsv")
  echo "$final_app_h $final_status_h $halted" >"$STATE/range-halt.txt"
}
range_json() { # range.json: the scheduled window, its statistics and the end state
  local stats='{}'
  [[ ! -s $STATE/range-memory.tsv ]] || stats=$(bench_range_stats "$STATE/range-memory.tsv") || stats='{}'
  jq -n --argjson stats "$stats" --argjson scheduled_start "$range_start" --argjson blocks "$range_blocks" \
    --argjson halt_height "$halt_height" --arg entry_h "${range_entry_h:-}" --arg exit_h "${range_exit_h:-}" \
    --arg elapsed_s "$(awk -v a="${range_exit_t:-}" -v b="${range_t0:-}" 'BEGIN { if (a != "" && b != "") printf "%.1f", a - b }')" \
    --arg final_app "${final_app_h:-}" --arg final_status "${final_status_h:-}" \
    --arg earliest "${retained_earliest:-}" --arg latest "${retained_latest:-}" --arg home "${home_bytes:-}" \
    --arg fs_used "${fs_used:-}" --arg slice_peak "${range_slice_peak:-}" --arg halted "${halted:-}" \
    --arg du "$(cat "$STATE/range-du.txt" 2>/dev/null)" '
    def num: if test("^[0-9]+(\\.[0-9]+)?$") then tonumber else null end;
    $stats + {scheduled_start: $scheduled_start, blocks: $blocks, scheduled_end: ($scheduled_start + $blocks), halt_height: $halt_height,
      entry_h: ($entry_h | num), exit_h: ($exit_h | num), elapsed_s: ($elapsed_s | num),
      final_app_height: ($final_app | num), final_status_height: ($final_status | num),
      halted: (if $halted == "" then null else $halted == "true" end),
      retained_earliest: ($earliest | num), retained_latest: ($latest | num),
      home_bytes: ($home | num), fs_used_after_stop_B: ($fs_used | num), slice_peak_at_exit_B: ($slice_peak | num), du: $du}' \
    >"$STATE/range.json"
}

# --- disk campaign ------------------------------------------------------------
# Both nodes start at a common wall-clock time and stop at three checkpoints:
# a, right after the state-sync restore (halt-height is the trust height,
# below every snapshot, so the first block after the restore halts the node);
# b, at range_start + disk_b_blocks; c, at range_start + disk_blocks. At each
# stop the runner measures the node home with du. After c it also compacts
# every database offline and measures again. Both implementations exit at a
# halt, so each checkpoint is verified after the next start: the local block
# ID at the checkpoint height X and the app hash in header X+1 must match the
# reference RPC. A node commits X+1 only after it checked that app hash
# against its own state after X.
disk_set_halt() { # disk_set_halt N: the node refuses to execute N (0 = no halt)
  halt_height=$1
  bench_toml_set "$HOMEDIR/config/app.toml" "" halt-height "$1"
  node_cmd=("${node_base[@]}")
  [[ $role != rs || $1 == 0 ]] || node_cmd+=(--halt-height "$1")
}
disk_unit_running() { [[ $(systemctl show -p SubState --value "${units[0]}" 2>/dev/null) == running ]]; }
# disk_halt_log_height: N from "halt per configuration height N" (cosmos-sdk
# and celestia-rs) or "halting node per configuration at height N" (the Go
# multiplexer) in the current unit's log.
disk_halt_log_height() {
  journalctl -u "${units[0]}" --no-pager -g 'per configuration' 2>/dev/null |
    sed -n 's/.*per configuration \(at \)\{0,1\}height \([0-9][0-9]*\).*/\2/p' | tail -1
}
disk_snapshot_log_height() { # the height of "Snapshot restored" in the current unit's log
  journalctl -u "${units[0]}" --no-pager -g 'Snapshot restored' 2>/dev/null |
    sed -n 's/.*Snapshot restored.*height[=: "]*\([0-9][0-9]*\).*/\1/p' | tail -1
}
disk_du() { # disk_du OUT: allocated and apparent bytes of the home, its entries, data/* and the multiplexer bin directories
  local p
  : >"$1"
  for p in "$HOMEDIR" "$HOMEDIR"/* "$HOMEDIR"/data/* "$HOMEDIR"/data/snapshots/* "$HOMEDIR"/bin/* "$DATA/userhome/.celestia-app/bin"; do
    [[ -e $p ]] || continue
    printf '%s\t%s\t%s\n' "$(du -sB1 "$p" 2>/dev/null | cut -f1)" "$(du -sB1 --apparent-size "$p" 2>/dev/null | cut -f1)" "${p#"$DATA"/}" >>"$1"
  done
}
disk_fs_used() { df -B1 --output=used "$DATA" 2>/dev/null | tail -1 | tr -d ' '; }
disk_sample() { # one row per entry: epoch height path allocated_bytes
  local sampled_at
  sampled_at=$(now)
  disk_du "$STATE/disk-sample.tmp"
  {
    awk -F'\t' -v t="$sampled_at" -v h="${height:--}" '{ print t, h, $3, $1 }' "$STATE/disk-sample.tmp"
    echo "$sampled_at ${height:--} filesystem $(disk_fs_used)"
  } >>"$STATE/disk-samples.tsv"
}
disk_has_version() { # disk_has_version H: the app state of version H answers a query
  rpc "$LOCAL/abci_query?path=%22/cosmos.bank.v1beta1.Query/Params%22&height=$1" | jq -e '.result.response.code == 0' >/dev/null 2>&1
}
# disk_app_versions TOP: JSON {earliest, latest} of the queryable app-state
# versions, by bisection below TOP. Retained versions are taken as one range.
disk_app_versions() {
  local lo=1 hi=$1 mid
  disk_has_version "$hi" || return 1
  while ((lo < hi)); do
    mid=$(((lo + hi) / 2))
    if disk_has_version "$mid"; then hi=$mid; else lo=$((mid + 1)); fi
  done
  jq -nc --argjson e "$lo" --argjson l "$1" '{earliest: $e, latest: $l}'
}
# disk_verify: once the restarted node is past the pending checkpoint height,
# compare it with the reference RPC and record the retained ranges.
disk_verify() {
  local x=$verify_h st ours theirs='' our_app their_app='' r versions earliest
  [[ $height =~ ^[0-9]+$ ]] && ((height > x)) || return 1
  st=$(rpc "$LOCAL/status") || return 1
  # Header X+1 holds the ID of block X and the app hash after X. A
  # state-synced store starts at X+1 for the restored snapshot X.
  read -r ours our_app < <(rpc "$LOCAL/block?height=$((x + 1))" |
    jq -r '[.result.block.header.last_block_id.hash // "", .result.block.header.app_hash // ""] | join(" ")') || ours='' our_app=''
  for r in "${BENCH_REF_RPCS[@]}"; do
    theirs=$(rpc "$r/block?height=$x" | jq -r '.result.block_id.hash // empty') || theirs=''
    their_app=$(rpc "$r/block?height=$((x + 1))" | jq -r '.result.block.header.app_hash // empty') || their_app=''
    [[ -z $theirs || -z $their_app ]] || break
  done
  # An unanswered request is tried again on the next poll, at most 60 times.
  if [[ -z $ours || -z $our_app || -z $theirs || -z $their_app ]] && ((++verify_tries < 60)); then return 1; fi
  versions=$(disk_app_versions "$height") || versions=null
  earliest=$(jq -r '.result.sync_info.earliest_block_height // empty' <<<"$st")
  jq -nc --arg name "$verify_name" --arg o "$ours" --arg t "$theirs" --arg oa "$our_app" --arg ta "$their_app" \
    --arg e "$earliest" --arg l "$height" --argjson versions "$versions" '
    {name: $name, block_id: $o, reference_block_id: $t, app_hash_next: $oa, reference_app_hash_next: $ta,
     verified: ($o != "" and $o == $t and $oa != "" and $oa == $ta),
     after_restart: {earliest_block: ($e | tonumber? // null), latest_block: ($l | tonumber), app_versions: $versions}}' \
    >>"$STATE/disk-verify.jsonl"
  verify_h=''
}
# disk_loop STALL_S: poll until the node halts at its halt height or, without
# one, until the pending checkpoint is verified. Samples du every 5 minutes.
# Progress is a higher height or, during a restore, 64 MiB more on the disk.
disk_loop() {
  local best=0 since h used mark=0
  since=$(now)
  while :; do
    poll
    status "$phase"
    if (($(now) - last_sample >= 300)); then last_sample=$(now); disk_sample || true; fi
    if [[ $height =~ ^[0-9]+$ ]] && ((height > best)); then best=$height since=$(now); fi
    used=$(disk_fs_used) || used=''
    if [[ $used =~ ^[0-9]+$ ]] && ((used - mark >= 67108864)); then mark=$used since=$(now); fi
    [[ -z $verify_h ]] || disk_verify || true
    if ((halt_height == 0)); then
      [[ -n $verify_h ]] || return 0
    elif h=$(disk_halt_log_height) && [[ $h =~ ^[0-9]+$ ]]; then
      halt_logged=$h
      return 0
    fi
    disk_unit_running || { reason=service_exited; return 1; }
    (($(now) < deadline)) || { reason=deadline; return 1; }
    (($(now) - since < $1)) || { reason=stalled; return 1; }
    if ((halt_height != 0)) && [[ $height =~ ^[0-9]+$ ]] && ((height >= halt_height - 4)); then sleep 1; else sleep 5; fi
  done
}
# disk_checkpoint NAME: stop the halted node and measure. The committed
# height is one below the halt height. At checkpoint a the halt height is
# below the snapshot and the node executed no block, so the committed height
# is the restored snapshot height.
disk_checkpoint() {
  local u h=$((halt_logged - 1)) last earliest='' i result
  if [[ $1 == a ]]; then
    h=$(disk_snapshot_log_height) || h=''
    [[ $h =~ ^[0-9]+$ ]] || { reason=no_snapshot_height; return 1; }
  fi
  for ((i = 0; i < 60; i++)); do
    disk_unit_running || break
    sleep 1
  done
  result=$(systemctl show -p Result -p ExecMainStatus "${units[0]}" 2>/dev/null | tr '\n' ' ' || true)
  for u in "${units[@]}"; do run systemctl stop "$u" || true; done
  past_units+=("${units[@]}")
  sync || true
  last=$(awk -v h="$h" '$2 ~ /^[0-9]+$/ && $2 <= h + 1 && $9 ~ /^[0-9]+$/ {l = $9} END {print l}' "$STATE/polls.tsv" 2>/dev/null || true)
  [[ $1 == a ]] || earliest=$last
  disk_du "$STATE/disk-du-$1.tsv"
  jq -nc --arg name "$1" --argjson height "$h" --argjson halt "$halt_height" --arg earliest "$earliest" \
    --arg exit "$result" --arg fs "$(disk_fs_used)" --arg at "$(now)" --argjson du "$(bench_du_json "$STATE/disk-du-$1.tsv")" '
    {name: $name, height: $height, halt_height: $halt, measured_at: ($at | tonumber), unit_result: $exit,
     earliest_block: ($earliest | tonumber? // null), fs_used_B: ($fs | tonumber? // null), du: $du}' >>"$STATE/disk-checkpoints.jsonl"
  verify_h=$h verify_name=$1 verify_tries=0
  disk_json
  put disk "$STATE/disk.json" # completed checkpoints survive a later failure of the run or the VM
}
disk_compact() { # full manual compaction of every database directory, then du again
  local -a dirs=()
  local f t=$SECONDS ok=true
  [[ -n ${compact_tool:-} ]] || return 0
  for f in "$HOMEDIR"/data/*/CURRENT "$HOMEDIR"/data/*/*/CURRENT; do
    [[ ! -e $f ]] || dirs+=("${f%/CURRENT}")
  done
  ((${#dirs[@]})) || return 0
  as_bench "$compact_tool" "${dirs[@]}" >"$STATE/disk-compact.log" 2>&1 || ok=false
  sync || true
  disk_du "$STATE/disk-du-c-compacted.tsv"
  jq -nc --argjson ok "$ok" --argjson s "$((SECONDS - t))" --arg fs "$(disk_fs_used)" --argjson du "$(bench_du_json "$STATE/disk-du-c-compacted.tsv")" \
    --arg dirs "$(printf '%s\n' "${dirs[@]#"$DATA"/}")" \
    '{ok: $ok, seconds: $s, databases: ($dirs | split("\n")), fs_used_B: ($fs | tonumber? // null), du: $du}' >"$STATE/disk-compacted.json"
  disk_json
  put disk "$STATE/disk.json"
}
disk_json() { # disk.json: schedule, start, every completed checkpoint with its verification
  local inside=false
  [[ ! -d $HOMEDIR/bin ]] || inside=true
  jq -n --arg arm "$arm" --argjson start_at "$start_at" --arg started "${node_start_epoch:-}" --arg starts "${attempt_starts:-}" \
    --argjson b "$((range_start + disk_b_blocks))" --argjson c "$((range_start + disk_blocks))" --argjson inside "$inside" --argjson attempts "${sync_attempts:-0}" \
    --slurpfile cps <(cat "$STATE/disk-checkpoints.jsonl" 2>/dev/null) --slurpfile ver <(cat "$STATE/disk-verify.jsonl" 2>/dev/null) \
    --slurpfile compacted <(cat "$STATE/disk-compacted.json" 2>/dev/null) '
    {arm: $arm, start_at: $start_at, node_start_epoch: ($started | tonumber? // null),
     attempt_starts: ($starts | [splits(" +") | select(. != "") | tonumber]),
     schedule: {a: "restore", b: $b, c: $c}, bin_inside_home: $inside, sync_attempts: $attempts,
     checkpoints: [$cps[] | . as $cp | ($ver | map(select(.name == $cp.name))[0] // {verified: false}) as $v
       | $cp + ($v | del(.name))
       | .earliest_block //= $v.after_restart.earliest_block
       | .app_versions = $v.after_restart.app_versions
       | .compacted = (if $cp.name == "c" then $compacted[0] else null end)]}' >"$STATE/disk.json"
}
run_disk() {
  local -a names=(a b c) halts=("$trust_height" "$((range_start + disk_b_blocks + 1))" "$((range_start + disk_blocks + 1))")
  local i
  phase=wait-start; t0=$(mono); poll_s=5
  unit_props=(-p RemainAfterExit=yes) # a clean halt leaves the unit active (exited), not gone
  past_units=() verify_h='' verify_name='' verify_tries=0 last_sample=-300 node_start_epoch='' attempt_starts='' sync_attempts=0
  : >"$STATE/disk-checkpoints.jsonl"
  : >"$STATE/disk-verify.jsonl"
  rm -f "$STATE/disk-compacted.json"
  if [[ -n $DRY ]]; then
    start_unit node-a "${node_cmd[@]}"
    disk_json
    return 0
  fi
  disk_json
  cp -a "$HOMEDIR/data" "$DATA/data.init" # the initialised data directory, for a state-sync retry
  # Both nodes of a pair start at the same second, whichever built first.
  (($(now) <= start_at)) || { reason=missed_start_time; return 1; }
  status wait-start force
  while (($(now) < start_at)); do sleep 1; done
  node_start_epoch=$(now) attempt_starts=$node_start_epoch
  for i in 0 1 2; do
    disk_set_halt "${halts[i]}"
    units=(); phase=to-${names[i]}
    start_unit "node-${names[i]}" "${node_cmd[@]}" || { reason=start_failed; return 1; }
    if ((i == 0)); then
      # A state sync without progress (no snapshot offered, a stalled chunk
      # fetch) is wiped and started again: at most six attempts.
      sync_attempts=1
      until disk_loop "${DISK_SYNC_STALL_S:-900}"; do
        if [[ $reason != stalled ]] || ((sync_attempts >= 6)); then disk_json; return 1; fi
        sync_attempts=$((sync_attempts + 1)) reason=''
        run systemctl stop "${units[0]}" || true
        past_units+=("${units[0]}")
        rm -rf "$HOMEDIR/data" && cp -a "$DATA/data.init" "$HOMEDIR/data"
        units=()
        # The start-skew check compares the attempt that produces checkpoint a.
        node_start_epoch=$(now) attempt_starts+=" $node_start_epoch"
        start_unit "node-a$sync_attempts" "${node_cmd[@]}" || { reason=start_failed; return 1; }
      done
    else
      disk_loop 900 || { disk_json; return 1; }
    fi
    phase=checkpoint-${names[i]}; status "$phase" force
    disk_checkpoint "${names[i]}" || { disk_json; return 1; }
    if [[ ${names[i]} == c ]]; then
      phase=compact; status "$phase" force
      disk_compact
    fi
  done
  disk_set_halt 0
  units=(); phase=verify-c
  start_unit node-verify "${node_cmd[@]}" || { reason=start_failed; return 1; }
  disk_loop 900 || { disk_json; return 1; }
  disk_json
}

# --- execution campaign --------------------------------------------------------
# B1 phase A (docs/benchmarks/replay-and-node-benchmarks.md) on an otherwise
# idle VM: gen-chain.sh records one heavy chain with a Go validator, then
# run.sh replays the recording through Go celestia-appd and celestia-rs over
# the ABCI socket, one after the other. No mainnet node runs.
run_logged() { # run_logged LOG CMD...: like run, with the output in LOG
  if [[ -n $DRY ]]; then printf '%s\n' "$*" >>"$STATE/plan"; else "$@" >"$LOG_TO" 2>&1; fi
}
run_execution() {
  local b=$DATA/b1 t
  local -a envs=(env -C "$exec_src" DEVNET_BIN="$exec_bin" DEVNET_PORT_OFFSET=21000 BENCH_DIR="$b")
  # RocksDB and Pebble keep many files open; a step that hangs ends before the publishing deadline.
  local -a bounded=(bash -c 'ulimit -n 65536 && exec "$@"' _ timeout --kill-after=60)
  phase=gen-chain; status "$phase" force; t=$SECONDS
  LOG_TO=$STATE/gen-chain.log run_logged "${bounded[@]}" "$(($(now) < deadline ? deadline - $(now) : 1))" \
    "${envs[@]}" bash conformance/bench/gen-chain.sh || { reason=gen_chain_failed; execution_json; return 1; }
  gen_chain_s=$((SECONDS - t))
  phase=replay; status "$phase" force; t=$SECONDS
  LOG_TO=$STATE/replay.log run_logged "${bounded[@]}" "$(($(now) < deadline ? deadline - $(now) : 1))" \
    "${envs[@]}" BENCH_PHASES=A CELESTIA_RS="$bin" bash conformance/bench/run.sh || { reason=replay_failed; execution_json; return 1; }
  replay_s=$((SECONDS - t))
  execution_json
  [[ -z $DRY ]] || return 0
  jq -e '[.go, .rs] | all(type == "object" and .app_hash_compared > 0 and .app_hash_mismatches == 0)' "$STATE/execution.json" >/dev/null ||
    { reason=app_hash_mismatch_or_missing_replay; return 1; }
}
execution_json() { # execution.json: both replays' metrics, the recorded chain, tools and checksums
  local res=$DATA/b1/results results='{}'
  results=$(bench_execution_json "$res") || results='{}'
  # The per-height replay files stay on the VM: they would exceed the guest-attribute budget.
  cp "$res/results.md" "$DATA/b1/chain/meta.json" "$STATE/" 2>/dev/null || true
  jq -n --argjson results "$results" --arg app "$BENCH_EXEC_APP_VERSION" --arg core "$BENCH_EXEC_CORE_VERSION" \
    --arg go "$BENCH_EXEC_GOTOOLCHAIN" --arg gen "${gen_chain_s:-}" --arg replay "${replay_s:-}" \
    --arg results_md "$(cat "$res/results.md" 2>/dev/null)" --slurpfile meta <(cat "$DATA/b1/chain/meta.json" 2>/dev/null) \
    --slurpfile appd <(cat "$exec_bin/celestia-appd.build.json" 2>/dev/null) --slurpfile core_build <(cat "$exec_bin/cometbft.build.json" 2>/dev/null) \
    --arg bins "$(cat "$STATE/execution-bins.tsv" 2>/dev/null)" '
    $results + {app_version: $app, core_version: $core, go_toolchain: $go, phases: "A",
      gen_chain_s: ($gen | tonumber? // null), replay_s: ($replay | tonumber? // null), chain: $meta[0],
      go_builds: {"celestia-appd": $appd[0], cometbft: $core_build[0]},
      sha256: ($bins | [splits("\n") | select(. != "") | split("\t") | {key: .[0], value: .[1]}] | from_entries),
      results_md: $results_md}' >"$STATE/execution.json"
}

# --- recovery campaign ----------------------------------------------------------
# 1. Both nodes of a pair start state sync in the same second (start_at) and
#    run to the verified tip. 2. They follow the chain and halt at the common
#    height H (committing H, refusing H+1); a node not at tip before H fails.
# 3. Both stay stopped until the common restart time. 4. Both restart in the
#    same second on the same home, state sync and halt height off, and run to
#    the verified tip again; the app hash at a common height after H is
#    checked against the reference RPC. Each phase has its own unit, so its
#    memory peak and CPU time are that unit's.
unit_usage() { # unit_usage UNIT: "memory.peak cpu_usec" of one service of the slice
  local d=$SLICE/$1.service
  echo "$(cat "$d/memory.peak" 2>/dev/null || echo -) $(awk '/^usage_usec/ {print $2}' "$d/cpu.stat" 2>/dev/null || echo -)"
}
recovery_log_epoch() { # recovery_log_epoch PATTERN: time of the first matching line of the current unit's log
  journalctl -u "${units[0]}" --no-pager -o short-unix -g "$1" 2>/dev/null | awk '$1 ~ /^[0-9]+(\.[0-9]+)?$/ {print $1; exit}'
}
recovery_json() { # recovery.json: the schedule and every completed phase
  jq -n --argjson start_at "$start_at" --argjson halt_height "$halt_h" --argjson restart_at "$restart_at" --argjson check_height "$check_h" \
    --slurpfile sync <(cat "$STATE/recovery-sync.json" 2>/dev/null) --slurpfile at_tip <(cat "$STATE/recovery-at_tip.json" 2>/dev/null) \
    --slurpfile catchup <(cat "$STATE/recovery-catchup.json" 2>/dev/null) '
    {schedule: {start_at: $start_at, halt_height: $halt_height, restart_at: $restart_at, check_height: $check_height},
     sync: $sync[0], at_tip: $at_tip[0], catchup: $catchup[0]}' >"$STATE/recovery.json"
}
recovery_publish() { recovery_json; put recovery "$STATE/recovery.json"; }
recovery_sync_until() { # the tip, or past H without it
  at_tip && return 0
  [[ $height =~ ^[0-9]+$ ]] && ((height >= halt_h)) && return 0
  [[ -n $(disk_halt_log_height) ]]
}
# recovery_usage START_EPOCH UNIT VERIFY_JSON: the common fields of a timed phase
recovery_usage() {
  local peak cpu
  read -r peak cpu < <(unit_usage "$2")
  jq -nc --argjson start "$1" --arg tip_t "${tip_t:-}" --arg tip_h "${tip_h:-}" --arg peak "$peak" --arg cpu "$cpu" \
    --arg rss "$(bench_max "$STATE/polls.tsv" 6 2>/dev/null)" --argjson verify "$3" '
    {start_epoch: $start, tip_s: ($tip_t | tonumber? // null), tip_h: ($tip_h | tonumber? // null),
     mem_peak_B: ($peak | tonumber? // null), rss_peak_KiB: ($rss | tonumber? // null), cpu_usec: ($cpu | tonumber? // null), verify: $verify}'
}
recovery_sync() {
  local started v ok=true offered restored snap
  tip_t='' tip_h=''
  started=$(now) t0=$(mono); units=(); phase=sync
  start_unit node-sync "${node_cmd[@]}" || { reason=start_failed; return 1; }
  measure 5 3600 recovery_sync_until || return 1
  if ! at_tip || ((tip_h >= halt_h)); then reason=not_at_tip_before_halt; return 1; fi
  phase=sync-verify
  verify_block_id || ok=false
  v=$(cat "$STATE/verify-tip.json" 2>/dev/null) || v=null
  mv -f "$STATE/verify-tip.json" "$STATE/recovery-verify-sync.json" 2>/dev/null || true
  offered=$(recovery_log_epoch 'Offering snapshot') || offered=''
  restored=$(recovery_log_epoch 'Snapshot restored') || restored=''
  snap=$(disk_snapshot_log_height) || snap=''
  recovery_usage "$started" "${units[0]}" "$v" | jq -c --arg o "$offered" --arg r "$restored" --arg snap "$snap" --argjson s "$started" '
    def n: tonumber? // null;
    . + {snapshot: ($snap | n), discovery_s: (($o | n) as $o | if $o then $o - $s else null end),
         restore_s: (($o | n) as $o | ($r | n) as $r | if $o and $r then $r - $o else null end)}' >"$STATE/recovery-sync.json"
  recovery_publish
  [[ $ok == true ]] || { reason=tip_block_id_mismatch_or_unavailable; return 1; }
}
recovery_at_tip() {
  local h app='' logged='' best=0 since=$SECONDS
  phase=at-tip
  while :; do
    poll
    status "$phase"
    if [[ $height =~ ^[0-9]+$ ]] && ((height > best)); then best=$height since=$SECONDS; fi
    if h=$(node_app_height) && [[ $h =~ ^[0-9]+$ ]]; then app=$h; fi
    if h=$(disk_halt_log_height) && [[ $h =~ ^[0-9]+$ ]]; then logged=$h; break; fi
    if [[ $app =~ ^[0-9]+$ ]] && ((app > halt_h)); then break; fi
    disk_unit_running || { reason=service_exited; return 1; }
    (($(now) < deadline)) || { reason=deadline; return 1; }
    ((SECONDS - since < 600)) || { reason=stalled; return 1; }
    if [[ $height =~ ^[0-9]+$ ]] && ((height >= halt_h - 4)); then sleep 1; else sleep 5; fi
  done
  halted_at=$(now)
  # A node that exited at its halt left no RPC: its last committed height is one below the logged halt.
  if [[ ! $app =~ ^[0-9]+$ || ($logged =~ ^[0-9]+$ && $app -lt $((logged - 1))) ]] && [[ $logged =~ ^[0-9]+$ ]]; then app=$((logged - 1)); fi
  local u
  for u in "${units[@]}"; do run systemctl stop "$u" || true; done
  past_units+=("${units[@]}")
  sync || true
  jq -nc --arg app "$app" --arg logged "$logged" --argjson at "$halted_at" \
    '{final_app_height: ($app | tonumber? // null), halt_log_height: ($logged | tonumber? // null), halted_epoch: $at}' >"$STATE/recovery-at_tip.json"
  recovery_publish
  [[ $app == "$halt_h" ]] || { reason=wrong_halt_height:$app; return 1; }
}
recovery_catchup() {
  local started from=$halt_h v ok=true
  ((halted_at < restart_at)) || { reason=halted_after_restart_time; return 1; }
  phase=downtime; status "$phase" force
  while (($(now) < restart_at)); do sleep 1; done
  mv -f "$STATE/polls.tsv" "$STATE/polls-sync.tsv"
  bench_toml_set "$HOMEDIR/config/config.toml" statesync enable false
  bench_toml_set "$HOMEDIR/config/app.toml" "" halt-height 0
  tip_t='' tip_h=''
  started=$(now) t0=$(mono); units=(); phase=catchup
  start_unit node-catchup "${node_plain[@]}" || { reason=start_failed; return 1; }
  measure 5 900 at_tip || return 1
  phase=catchup-verify
  verify_block_id || ok=false
  v=$(cat "$STATE/verify-tip.json" 2>/dev/null) || v=null
  recovery_usage "$started" "${units[0]}" "$v" | jq -c --argjson from "$from" '. + {from_height: $from,
    blocks: (if .tip_h then .tip_h - $from else null end),
    blocks_per_s: (if .tip_h and .tip_s and .tip_s > 0 then ((.tip_h - $from) / .tip_s * 100 | round / 100) else null end)}' \
    >"$STATE/recovery-catchup.json"
  recovery_check || ok=false
  jq -c --slurpfile c "$STATE/recovery-check.json" '. + {check: $c[0]}' "$STATE/recovery-catchup.json" >"$STATE/recovery-catchup.tmp" &&
    mv "$STATE/recovery-catchup.tmp" "$STATE/recovery-catchup.json"
  recovery_publish
  [[ $ok == true ]] || { reason=${reason:-tip_block_id_mismatch_or_unavailable}; return 1; }
}
# recovery_check: block ID of the check height and the app hash in the next
# header, local against the reference RPC (tried up to 30 times).
recovery_check() {
  local x=$check_h ours='' our_app='' theirs='' their_app='' r i
  for ((i = 0; i < 30; i++)); do
    read -r ours our_app < <(rpc "$LOCAL/block?height=$((x + 1))" |
      jq -r '[.result.block.header.last_block_id.hash // "", .result.block.header.app_hash // ""] | join(" ")') || ours='' our_app=''
    for r in "${BENCH_REF_RPCS[@]}"; do
      theirs=$(rpc "$r/block?height=$x" | jq -r '.result.block_id.hash // empty') || theirs=''
      their_app=$(rpc "$r/block?height=$((x + 1))" | jq -r '.result.block.header.app_hash // empty') || their_app=''
      [[ -z $theirs || -z $their_app ]] || break
    done
    [[ -z $ours || -z $our_app || -z $theirs || -z $their_app ]] || break
    sleep 2
  done
  jq -nc --argjson h "$x" --arg o "$ours" --arg t "$theirs" --arg oa "$our_app" --arg ta "$their_app" \
    '{height: $h, block_id: $o, reference_block_id: $t, app_hash_next: $oa, reference_app_hash_next: $ta,
      match: ($o != "" and $o == $t and $oa != "" and $oa == $ta)}' >"$STATE/recovery-check.json"
  jq -e .match "$STATE/recovery-check.json" >/dev/null || { reason=app_hash_check_mismatch; return 1; }
}
run_recovery() {
  unit_props=(-p RemainAfterExit=yes) # a clean halt leaves the unit active (exited), not gone
  past_units=() poll_s=5 halted_at=''
  rm -f "$STATE"/recovery-*.json
  if [[ -n $DRY ]]; then
    start_unit node-sync "${node_cmd[@]}"
    recovery_json
    return 0
  fi
  recovery_json
  (($(now) <= start_at)) || { reason=missed_start_time; return 1; }
  phase=wait-start; status "$phase" force
  while (($(now) < start_at)); do sleep 1; done
  local rc=0
  recovery_sync && recovery_at_tip && recovery_catchup || rc=1
  recovery_json
  return "$rc"
}

verify_block_id() { # chain ID and block ID at the local height against the reference
  local h ours theirs chain
  h=$(rpc "$LOCAL/status" | jq -r .result.sync_info.latest_block_height)
  chain=$(rpc "$LOCAL/status" | jq -r .result.node_info.network)
  ours=$(rpc "$LOCAL/block?height=$h" | jq -r '.result.block_id.hash // empty')
  theirs=$(rpc "${BENCH_REF_RPCS[0]}/block?height=$h" | jq -r '.result.block_id.hash // empty')
  jq -nc --arg c "$chain" --arg o "$ours" --arg t "$theirs" --arg h "$h" \
    '{height: $h, chain_id: $c, local_block_id: $o, reference_block_id: $t, match: ($c == "celestia" and $o != "" and $o == $t)}' >"$STATE/verify-tip.json"
  jq -e .match "$STATE/verify-tip.json" >/dev/null
}

# --- results ----------------------------------------------------------------
# Poll-derived milestones (resolution: the poll interval). CometBFT serves RPC
# only after its ABCI handshake, so rpc_up_s includes InitChain on Go.
timings() {
  awk -v h="$height_target" '$2 !~ /^[0-9]+$/ { next }
    !u { printf "rpc_up_s=%s ", $1; u = 1 }
    $2 >= h && !t { printf "target_s=%s target_seen=%s ", $1, $2; t = 1 }
    f && $2 > f && !a { printf "first_advance_s=%s ", $1; a = 1 }
    $2 >= 1 && !f { printf "first_height_s=%s first_height=%s ", $1, $2; f = $2 }' "$STATE/polls.tsv" 2>/dev/null || true
}

finish() {
  trap - ERR
  local peak="{}" u
  for u in "${units[@]}"; do
    peak=$(jq -c --arg u "$u" --arg v "$(cat "$SLICE/$u.service/memory.peak" 2>/dev/null)" '. + {($u): $v}' <<<"$peak")
  done
  local slice_peak cpu
  slice_peak=$(cat "$SLICE/memory.peak" 2>/dev/null || true)
  cpu=$(awk '/^usage_usec/ {print $2}' "$SLICE/cpu.stat" 2>/dev/null || true)
  local -a log_units=("${units[@]}" ${past_units[@]+"${past_units[@]}"})
  if [[ -n ${sync_unit_peak:-} ]]; then
    log_units+=(bench-node)
    peak=$(jq -c --arg v "$sync_unit_peak" '. + {"bench-node":$v}' <<<"$peak")
    ((sync_peak <= ${slice_peak:-0})) || slice_peak=$sync_peak
    cpu=$((${cpu:-0} + ${cpu_offset:-0}))
  fi
  for u in "${units[@]}"; do run systemctl stop "$u" || true; done
  [[ -n $DRY ]] || for u in "${log_units[@]}"; do journalctl -u "$u" -o short-iso-precise --no-pager >"$STATE/$u.log" || true; done
  local snap
  snap=$(grep -hoE 'Snapshot restored.*height[=: "]+[0-9]+' "$STATE"/bench-*.log 2>/dev/null | grep -oE '[0-9]+$' | head -1 || true)
  du -sB1 "$HOMEDIR" "$HOMEDIR"/data/* "$DATA"/bridge 2>/dev/null >"$STATE/du.txt" || true
  local rss_max disk_max mem_max
  rss_max=$(bench_max "$STATE/polls.tsv" 6 2>/dev/null || true)
  disk_max=$(bench_max "$STATE/polls.tsv" 7 2>/dev/null || true)
  mem_max=$(bench_max "$STATE/polls.tsv" 5 2>/dev/null || true)
  if [[ -s $STATE/da-memory.tsv ]]; then
    rss_max=$(printf '%s\n' "$rss_max" "$(bench_max "$STATE/da-memory.tsv" 3)" | sort -nr | head -1)
    disk_max=$(printf '%s\n' "$disk_max" "$(bench_max "$STATE/da-memory.tsv" 7)" | sort -nr | head -1)
    mem_max=$(printf '%s\n' "$mem_max" "$(bench_max "$STATE/da-memory.tsv" 2)" | sort -nr | head -1)
  fi
  jq -n --arg campaign "$campaign" --arg role "$role" --arg name "$name" --arg outcome "$outcome" --arg reason "$reason" \
    --arg last_height "$(awk '$2 ~ /^[0-9]+$/ {h = $2} END {print h}' "$STATE/polls.tsv" 2>/dev/null)" \
    --arg target "$height_target" --arg tip_t "$tip_t" --arg tip_h "$tip_h" --arg snapshot "$snap" \
    --arg rust_commit "$rust_commit" --arg go_commit "${go_commit:-$BENCH_GO_COMMIT}" --arg node_commit "${node_commit:-}" \
    --arg bin_sha "${bin_sha:-}" --arg bin_size_B "${bin_size:-}" --arg bin_stripped_B "${bin_stripped:-}" --arg node_sha "${node_sha:-}" --arg toolchain "${toolchain:-}" \
    --arg trust_height "$trust_height" --arg trust_hash "$trust_hash" --arg egress "$EGRESS_CAP" \
    --arg sync_peak_B "${sync_peak:-}" --arg sync_tip_rss_KiB "${sync_rss:-}" \
    --arg slice_peak "$slice_peak" --argjson unit_peaks "$peak" --arg cpu_usec "$cpu" \
    --arg rss_peak "$rss_max" --arg mem_max "$mem_max" \
    --arg disk_hwm "$disk_max" --arg end "$(tail -1 "$STATE/polls.tsv" 2>/dev/null)" \
    --arg du "$(cat "$STATE/du.txt")" --arg window "${window_min:-}" --arg window_start_s "${window_start_s:-}" \
    --slurpfile bridge <(cat "$STATE/bridge.json" 2>/dev/null) \
    --arg workload "$([[ $campaign == bridge ]] && echo "share.GetShare(row=0,col=0) at tail and every $BENCH_BRIDGE_STRIDE blocks")" --arg node_tag "$BENCH_NODE_TAG" \
    --arg machine "$(curl -fsS -m 5 -H Metadata-Flavor:Google "$MD/machine-type" 2>/dev/null | sed 's,.*/,,')" \
    --arg kernel "$(uname -r)" --arg cpus "$(nproc)" --arg mem "$(awk '/MemTotal/ {print $2}' /proc/meminfo)" \
    --slurpfile verify <(cat "$STATE"/verify-*.json 2>/dev/null) \
    --arg poll_columns "$POLL_COLUMNS" --arg poll_interval_s "$poll_s" --arg timings "$(timings)" \
    --slurpfile range <(cat "$STATE/range.json" 2>/dev/null) --slurpfile host <(cat "$STATE/host.json" 2>/dev/null) \
    --slurpfile disk <(cat "$STATE/disk.json" 2>/dev/null) --arg arm "${arm:-}" \
    --slurpfile execution <(cat "$STATE/execution.json" 2>/dev/null) --slurpfile recovery <(cat "$STATE/recovery.json" 2>/dev/null) \
    --arg mem_peak_polled "$(bench_max "$STATE/polls.tsv" 10 2>/dev/null)" \
    '$ARGS.named + {verify: $verify, bridge: $bridge[0], range: $range[0], host: $host[0], disk: $disk[0],
      execution: $execution[0], recovery: $recovery[0]}' \
    >"$STATE/summary.json"
  # Guest attributes kept only about 500 KB for each VM in the 2026-11-25
  # runs: chunks after the second were dropped. Two chunks is the budget.
  local RAW_MAX_CHUNKS=2
  # Publish everything if it fits. If not, publish log excerpts in place of
  # the full node logs, and as the last resort the polls alone.
  local n i f
  for f in "$STATE"/bench-*.log; do
    if [[ -e $f ]]; then bench_log_excerpt <"$f" >"${f%.log}.excerpt" || true; fi
  done
  pack() { tar -C "$STATE" -cf "$STATE/raw.tar" --exclude=raw.tar --exclude=attrs --exclude='raw.*' "$@" . 2>/dev/null || true; }
  pack --exclude='*.excerpt'
  n=$(bench_chunk "$STATE/raw.tar" "$STATE/raw" 196608 "$RAW_MAX_CHUNKS") || {
    pack --exclude='bench-*.log'
    n=$(bench_chunk "$STATE/raw.tar" "$STATE/raw" 196608 "$RAW_MAX_CHUNKS")
  } || {
    tail -c 1000000 "$STATE/polls.tsv" >"$STATE/polls.tail.tsv"
    local evidence=(polls.tail.tsv summary.json)
    for f in da-reads.tsv da-memory.tsv da-boundaries.tsv bridge-config.toml range-memory.tsv range.json range-du.txt disk.json disk-samples.tsv disk-compact.log \
      execution.json results.md recovery.json polls-sync.tsv; do [[ ! -f $STATE/$f ]] || evidence+=("$f"); done
    tar -C "$STATE" -cf "$STATE/raw.tar" "${evidence[@]}"
    n=$(bench_chunk "$STATE/raw.tar" "$STATE/raw" 196608 "$RAW_MAX_CHUNKS")
  }
  put summary "$STATE/summary.json"
  for ((i = 0; i < n; i++)); do put "raw-$i" "$STATE/raw.$i"; done
  printf '%s' "$n" >"$STATE/raw-count" && put raw-count "$STATE/raw-count"
  status "done-$outcome" force
}

# With set -E, subshells inherit the ERR trap. Only the main shell may act
# on it: a failing command or process substitution (a poll before the RPC
# is up, a tip not yet reached) must not run finish and stop the node.
arm_err_trap() {
  main_pid=$BASHPID
  trap '[[ $BASHPID != "$main_pid" ]] || { reason=${reason:-"error in $phase at line $LINENO"}; outcome=failed; finish; exit 1; }' ERR
}

main() {
  mkdir -p "$STATE"
  if [[ -z $DRY && ${BENCH_DETACHED:-} != 1 ]]; then # the startup script re-runs on boot
    bench_claim_driver "$STATE" || exit 0
    curl -fsS -m 10 -H Metadata-Flavor:Google "$MD/attributes/startup-script" >"$STATE/run.sh"
    exec systemd-run --unit=bench-driver --setenv=BENCH_DETACHED=1 bash "$STATE/run.sh"
  fi
  read_inputs
  units=() height='' phase=start poll_s=''
  arm_err_trap
  setup
  if [[ $campaign == execution ]]; then build_execution; else build; configure; fi
  if "run_${campaign//-/_}"; then outcome=${DRY:+dry_run}; outcome=${outcome:-ok}; else outcome=failed; fi
  finish
  [[ $outcome != failed ]]
}
# Run unless sourced (the guest agent may also run this through bash -c).
if [[ -z ${BASH_SOURCE[0]:-} || ${BASH_SOURCE[0]} == "$0" ]]; then main "$@"; fi
