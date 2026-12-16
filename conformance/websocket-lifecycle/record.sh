#!/usr/bin/env bash
set -euo pipefail

# Capture both CORS modes of the WebSocket lifecycle (#190) from the target
# oracle (conformance/mainnet-rpc/oracle.py) into a new package:
#
#   ORACLE_BIN=$DEVNET_BIN/celestia-appd MAINNET_OBSERVATION=<fresh observation> \
#   OUT=<new empty dir> conformance/websocket-lifecycle/record.sh
#
# ORACLE_BIN must be the build-bins.sh ledger build of the target, with its
# .build.json receipt. The package is bound to the target with
# oracle.py write-receipt and checked with verify.py --target. The retained
# historical capture in testdata/ is never rewritten; its capture-time
# recorder is kept under conformance/mainnet-rpc/<release>/sources.
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)
RPC_PORT=${RPC_PORT:-28657}
source "$ROOT/conformance/mainnet-rpc/target-node.sh"
target_preflight
OUT=$(cd "$OUT" && pwd)
cd "$HERE"
CHAIN_ID=ws190-1

P2P_PORT=$((RPC_PORT - 1)); PPROF_PORT=$((RPC_PORT - 20597))
GRPC_PORT=$((RPC_PORT - 17567)); API_PORT=$((RPC_PORT - 25340))
HOME_DIR=$TARGET_HOME
start_node() {
  "$ORACLE_BIN" start --force-no-bbr --home "$HOME_DIR" >>"$TARGET_WORK/node.log" 2>&1 & TARGET_PID=$!
  for _ in $(seq 1 30); do
    if curl -fsS "http://127.0.0.1:$RPC_PORT/status" >/dev/null 2>&1; then return; fi
    kill -0 "$TARGET_PID"; sleep 1
  done
  return 1
}

mkdir -p "$OUT/oracle"
"$ORACLE_BIN" init ws190 --chain-id "$CHAIN_ID" --home "$HOME_DIR" >/dev/null
for key in val0 user0 user1; do "$ORACLE_BIN" keys add "$key" --home "$HOME_DIR" --keyring-backend test >/dev/null 2>&1; done
for key in val0 user0 user1; do
  address=$("$ORACLE_BIN" keys show "$key" --address --home "$HOME_DIR" --keyring-backend test)
  "$ORACLE_BIN" genesis add-genesis-account "$address" 1000000000000utia --home "$HOME_DIR" >/dev/null
done
"$ORACLE_BIN" genesis gentx val0 5000000000utia --chain-id "$CHAIN_ID" \
  --keyring-backend test --fees 500000utia --home "$HOME_DIR" >/dev/null
"$ORACLE_BIN" genesis collect-gentxs --home "$HOME_DIR" >/dev/null

python3 - "$HOME_DIR/config/config.toml" "$HOME_DIR/config/app.toml" \
  "$RPC_PORT" "$P2P_PORT" "$PPROF_PORT" "$GRPC_PORT" "$API_PORT" <<'PY'
import pathlib,re,sys
config,app=map(pathlib.Path,sys.argv[1:3]);rpc,p2p,pprof,grpc,api=sys.argv[3:]
s=config.read_text().replace("tcp://127.0.0.1:26657",f"tcp://127.0.0.1:{rpc}")
s=s.replace("tcp://0.0.0.0:26656",f"tcp://127.0.0.1:{p2p}").replace("localhost:6060",f"127.0.0.1:{pprof}")
values={"cors_allowed_origins":'["https://allowed.example"]',"max_subscription_clients":"3",
 "experimental_subscription_buffer_size":"100","experimental_websocket_write_buffer_size":"100",
 "experimental_close_on_slow_client":"true","max_body_bytes":"1000000"}
for name,value in values.items():s=re.sub(rf"^{name} = .*$",f"{name} = {value}",s,flags=re.M)
config.write_text(s)
s=app.read_text().replace("localhost:9090",f"127.0.0.1:{grpc}")
s=s.replace("0.0.0.0:9090",f"127.0.0.1:{grpc}").replace("tcp://localhost:1317",f"tcp://127.0.0.1:{api}")
app.write_text(s)
PY
cp "$HOME_DIR/config/genesis.json" "$OUT/oracle/genesis.json"
cp "$HOME_DIR/config/config.toml" "$OUT/oracle/config-cors-enabled.toml"
cp "$HOME_DIR/config/app.toml" "$OUT/oracle/app.toml"

identity=(-app "$APP_VERSION" -app-commit "$ORACLE_APP_COMMIT" -core "$CORE_VERSION"
  -sdk "$ORACLE_SDK" -go "$ORACLE_GO_TOOLCHAIN")
start_node
go run . "${identity[@]}" -rpc "http://127.0.0.1:$RPC_PORT" -pprof "http://127.0.0.1:$PPROF_PORT" \
  -clients 3 -large-frame-bytes 16777216 -appd "$ORACLE_BIN" -home "$HOME_DIR" \
  -chain-id "$CHAIN_ID" -node "tcp://127.0.0.1:$RPC_PORT" -out "$OUT/go.json"
target_node_stop
sed -i 's/cors_allowed_origins = \["https:\/\/allowed.example"\]/cors_allowed_origins = []/' "$HOME_DIR/config/config.toml"
cp "$HOME_DIR/config/config.toml" "$OUT/oracle/config-cors-disabled.toml"
start_node
go run . "${identity[@]}" -upgrades-only -rpc "http://127.0.0.1:$RPC_PORT" \
  -pprof "http://127.0.0.1:$PPROF_PORT" -out "$OUT/go-cors-disabled.json"
target_node_stop

target_finish websocket-lifecycle conformance/websocket-lifecycle/record.sh \
  conformance/websocket-lifecycle/main.go conformance/websocket-lifecycle/go.mod \
  conformance/websocket-lifecycle/go.sum
python3 "$HERE/verify.py" --target "$OUT"
