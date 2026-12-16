#!/usr/bin/env bash
# Capture a single freshly populated current-release devnet, with exact receipts.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
WORKLOAD=${1:?workload name}
# The one target oracle: APP_VERSION, CORE_VERSION, ORACLE_* (oracle.py).
eval "$(python3 "$ROOT/conformance/mainnet-rpc/oracle.py" shell)"
SCENARIO=$ORACLE_LABEL-closure-$WORKLOAD
: "${MAINNET_OBSERVATION:?fresh observe-mainnet.py output}" "${DEVNET_BIN:?pinned build-bins.sh output}"
: "${POPULATED_REQUESTS_BIN:?built populated_requests example}"
SCRIPT=$ROOT/conformance/devnet/workloads/$WORKLOAD.sh
if [ "$WORKLOAD" = fibre ]; then
  SCRIPT=$ROOT/conformance/devnet/workloads/closure-fibre.sh
  export GENESIS_PATCH=$ROOT/conformance/devnet/workloads/fibre.genesis.py
fi
# Refuse a build or an observation of any release but the target oracle.
python3 "$ROOT/conformance/mainnet-rpc/oracle.py" check-observation "$MAINNET_OBSERVATION"
python3 "$ROOT/conformance/mainnet-rpc/oracle.py" check-builds "$DEVNET_BIN"
export DEVNET_CAPTURE=$ROOT/conformance/mainnet-rpc/module-closure/capture.sh
export DEVNET_DETERMINISTIC=1 DEVNET_KEYS_DIR=$ROOT/conformance/mainnet-rpc/populated-governance/devnet-keys
export SAVE_BLOCKS=1 DEVNET_TX_INDEX=kv
"$ROOT/conformance/devnet/populated-closure.sh" "$SCENARIO" 20 "$SCRIPT"
OUT=$ROOT/conformance/fixtures/devnet/$SCENARIO
cp "$MAINNET_OBSERVATION" "$OUT/capture/mainnet-observation.json"
for tool in celestia-appd cometbft; do
  cp "$DEVNET_BIN/$tool.build.json" "$OUT/capture/$tool-build.json"
  cp "$DEVNET_BIN/$tool.build-info.txt" "$OUT/capture/$tool-build-info.txt"
done
python3 "$ROOT/conformance/mainnet-rpc/module-closure/receipt.py" "$ROOT" "$OUT" "$WORKLOAD"
