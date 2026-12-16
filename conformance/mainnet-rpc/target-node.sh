# shellcheck shell=bash
# Shared steps of the target-oracle package recorders. Source it from bash.
#
# A recorder calls, in order:
#   target_preflight          the target (oracle.py shell), ORACLE_BIN and
#                             MAINNET_OBSERVATION checks, an empty OUT
#   target_node_init <chain>  one isolated loopback validator in $TARGET_HOME,
#                             ports shifted by $OFF, REST and gRPC enabled
#   target_node_start / target_node_stop / target_wait_height <h>
#   target_node_run_to <h>    commit blocks 1..h, then halt (halt-height)
#   target_node_start_standalone
#                             serve the halted state without CometBFT, so
#                             every answer is at one fixed height
#   target_node_start_abci    the same app before any state: it waits only for
#                             the ABCI listener (then target_replay <abci.rec>
#                             and target_wait_gateway)
#   target_state <file>       ABCI Info of the standalone app
#   target_finish <package> <source>...
#                             binds OUT to the target (oracle.py write-receipt)
#                             and checks it (oracle.py check-package)
#
# The target comes only from conformance/mainnet-rpc/oracle.py; this file has
# no version literal. All writes go to OUT and a temporary work directory.

TARGET_ORACLE=${ROOT:?set ROOT before sourcing target-node.sh}/conformance/mainnet-rpc/oracle.py

target_preflight() {
  ORACLE_BIN=${ORACLE_BIN:?set ORACLE_BIN to the build-bins.sh celestia-appd of the target oracle}
  MAINNET_OBSERVATION=${MAINNET_OBSERVATION:?set MAINNET_OBSERVATION to a fresh observe-mainnet.py output}
  OUT=${OUT:?set OUT to a new empty capture directory}
  OFF=${DEVNET_PORT_OFFSET:-5000}
  # APP_VERSION, CORE_VERSION and ORACLE_* of the one target oracle.
  eval "$(python3 "$TARGET_ORACLE" shell)"
  python3 "$TARGET_ORACLE" check-app-build "$ORACLE_BIN"
  python3 "$TARGET_ORACLE" check-observation "$MAINNET_OBSERVATION"
  mkdir -p "$OUT"
  [ -z "$(ls -A "$OUT")" ] || { echo "OUT must be empty" >&2; exit 1; }
  TARGET_WORK=$(mktemp -d)
  TARGET_HOME=$TARGET_WORK/node
  TARGET_PID=
  trap target_cleanup EXIT
}

target_cleanup() {
  target_node_stop
  rm -rf "$TARGET_WORK"
}

target_rpc() { echo "http://127.0.0.1:$((26657 + OFF))"; }
target_rest_port() { echo $((1317 + OFF)); }
target_grpc_port() { echo $((9090 + OFF)); }

target_node_init() { # <chain-id>
  local chain=$1 address
  "$ORACLE_BIN" init "$ORACLE_LABEL-node" --chain-id "$chain" --home "$TARGET_HOME" >/dev/null 2>&1
  "$ORACLE_BIN" keys add validator --keyring-backend test --home "$TARGET_HOME" >/dev/null 2>&1
  "$ORACLE_BIN" keys add user0 --keyring-backend test --home "$TARGET_HOME" >/dev/null 2>&1
  for key in validator user0; do
    address=$("$ORACLE_BIN" keys show "$key" -a --keyring-backend test --home "$TARGET_HOME")
    "$ORACLE_BIN" genesis add-genesis-account "$address" 100000000000000utia --home "$TARGET_HOME" >/dev/null 2>&1
  done
  "$ORACLE_BIN" genesis gentx validator 5000000000utia --chain-id "$chain" --keyring-backend test \
    --home "$TARGET_HOME" --fees 500000utia >/dev/null 2>&1
  "$ORACLE_BIN" genesis collect-gentxs --home "$TARGET_HOME" >/dev/null 2>&1
  python3 - "$TARGET_HOME" "$OFF" <<'PY'
import pathlib, re, sys
home, off = pathlib.Path(sys.argv[1]), int(sys.argv[2])
for name in ("config.toml", "app.toml"):
    path = home / "config" / name
    text = re.sub(r"((?:127\.0\.0\.1|0\.0\.0\.0|localhost):)(\d{4,5})",
                  lambda m: f"127.0.0.1:{int(m[2]) + off}", path.read_text())
    if name == "config.toml":
        text = re.sub(r"^pex = .*$", "pex = false", text, flags=re.M)
    else:
        for section in ("api", "grpc"):
            start = text.index(f"[{section}]")
            end = text.index("\n[", start + 1)
            text = text[:start] + re.sub(r"^enable = .*$", "enable = true", text[start:end], count=1,
                                         flags=re.M) + text[end:]
    path.write_text(text)
PY
}

