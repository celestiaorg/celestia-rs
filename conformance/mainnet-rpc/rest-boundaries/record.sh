#!/usr/bin/env bash
# Fresh REST height-boundary capture (#191) against the target oracle.
#
#   ORACLE_BIN=$DEVNET_BIN/celestia-appd MAINNET_OBSERVATION=<fresh observation> \
#   OUT=<new empty dir> conformance/mainnet-rpc/rest-boundaries/record.sh
#
# One isolated loopback validator commits CAPTURE_HEIGHT blocks and halts.
# The app then serves that state without CometBFT, so every answer is at one
# height. The release comes only from oracle.py; the package is bound to it
# with oracle.py write-receipt and checked with verify.py --target.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
source "$ROOT/conformance/mainnet-rpc/target-node.sh"
target_preflight
target_node_init rs-devnet-1
target_node_run_to "${CAPTURE_HEIGHT:-20}"
target_node_start_standalone
target_state "$OUT/go-state.json"
python3 "$ROOT/conformance/mainnet-rpc/rest-boundaries/capture.py" --port "$(target_rest_port)" \
  --out "$OUT/rest-heights.json"
target_state "$TARGET_WORK/state-after.json"
cmp "$OUT/go-state.json" "$TARGET_WORK/state-after.json"
target_node_stop
cp "$TARGET_HOME/config/genesis.json" "$OUT/genesis.json"
cp "$TARGET_HOME/config/app.toml" "$OUT/app.toml"
target_finish rest-heights conformance/mainnet-rpc/rest-boundaries/capture.py \
  conformance/mainnet-rpc/rest-boundaries/record.sh
python3 "$ROOT/conformance/mainnet-rpc/rest-boundaries/verify.py" --target "$OUT"
