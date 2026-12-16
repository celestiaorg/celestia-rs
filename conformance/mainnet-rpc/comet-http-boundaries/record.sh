#!/usr/bin/env bash
# Fresh Comet HTTP boundary capture (#191) against the target oracle.
#
#   ORACLE_BIN=$DEVNET_BIN/celestia-appd MAINNET_OBSERVATION=<fresh observation> \
#   OUT=<new empty dir> conformance/mainnet-rpc/comet-http-boundaries/record.sh
#
# Two isolated loopback validators run the configurations of the retained
# capture: "zero" (no batch limit, 4096-byte body, 256-byte header) on RPC
# port 6320 and "custom" (batch 3, 512-byte body, 256-byte header) on 6330.
# The ports are part of the recorded Host header, so they stay fixed. The
# release comes only from oracle.py; the package is bound to it with
# oracle.py write-receipt and checked with verify_target.py.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../../.." && pwd)
source "$ROOT/conformance/mainnet-rpc/target-node.sh"
target_preflight
OUT=$(cd "$OUT" && pwd)
PIDS=()
stop_all() {
  local pid
  for pid in "${PIDS[@]}"; do kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; done
  PIDS=()
}
trap 'stop_all; target_cleanup' EXIT

start_oracle() { # <name> <rpc port> <p2p port> <batch> <body> <header>
  local name=$1 home=$TARGET_WORK/$1-home chain=rs-$1-1 address
  "$ORACLE_BIN" init "$name" --chain-id "$chain" --home "$home" >/dev/null 2>&1
  "$ORACLE_BIN" keys add val0 --keyring-backend test --home "$home" >/dev/null 2>&1
  address=$("$ORACLE_BIN" keys show val0 -a --keyring-backend test --home "$home")
  "$ORACLE_BIN" genesis add-genesis-account "$address" 1000000000000utia --home "$home" >/dev/null 2>&1
  "$ORACLE_BIN" genesis gentx val0 5000000000utia --chain-id "$chain" --keyring-backend test \
    --fees 500000utia --home "$home" >/dev/null 2>&1
  "$ORACLE_BIN" genesis collect-gentxs --home "$home" >/dev/null 2>&1
  python3 - "$home/config/config.toml" "$home/config/app.toml" "$2" "$3" "$4" "$5" "$6" <<'PY'
import pathlib, re, sys
config, app = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
rpc_port, p2p_port, batch, body, header = map(int, sys.argv[3:])

def replace(section, key, value, text):
    start = text.index(f"[{section}]")
    end = text.find("\n[", start + 1)
    end = len(text) if end < 0 else end
    block, count = re.subn(rf"^{re.escape(key)}\s*=.*$", f"{key} = {value}", text[start:end], count=1, flags=re.M)
    if count != 1:
        raise ValueError(f"missing {section}.{key}")
    return text[:start] + block + text[end:]

text = config.read_text()
for key in ("priv_validator_grpc_laddr", "grpc_laddr", "pprof_laddr"):
    text = re.sub(rf"^{key}\s*=.*$", f'{key} = ""', text, count=1, flags=re.M)
for section, key, value in [
    ("rpc", "laddr", f'"tcp://127.0.0.1:{rpc_port}"'),
    ("rpc", "cors_allowed_origins", '["https://allowed.example"]'),
    ("rpc", "cors_allowed_methods", '["HEAD", "GET", "POST"]'),
    ("rpc", "cors_allowed_headers", '["Origin", "Accept", "Content-Type", "X-Requested-With", "X-Server-Time", "X-Test"]'),
    ("rpc", "max_request_batch_size", str(batch)),
    ("rpc", "max_body_bytes", str(body)),
    ("rpc", "max_header_bytes", str(header)),
    ("p2p", "laddr", f'"tcp://127.0.0.1:{p2p_port}"'),
]:
    text = replace(section, key, value, text)
config.write_text(text)
text = app.read_text()
text = replace("api", "enable", "false", text)
text = replace("grpc", "enable", "false", text)
app.write_text(text)
PY
  gzip -n -c "$home/config/config.toml" >"$OUT/$name-config.toml.gz"
  gzip -n -c "$home/config/genesis.json" >"$OUT/$name-genesis.json.gz"
  gzip -n -c "$home/config/app.toml" >"$OUT/app.toml.gz"
  "$ORACLE_BIN" start --force-no-bbr --home "$home" >>"$TARGET_WORK/$name.log" 2>&1 &
  PIDS+=($!)
  local attempt
  for attempt in $(seq 1 120); do
    if curl -fsS --max-time 2 "http://127.0.0.1:$2/status" 2>/dev/null \
      | python3 -c 'import json,sys; sys.exit(int(json.load(sys.stdin)["result"]["sync_info"]["latest_block_height"]) < 2)' 2>/dev/null; then
      return 0
    fi
    sleep 1
  done
  tail -30 "$TARGET_WORK/$name.log" >&2
  return 1
}

start_oracle zero 6320 6321 0 4096 256
start_oracle custom 6330 6331 3 512 256
python3 "$HERE/observe-local.py" --out "$OUT" zero=6320 custom=6330
python3 "$HERE/capture.py" --zero-port 6320 --custom-port 6330 --out "$OUT/comet-http-boundaries.json" \
  --source "$HERE/record.sh" --source "$MAINNET_OBSERVATION" >"$TARGET_WORK/capture.log"
stop_all
target_finish comet-http conformance/mainnet-rpc/comet-http-boundaries/record.sh \
  conformance/mainnet-rpc/comet-http-boundaries/capture.py \
  conformance/mainnet-rpc/comet-http-boundaries/observe-local.py
python3 "$HERE/verify_target.py" "$OUT"