target_node_start() {
  "$ORACLE_BIN" start --force-no-bbr --home "$TARGET_HOME" >>"$TARGET_WORK/node.log" 2>&1 &
  TARGET_PID=$!
  target_wait_height 1
}

target_node_run_to() { # <height>: the process exits after it commits <height>
  # The app halts before it executes block halt-height.
  sed -i "s/^halt-height = .*$/halt-height = $(($1 + 1))/" "$TARGET_HOME/config/app.toml"
  "$ORACLE_BIN" start --force-no-bbr --home "$TARGET_HOME" >>"$TARGET_WORK/node.log" 2>&1 &
  TARGET_PID=$!
  local deadline=$((SECONDS + 600))
  while kill -0 "$TARGET_PID" 2>/dev/null; do
    [ "$SECONDS" -lt "$deadline" ] || { tail -30 "$TARGET_WORK/node.log" >&2; return 1; }
    sleep 1
  done
  wait "$TARGET_PID" 2>/dev/null || true
  TARGET_PID=
  sed -i "s/^halt-height = .*$/halt-height = 0/" "$TARGET_HOME/config/app.toml"
}

target_node_start_standalone() {
  target_node_start_abci
  target_wait_gateway
}

target_node_start_abci() {
  "$ORACLE_BIN" start --force-no-bbr --home "$TARGET_HOME" --with-comet=false \
    --address "tcp://127.0.0.1:$((26658 + OFF))" >>"$TARGET_WORK/node.log" 2>&1 &
  TARGET_PID=$!
  target_wait_ports "$((26658 + OFF))"
}

target_replay() { # <abci.rec> <genesis> <out file>: replay public ABCI requests, then ABCI Info
  python3 "$ROOT/conformance/mainnet-rpc/simulation/capture-state.py" --address "127.0.0.1:$((26658 + OFF))" \
    --replay "$1" --genesis "$2" --out "$3"
}

target_wait_gateway() {
  # gRPC, then REST: the REST gateway answers through the gRPC server.
  target_wait_ports "$(target_grpc_port)" "$(target_rest_port)"
  target_wait_gateway_ready
}

target_wait_ports() { # <port>...
  python3 - "$@" <<'PY'
import socket, sys, time
for port in map(int, sys.argv[1:]):
    for _ in range(300):
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=1):
                break
        except OSError:
            time.sleep(0.1)
    else:
        raise SystemExit(f"standalone listener {port} did not start")
PY
}

target_wait_gateway_ready() {
  # The gateway reaches the app through gRPC once both are serving.
  for _ in $(seq 1 100); do
    curl -fsS --max-time 2 "http://127.0.0.1:$(target_rest_port)/cosmos/base/node/v1beta1/config" >/dev/null 2>&1 \
      && return 0
    sleep 0.2
  done
  echo "standalone REST gateway did not reach the app" >&2
  return 1
}

target_state() { # <out file>
  python3 "$ROOT/conformance/mainnet-rpc/simulation/capture-state.py" --address "127.0.0.1:$((26658 + OFF))" \
    --genesis "$TARGET_HOME/config/genesis.json" --out "$1"
}

target_node_stop() {
  [ -z "${TARGET_PID:-}" ] || kill "$TARGET_PID" 2>/dev/null || true
  [ -z "${TARGET_PID:-}" ] || wait "$TARGET_PID" 2>/dev/null || true
  TARGET_PID=
}

target_height() {
  curl -fsS --max-time 5 "$(target_rpc)/status" 2>/dev/null \
    | python3 -c 'import json,sys; print(json.load(sys.stdin)["result"]["sync_info"]["latest_block_height"])' \
    2>/dev/null || echo 0
}

target_wait_height() { # <height>, at most 180 s
  local deadline=$((SECONDS + 180))
  while [ "$SECONDS" -lt "$deadline" ]; do
    kill -0 "$TARGET_PID" 2>/dev/null || { tail -30 "$TARGET_WORK/node.log" >&2; return 1; }
    [ "$(target_height)" -ge "$1" ] && return 0
    sleep 1
  done
  tail -30 "$TARGET_WORK/node.log" >&2
  return 1
}

target_finish() { # <package> <repository-relative capture source>...
  local package=$1 sources=() source
  shift
  for source in "$@" conformance/mainnet-rpc/target-node.sh conformance/mainnet-rpc/oracle.py \
    conformance/mainnet-rpc/simulation/capture-state.py; do
    sources+=(--source "$source")
  done
  go version -m "$ORACLE_BIN" >"$TARGET_WORK/app-build-info.txt"
  python3 "$TARGET_ORACLE" write-receipt --package "$package" --dir "$OUT" \
    --observation "$MAINNET_OBSERVATION" --app-build "$ORACLE_BIN.build.json" \
    --app-build-info "$TARGET_WORK/app-build-info.txt" "${sources[@]}"
  python3 "$TARGET_ORACLE" check-package --package "$package" "$OUT"
}
