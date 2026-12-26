#!/usr/bin/env bash
# End-to-end test of celestia-rs with a real external validator signer.
#
# One celestia-rs validator (the only one in genesis) runs with
# `priv_validator_laddr` set and no local consensus key. The signer holds
# the key. The validator is the proposer of every block, so each new block
# needs a proposal, a compact-block (`SignRawBytes`) signature, a prevote
# and a precommit from the signer. The test:
#
#  1. waits for height 5,
#  2. checks `/status` reports the signer's key and the node log has no
#     signer errors,
#  3. kills the signer, checks the chain stops, starts the signer again and
#     waits for three more blocks (reconnect with the same key, double-sign
#     state kept by the signer).
#
# usage: conformance/remote-signers/run.sh <scenario>
#
# Scenarios (binaries from build.sh, in $SIGNER_BIN):
#   tmkms-softsign          stock tmkms v0.15.0, softsign, TCP, v0.38 protocol
#   tmkms-yubihsm           stock tmkms v0.15.0, YubiHSM 2 provider over the
#                           yubihsm-connector HTTP API (MockHSM), TCP
#   tmkms-celestia          Celestia tmkms v0.14.0-celestia, softsign, Unix
#                           socket, v0.34 protocol, vote extensions on
#   horcrux                 Horcrux v3.3.3-celestia, 2-of-3 threshold cluster,
#                           TCP, vote extensions on; one follower cosigner is
#                           stopped for part of the run
#   cosmos-kms              cosmos/kms, file backend, TCP (see README: it has
#                           no SignRawBytes, so the validator cannot propose)
#   celestia-kms            celestiaorg/kms (cosmos/kms plus SignRawBytes),
#                           file backend, TCP
#
# Env: RS (celestia-rs binary, default target/debug/celestia-rs),
#      SIGNER_BIN (default target/remote-signers-bin),
#      WORK (kept work dir, default a new temp dir), PORT_OFFSET.
# Exit 0 iff every check passes.
set -euo pipefail
[ -n "${DEBUG:-}" ] && set -x
SCENARIO=${1:?usage: run.sh <scenario>}
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
RS=${RS:-$ROOT/target/debug/celestia-rs}
BIN=${SIGNER_BIN:-$ROOT/target/remote-signers-bin}
W=${WORK:-$(mktemp -d)}
mkdir -p "$W"
OFF=${PORT_OFFSET:-4000}
# Every shifted port (the largest base port is 26660, Prometheus) must stay
# below the ephemeral range: the kernel gives those ports to outgoing
# connections, such as signers that dial the node before it listens.
EPHEMERAL_LOW=$(cut -f1 /proc/sys/net/ipv4/ip_local_port_range 2>/dev/null || echo 32768)
if [ $((26660 + OFF)) -ge "$EPHEMERAL_LOW" ]; then
  echo "PORT_OFFSET $OFF puts node ports at or above $EPHEMERAL_LOW (the ephemeral range)" >&2
  exit 2
fi
CHAIN_ID=rs-signer-e2e
N=$W/node
S=$W/signer
RPC="http://127.0.0.1:$((26657 + OFF))"
PV_PORT=$((26659 + OFF))
FAIL=()
PIDS=()
SIGNER_PIDS=()
stop_pid() { # SIGTERM, then SIGKILL after 10 s (a signal at start-up can be lost)
  local i
  kill "$1" 2>/dev/null || return 0
  for i in $(seq 1 100); do kill -0 "$1" 2>/dev/null || break; sleep 0.1; done
  kill -9 "$1" 2>/dev/null || true
  wait "$1" 2>/dev/null || true
}
cleanup() {
  local p
  for p in "${SIGNER_PIDS[@]}" "${PIDS[@]}"; do stop_pid "$p"; done
}
trap cleanup EXIT
echo "== $SCENARIO (work dir $W)"

height() { curl -s "$RPC/status" | sed -n 's/.*"latest_block_height":"\([0-9]*\)".*/\1/p' | grep . || echo 0; }
wait_height() { # <height> <timeout-seconds>
  local i
  for i in $(seq 1 "$2"); do
    [ "$(height)" -ge "$1" ] && return 0
    sleep 1
  done
  return 1
}

