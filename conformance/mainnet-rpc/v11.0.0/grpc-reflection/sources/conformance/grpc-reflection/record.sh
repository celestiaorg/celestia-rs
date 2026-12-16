#!/usr/bin/env bash
# Fresh streaming gRPC reflection capture (#200) against the target oracle.
#
#   ORACLE_BIN=$DEVNET_BIN/celestia-appd MAINNET_OBSERVATION=<fresh observation> \
#   OUT=<new empty dir> conformance/grpc-reflection/record.sh
#
# One isolated loopback validator of the target serves the Cosmos SDK gRPC
# listener and the core gRPC listener. capture.go records app.json (SDK,
# v1alpha) and core.json (core, v1 and v1alpha, without the extension lookups
# that crash Go). The node then restarts with 64/128-byte SDK message limits for
# app-limits.json. Each transcript is gzipped with timestamp zero. The release
# comes only from oracle.py; the package is bound to it with oracle.py
# write-receipt and checked with verify.py --target.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
source "$ROOT/conformance/mainnet-rpc/target-node.sh"
target_preflight
CAPTURE=$TARGET_WORK/reflection-capture
(cd "$ROOT/conformance/grpc-reflection" && go build -buildvcs=false -o "$CAPTURE" .)
SDK=127.0.0.1:$(target_grpc_port)
CORE=127.0.0.1:$((9098 + OFF))
target_node_init rs-reflection-1
grep -q "^grpc_laddr = \"tcp://$CORE\"" "$TARGET_HOME/config/config.toml" \
  || { echo "core gRPC listener is not $CORE" >&2; exit 1; }
target_node_start
target_wait_height 2
target_wait_ports "$(target_grpc_port)" "$((9098 + OFF))"
"$CAPTURE" -endpoint "$SDK" -out "$TARGET_WORK/app.json"
python3 - "$TARGET_WORK/app.json" "$TARGET_WORK/reflection-files.json" <<'PY'
import json, sys
json.dump(json.load(open(sys.argv[1]))["candidate_files"], open(sys.argv[2], "w"))
PY
"$CAPTURE" -endpoint "$CORE" -core -extension-lookups=false \
  -seed-files "$TARGET_WORK/reflection-files.json" -out "$TARGET_WORK/core.json"
target_node_stop
sed -i 's/^max-recv-msg-size = .*/max-recv-msg-size = "64"/; s/^max-send-msg-size = .*/max-send-msg-size = "128"/' \
  "$TARGET_HOME/config/app.toml"
target_node_start
target_wait_ports "$(target_grpc_port)"
"$CAPTURE" -endpoint "$SDK" -out "$TARGET_WORK/app-limits.json"
target_node_stop
for name in app core app-limits; do
  gzip -n -9 -c "$TARGET_WORK/$name.json" >"$OUT/$name.json.gz"
done
cp "$TARGET_HOME/config/genesis.json" "$OUT/genesis.json"
cp "$TARGET_HOME/config/app.toml" "$OUT/app-limits.toml"
target_finish grpc-reflection conformance/grpc-reflection/record.sh conformance/grpc-reflection/capture.go \
  conformance/grpc-reflection/go.mod conformance/grpc-reflection/go.sum
python3 "$ROOT/conformance/grpc-reflection/verify.py" --target "$OUT"
