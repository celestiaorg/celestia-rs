#!/usr/bin/env bash
# Fresh proxy, TLS and malformed-framing capture (#191) against the target oracle.
#
#   ORACLE_BIN=$DEVNET_BIN/celestia-appd MAINNET_OBSERVATION=<fresh observation> \
#   OUT=<new empty dir> conformance/mainnet-rpc/proxy-tls-framing/record.sh
#
# The target-aware form of the frozen run-source.sh and start-source.sh of the
# retained capture. Its Python capture programs name no release, so they run
# unchanged: this script copies them, campaign.json and the conformance-only TLS
# material from the reviewed directory (verify_target.py --programs) into a work
# directory and runs them
# there, against isolated loopback validators of the target oracle on the ports
# of the retained capture (the HTTP/2 case and the frozen requests name them).
# The release comes only from oracle.py; the package is bound to it with
# oracle.py write-receipt and checked with verify_target.py.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../../.." && pwd)
FROZEN=$(python3 "$HERE/verify_target.py" --programs)
PROGRAMS=(capture-source.py config-probe-source.py observe-local-source.py aggregate-source.py campaign.json)
source "$ROOT/conformance/mainnet-rpc/target-node.sh"
target_preflight
OUT=$(cd "$OUT" && pwd)
WORK=$TARGET_WORK/proxy-tls
mkdir -p "$WORK/tls"
for name in "${PROGRAMS[@]}"; do cp "$ROOT/$FROZEN/$name" "$WORK/$name"; done
cp "$ROOT/$FROZEN"/tls/{localhost.crt,localhost.key,mismatch.key} "$WORK/tls/"
cd "$WORK"
PIDS=()
stop_all() {
  local pid
  for pid in "${PIDS[@]}"; do kill "$pid" 2>/dev/null || true; done
  for pid in "${PIDS[@]}"; do wait "$pid" 2>/dev/null || true; done
  PIDS=()
}
trap 'stop_all; target_cleanup' EXIT

start_node() { # <name> <rpc> <p2p> <api> <grpc> <tls mode>
  local name=$1 home=$WORK/$1-home chain=rs-proxy-$1-1 address
  "$ORACLE_BIN" init "$name" --chain-id "$chain" --home "$home" >/dev/null 2>&1
  "$ORACLE_BIN" keys add val0 --keyring-backend test --home "$home" >/dev/null 2>&1
  address=$("$ORACLE_BIN" keys show val0 -a --keyring-backend test --home "$home")
  "$ORACLE_BIN" genesis add-genesis-account "$address" 1000000000000utia --home "$home" >/dev/null 2>&1
  "$ORACLE_BIN" genesis gentx val0 5000000000utia --chain-id "$chain" --keyring-backend test \
    --fees 500000utia --home "$home" >/dev/null 2>&1
  "$ORACLE_BIN" genesis collect-gentxs --home "$home" >/dev/null 2>&1
  if [ "$6" = relative ]; then cp tls/localhost.crt tls/localhost.key "$home/config/"; fi
  python3 - "$home/config/config.toml" "$home/config/app.toml" "$2" "$3" "$4" "$5" "$6" "$WORK" <<'PY'
import pathlib, re, sys
config, app = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
rpc_port, p2p_port, api_port, grpc_port = map(int, sys.argv[3:7])
mode, work = sys.argv[7], pathlib.Path(sys.argv[8])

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
tls = {
    "cert-only": ('"ignored.crt"', '""'),
    "key-only": ('""', '"ignored.key"'),
    "relative": ('"localhost.crt"', '"localhost.key"'),
    "absolute": (f'"{work / "tls/localhost.crt"}"', f'"{work / "tls/localhost.key"}"'),
    "missing": (f'"{work / "tls/missing.crt"}"', f'"{work / "tls/missing.key"}"'),
    "mismatch": (f'"{work / "tls/localhost.crt"}"', f'"{work / "tls/mismatch.key"}"'),
}[mode]
for section, key, value in [
    ("rpc", "laddr", f'"tcp://127.0.0.1:{rpc_port}"'),
    ("rpc", "cors_allowed_origins", '["https://allowed.example"]'),
    ("rpc", "cors_allowed_methods", '["HEAD", "GET", "POST"]'),
    ("rpc", "cors_allowed_headers", '["Origin", "Accept", "Content-Type", "X-Requested-With", "X-Server-Time", "X-Test"]'),
    ("rpc", "tls_cert_file", tls[0]),
    ("rpc", "tls_key_file", tls[1]),
    ("p2p", "laddr", f'"tcp://127.0.0.1:{p2p_port}"'),
]:
    text = replace(section, key, value, text)
config.write_text(text)
text = app.read_text()
text = replace("api", "enable", "true", text)
text = replace("api", "address", f'"tcp://127.0.0.1:{api_port}"', text)
text = replace("grpc", "enable", "true", text)
text = replace("grpc", "address", f'"127.0.0.1:{grpc_port}"', text)
app.write_text(text)
PY
  # The tagged failure is read from the log; keep it free of colour codes.
  "$ORACLE_BIN" start --force-no-bbr --log_no_color --home "$home" >"$name-node.log" 2>&1 &
  PIDS+=("$!")
}