shift_ports() { # <file> <delta>
  python3 - "$1" "$2" <<'PY'
import re, sys
p, d = sys.argv[1], int(sys.argv[2])
s = open(p).read()
s = re.sub(r'((?:127\.0\.0\.1|0\.0\.0\.0|localhost):)(\d{4,5})', lambda m: m.group(1) + str(int(m.group(2)) + d), s)
open(p, "w").write(s)
PY
}

# --------------------------------------------------------------- chain setup
VOTE_EXTENSIONS=0
case "$SCENARIO" in
  tmkms-celestia|horcrux) VOTE_EXTENSIONS=1 ;;
  tmkms-softsign|tmkms-yubihsm|cosmos-kms|celestia-kms) ;;
  *) echo "unknown scenario: $SCENARIO" >&2; exit 2 ;;
esac

K=(--home "$N" --keyring-backend test)
"$RS" init val --chain-id $CHAIN_ID --home "$N" >/dev/null 2>&1
"$RS" keys add validator "${K[@]}" --output json > "$W/validator.json" 2>/dev/null
"$RS" genesis add-genesis-account validator 1000000000000utia "${K[@]}"
"$RS" genesis gentx validator 5000000000utia "${K[@]}" --ip 127.0.0.1 --p2p-port $((26656 + OFF)) >/dev/null 2>&1
"$RS" genesis collect-gentxs --home "$N" >/dev/null 2>&1
if [ "$VOTE_EXTENSIONS" = 1 ]; then
  python3 - "$N/config/genesis.json" <<'PY'
import json, sys
p = sys.argv[1]
g = json.load(open(p))
g["consensus"]["params"]["abci"]["vote_extensions_enable_height"] = "1"
json.dump(g, open(p, "w"), indent=2)
PY
fi
"$RS" genesis validate --home "$N" >/dev/null
for f in config.toml app.toml client.toml; do shift_ports "$N/config/$f" "$OFF"; done
"$RS" config set config p2p.pex false --home "$N"
NODE_ID=$("$RS" comet show-node-id --home "$N")

# The signer gets the consensus key; the node keeps none.
mkdir -p "$S"
mv "$N/config/priv_validator_key.json" "$S/priv_validator_key.json"
rm -f "$N/data/priv_validator_state.json"
PUBKEY=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["pub_key"]["value"])' "$S/priv_validator_key.json")

if [ "$SCENARIO" = tmkms-celestia ]; then
  LADDR="unix://$W/pv.sock"
else
  LADDR="tcp://127.0.0.1:$PV_PORT"
fi
"$RS" config set config priv_validator_laddr "$LADDR" --home "$N"

# ------------------------------------------------------------ signer configs
tmkms_config() { # <protocol_version|""> <sign_extensions> <validator addr> <provider toml>
  cat > "$S/tmkms.toml" <<EOF
[[chain]]
id = "$CHAIN_ID"
key_format = { type = "bech32", account_key_prefix = "celestiapub", consensus_key_prefix = "celestiavalconspub" }
state_file = "$S/state.json"
sign_extensions = $2

[[validator]]
chain_id = "$CHAIN_ID"
addr = "$3"
secret_key = "$S/secret_connection.key"
reconnect = true
${1:+protocol_version = \"$1\"}

$4
EOF
}

# Each start_signer call starts the whole signer side and appends its pids
# to SIGNER_PIDS; stop_signer kills them.
case "$SCENARIO" in
  tmkms-softsign|tmkms-yubihsm)
    TMKMS=$BIN/tmkms-0.15.0
    "$TMKMS" softsign keygen "$S/secret_connection.key" >/dev/null
    if [ "$SCENARIO" = tmkms-softsign ]; then
      "$TMKMS" softsign import "$S/priv_validator_key.json" "$S/consensus.key" >/dev/null
      PROVIDER="[[providers.softsign]]
