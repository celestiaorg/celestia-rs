#!/usr/bin/env bash
# Fresh REST POST, body and protobuf-JSON boundary capture (#191) against the
# target oracle.
#
#   ORACLE_BIN=$DEVNET_BIN/celestia-appd MAINNET_OBSERVATION=<fresh observation> \
#   OUT=<new empty dir> conformance/mainnet-rpc/rest-post-boundaries/record.sh
#
# The target-aware form of the frozen start-source.sh and replay-source.py of
# the retained capture. The isolated app starts without CometBFT on the public
# empty-devnet genesis, takes the public ABCI recording (194 requests, height
# 20) and then serves REST on 127.0.0.1:6317; capture.py sends the 82 requests.
# The recording's chain state keeps its own app version; the software is the
# target. The release comes only from oracle.py; the package is bound to it with
# oracle.py write-receipt and checked with verify.py --target.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
HERE=conformance/mainnet-rpc/rest-post-boundaries
GENESIS=conformance/fixtures/devnet/empty/genesis.json
RECORDING=conformance/fixtures/devnet/empty/abci.rec
REQUESTS=conformance/mainnet-rpc/simulation/requests.json
# The recorded requests carry Host: 127.0.0.1:6317 (REST port 1317 + 5000).
export DEVNET_PORT_OFFSET=5000
source "$ROOT/conformance/mainnet-rpc/target-node.sh"
target_preflight
target_node_init rs-devnet-1
cp "$ROOT/$GENESIS" "$TARGET_HOME/config/genesis.json"
sed -i 's/^pruning = "default"/pruning = "nothing"/' "$TARGET_HOME/config/app.toml"
target_node_start_abci
target_replay "$ROOT/$RECORDING" "$ROOT/$GENESIS" "$OUT/go-state.json"
target_wait_gateway
python3 "$ROOT/$HERE/capture.py" --out "$OUT/rest-post-boundaries.json"
target_state "$TARGET_WORK/state-after.json"
python3 - "$OUT/go-state.json" "$TARGET_WORK/state-after.json" <<'PY'
import json, sys
replayed, after = (json.load(open(path)) for path in sys.argv[1:])
replayed.pop("replayed_requests")
after.pop("replayed_requests", None)
assert replayed == after, "the capture changed the replayed state"
PY
target_node_stop
cp "$TARGET_HOME/config/app.toml" "$OUT/app.toml"
target_finish rest-post "$HERE/capture.py" "$HERE/record.sh" "$GENESIS" "$RECORDING" "$REQUESTS"
python3 "$ROOT/$HERE/verify.py" --target "$OUT"