wait_port() {
  local attempt
  for attempt in $(seq 1 240); do
    python3 -c 'import socket,sys; socket.create_connection(("127.0.0.1", int(sys.argv[1])), timeout=0.2)' "$1" \
      2>/dev/null && return 0
    sleep 0.25
  done
  echo "port $1 did not open" >&2
  return 1
}

wait_height() { # <endpoint> <tls>
  local attempt
  for attempt in $(seq 1 240); do
    python3 - "$1" "$2" "$WORK/tls/localhost.crt" 2>/dev/null <<'PY' && return 0
import json, ssl, sys, urllib.request
context = ssl.create_default_context(cafile=sys.argv[3]) if sys.argv[2] == "true" else None
with urllib.request.urlopen(sys.argv[1] + "/status", timeout=1, context=context) as response:
    sys.exit(0 if int(json.load(response)["result"]["sync_info"]["latest_block_height"]) >= 1 else 1)
PY
    sleep 0.25
  done
  echo "$1 did not produce a block" >&2
  return 1
}

wait_tls_failure() {
  local attempt
  for attempt in $(seq 1 240); do
    grep -q 'Error serving server with TLS' "$1" 2>/dev/null && return 0
    sleep 0.25
  done
  echo "TLS failure did not appear in $1" >&2
  return 1
}

freeze_public() {
  gzip -n -c "$1-home/config/config.toml" >"$OUT/$1-config.toml.gz"
  gzip -n -c "$1-home/config/app.toml" >"$OUT/$1-app.toml.gz"
  gzip -n -c "$1-home/config/genesis.json" >"$OUT/$1-genesis.json.gz"
}

probe() { # <case> <node> <port> <expected>
  python3 config-probe-source.py --name "$1" --port "$3" --expected "$4" \
    --config "$2-home/config/config.toml" --log "$2-node.log" --out "$1.json"
}

# Main capture pair: one half-configured plaintext server and one relative-path TLS server.
start_node cert-only 6340 6341 6342 6343 cert-only
start_node relative 6350 6351 6352 6353 relative
wait_port 6340
wait_port 6350
wait_port 6352
wait_height http://127.0.0.1:6340 false
wait_height https://localhost:6350 true
python3 capture-source.py
python3 observe-local-source.py
probe config-cert-only-plaintext cert-only 6340 plain
probe config-relative-path-tls relative 6350 tls
freeze_public cert-only
freeze_public relative
stop_all

# The other half-config and an absolute-path valid pair.
start_node key-only 6360 6361 6362 6363 key-only
start_node absolute 6370 6371 6372 6373 absolute
wait_port 6360
wait_port 6370
probe config-key-only-plaintext key-only 6360 plain
probe config-absolute-path-tls absolute 6370 tls
freeze_public key-only
freeze_public absolute
stop_all

# Both fields present but unusable: RPC must fail closed, never fall back to plaintext.
start_node missing 6380 6381 6382 6383 missing
wait_tls_failure missing-node.log
probe config-missing-pair-no-plaintext-fallback missing 6380 unavailable
freeze_public missing
stop_all

start_node mismatch 6390 6391 6392 6393 mismatch
wait_tls_failure mismatch-node.log
probe config-mismatched-pair-no-plaintext-fallback mismatch 6390 unavailable
freeze_public mismatch
stop_all

python3 aggregate-source.py
cp proxy-tls-framing.json cert_only-identity.json relative-identity.json "$OUT/"
/usr/bin/curl --version >"$OUT/curl-version.txt"
sha256sum /usr/bin/curl >"$OUT/curl-binary.sha256"
cd "$ROOT"
sources=(conformance/mainnet-rpc/proxy-tls-framing/record.sh)
for name in "${PROGRAMS[@]}"; do sources+=("$FROZEN/$name"); done
target_finish proxy-tls-framing "${sources[@]}"
python3 "$HERE/verify_target.py" "$OUT"