chain_ids = [\"$CHAIN_ID\"]
key_type = \"consensus\"
path = \"$S/consensus.key\""
    else
      HSM_PORT=$((12345 + OFF))
      PROVIDER="[[providers.yubihsm]]
adapter = { type = \"http\", addr = \"tcp://127.0.0.1:$HSM_PORT\" }
auth = { key = 1, password = \"password\" }
keys = [{ chain_ids = [\"$CHAIN_ID\"], key = 1, type = \"consensus\" }]"
      # The HSM outlives signer restarts, like a device.
      "$BIN/mockhsm-connector" "$S/priv_validator_key.json" "$HSM_PORT" 1 >> "$W/hsm.log" 2>&1 & PIDS+=($!)
      for _ in $(seq 1 50); do grep -q serving "$W/hsm.log" && break; sleep 0.2; done
      grep -q serving "$W/hsm.log" || { cat "$W/hsm.log"; echo "mock HSM did not start" >&2; exit 1; }
      rm "$S/priv_validator_key.json" # the key is only in the HSM now
    fi
    tmkms_config v0.38 false "tcp://$NODE_ID@127.0.0.1:$PV_PORT" "$PROVIDER"
    start_signer() { "$TMKMS" start -c "$S/tmkms.toml" >> "$W/signer.log" 2>&1 & SIGNER_PIDS+=($!); }
    ;;
  tmkms-celestia)
    TMKMS=$BIN/tmkms-0.14.0-celestia
    "$TMKMS" softsign keygen "$S/secret_connection.key" >/dev/null
    "$TMKMS" softsign import "$S/priv_validator_key.json" "$S/consensus.key" >/dev/null
    tmkms_config v0.34 true "$LADDR" "[[providers.softsign]]
chain_ids = [\"$CHAIN_ID\"]
key_type = \"consensus\"
path = \"$S/consensus.key\""
    start_signer() { "$TMKMS" start -c "$S/tmkms.toml" >> "$W/signer.log" 2>&1 & SIGNER_PIDS+=($!); }
    ;;
  horcrux)
    HX=$BIN/horcrux
    "$HX" create-ecies-shards --shards 3 --out "$S" >/dev/null
    "$HX" create-ed25519-shards --chain-id $CHAIN_ID --key-file "$S/priv_validator_key.json" \
      --threshold 2 --shards 3 --out "$S" >/dev/null
    COSIGNERS=()
    for i in 1 2 3; do COSIGNERS+=(--cosigner "tcp://127.0.0.1:$((2221 + i + OFF))"); done
    for i in 1 2 3; do
      "$HX" config init --home "$S/cosigner_$i" --node "$LADDR" "${COSIGNERS[@]}" \
        --threshold 2 --grpc-timeout 1000ms --raft-timeout 1000ms >/dev/null
    done
    start_cosigner() { "$HX" start --home "$S/cosigner_$1" >> "$W/signer-$1.log" 2>&1 & SIGNER_PIDS+=($!); }
    start_signer() { for i in 1 2 3; do start_cosigner $i; done; }
    raft_leader() { # prints the leader's shard ID; fails without one in 30 s
      local i id
      for i in $(seq 1 30); do
        id=$(timeout 5 "$HX" leader --home "$S/cosigner_1" 2>/dev/null | sed -n 's/^Current leader: \([1-3]\)$/\1/p')
        [ -n "$id" ] && { echo "$id"; return 0; }
        sleep 1
      done
      return 1
    }
    ;;
  cosmos-kms|celestia-kms)
    KMS=$BIN/$SCENARIO
    "$KMS" init --home "$S" >/dev/null
    cat > "$S/kms.yaml" <<EOF
chains:
  - id: $CHAIN_ID
validators:
  - chain_id: $CHAIN_ID
    addr: $LADDR
    identity_key: identity.json
keys:
  - chain_ids: [$CHAIN_ID]
    backend: file
    algorithm: ed25519 # its README says this is the default; the code needs it
    key_file: $S/priv_validator_key.json
EOF
    start_signer() { "$KMS" start --home "$S" --allow-fresh-state $CHAIN_ID >> "$W/signer.log" 2>&1 & SIGNER_PIDS+=($!); }
    ;;
esac
stop_signer() {
  local p
  if [ "$SCENARIO" = horcrux ]; then
    # All at once. A cosigner that outlives the leader answers the node's
    # request with an error, and a lone validator never gets over a vote its
    # signer refused (README, "Signer restarts"). A lost connection is
    # retried.
    kill -9 "${SIGNER_PIDS[@]}" 2>/dev/null || true
  fi
  for p in "${SIGNER_PIDS[@]}"; do stop_pid "$p"; done
  SIGNER_PIDS=()
}

# --------------------------------------------------------------------- run
start_signer
RUST_LOG=${RUST_LOG:-info} "$RS" start --home "$N" >> "$W/node.log" 2>&1 & NODE_PID=$!; PIDS+=($NODE_PID)

if [ "$SCENARIO" = cosmos-kms ]; then
  # Known gap: cosmos/kms has no SignRawBytes, so a Celestia validator
  # cannot sign its compact blocks and never proposes. The test pins that
  # the node takes the key, refuses to propose with a clear error and does
  # not crash; it turns red (and this branch must be removed) once
  # cosmos/kms supports SignRawBytes and blocks are produced.
  sleep 25
  H=$(height)
  [ "$H" = 0 ] || FAIL+=("cosmos/kms produced blocks (height $H): it now supports SignRawBytes, make it a full scenario")
  kill -0 $NODE_PID 2>/dev/null || FAIL+=("node exited")
  grep -q "failed to sign compact block" "$W/node.log" || FAIL+=("node did not log the compact-block signing failure")
  VAL_KEY=$(curl -s "$RPC/status" | python3 -c 'import json,sys; print(json.load(sys.stdin)["result"]["validator_info"]["pub_key"]["value"])' || true)
  [ "$VAL_KEY" = "$PUBKEY" ] || FAIL+=("/status validator key $VAL_KEY, want $PUBKEY")
else
  wait_height 5 120 || FAIL+=("chain did not reach height 5 with the signer")
  VAL_KEY=$(curl -s "$RPC/status" | python3 -c 'import json,sys; print(json.load(sys.stdin)["result"]["validator_info"]["pub_key"]["value"])' || true)
  [ "$VAL_KEY" = "$PUBKEY" ] || FAIL+=("/status validator key $VAL_KEY, want $PUBKEY")

  if [ "$SCENARIO" = horcrux ]; then
    # Threshold signing goes on with 2 of 3 cosigners. Stop a follower: when
    # the raft leader stops, Horcrux answers requests with an error until
    # the others elect a new one, and that stops a lone validator for good
    # (README, "Signer restarts").
    LEADER=$(raft_leader) || { echo "Horcrux has no raft leader" >&2; exit 1; }
    FOLLOWER=$((LEADER % 3 + 1))
    echo "== Horcrux leader: cosigner $LEADER; stopping cosigner $FOLLOWER"
    stop_pid "${SIGNER_PIDS[FOLLOWER - 1]}"
    unset "SIGNER_PIDS[FOLLOWER - 1]"
    H=$(height)
    wait_height $((H + 3)) 60 || FAIL+=("chain stopped with 2 of 3 Horcrux cosigners")
    start_cosigner "$FOLLOWER"
    H=$(height)
    wait_height $((H + 2)) 60 || FAIL+=("chain stopped after cosigner $FOLLOWER rejoined")
  fi

  # Signer restart: the chain stops, then goes on with the same key.
  stop_signer
  sleep 3
  H_STOP=$(height)
  sleep 6
  H_DOWN=$(height)
  [ "$H_DOWN" -le $((H_STOP + 1)) ] || FAIL+=("chain went on from $H_STOP to $H_DOWN without a signer")
  start_signer
  wait_height $((H_DOWN + 3)) 90 || FAIL+=("chain did not go on after the signer restarted (height $(height))")
  kill -0 $NODE_PID 2>/dev/null || FAIL+=("node exited")
  if grep -E "raw-bytes signing through the remote signer is disabled|invalid .* signature from remote signer|signer_key_changed" "$W/node.log"; then
    FAIL+=("node logged a signer protocol error")
  fi
  if [ "$SCENARIO" = celestia-kms ]; then
    # The compact blocks were signed by kms through SignRawBytes.
    grep -q "signed raw bytes" "$W/signer.log" || FAIL+=("kms did not log a SignRawBytes signature")
  fi
fi

echo "== final height $(height)"
if [ ${#FAIL[@]} -gt 0 ]; then
  printf 'FAIL: %s\n' "${FAIL[@]}"
  echo "--- node.log (tail)"; tail -40 "$W/node.log"
  for f in "$W"/signer*.log "$W"/hsm.log; do [ -f "$f" ] && { echo "--- $f (tail)"; tail -30 "$f"; }; done
  exit 1
fi
echo "PASS $SCENARIO"
