#!/usr/bin/env bash
# Fresh runtime-identity capture (#184) against the target oracle.
#
#   ORACLE_BIN=$DEVNET_BIN/celestia-appd MAINNET_OBSERVATION=<fresh observation> \
#   OUT=<new empty dir> conformance/node-metadata/record.sh
#
# Two isolated loopback validators of the target (conformance/devnet/lib-mixed.sh)
# peer with each other, so net_info and dump_consensus_state hold a peer.
# record.py then records status, net_info, abci_info, the app version query and
# both consensus-state routes from node 0. The release comes only from
# oracle.py; the package is bound to it with oracle.py write-receipt and
# checked with verify.py --target.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
source "$ROOT/conformance/mainnet-rpc/target-node.sh"
target_preflight
PATH=$(dirname "$ORACLE_BIN"):$PATH
export PATH
# shellcheck disable=SC2034 # PIDS and RS are read by lib-mixed.sh.
PIDS=()
# shellcheck disable=SC2034
RS=unused
# shellcheck source=../devnet/lib-mixed.sh
source "$ROOT/conformance/devnet/lib-mixed.sh"
trap 'cleanup; target_cleanup' EXIT
make_net "$TARGET_WORK" rs-node-metadata-1 "go go" "5000000000 5000000000"
for i in 0 1; do
  sed -i 's/0\.0\.0\.0:/127.0.0.1:/g' "$TARGET_WORK/n$i/config/config.toml" "$TARGET_WORK/n$i/config/app.toml"
  start_node "$TARGET_WORK" "$i"
done
wait_height "$TARGET_WORK" 0 3 180
# Both validators must be connected before the peer fields are recorded.
for _ in $(seq 1 60); do
  [ "$(curl -fsS "$(rpc "$TARGET_WORK" 0)/net_info" | python3 -c 'import json,sys; print(json.load(sys.stdin)["result"]["n_peers"])')" = 1 ] && break
  sleep 1
done
python3 "$ROOT/conformance/node-metadata/record.py" --rpc "$(rpc "$TARGET_WORK" 0)" --binary "$ORACLE_BIN" \
  --genesis "$TARGET_WORK/n0/config/genesis.json" --output "$OUT/consensus.json"
cp "$TARGET_WORK/n0/config/genesis.json" "$OUT/genesis.json"
target_finish node-metadata conformance/node-metadata/record.py conformance/node-metadata/record.sh \
  conformance/devnet/lib-mixed.sh
python3 "$ROOT/conformance/node-metadata/verify.py" --target "$OUT"
