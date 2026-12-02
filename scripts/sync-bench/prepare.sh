#!/usr/bin/env bash
# Prepare the inputs of one block sync benchmark window (see
# docs/benchmarks/sync-bench.md): a stopped node home at height H (the
# synced node starts there) and a source home holding blocks H+1..H+N+1
# (served to it over p2p).
#
# Usage:
#   scripts/sync-bench/prepare.sh <snapshot-dir> <H> <N> <out-dir>
#
# <snapshot-dir> holds an SDK snapshot of mainnet at H in Go's layout,
# <H>/<format>/<chunk> (for example gs://fibreda-celestia-rs-genesis/
# rs-snapshots/<H>/ copied to <snapshot-dir>/<H>/). The snapshot is
# restored with `celestia-rs follow`, which verifies it against the signed
# header H+1; the source home then executes and stores blocks H+1..H+N+1,
# each checked against the next signed header.
#
# Writes <out-dir>/base (state and block store at H) and <out-dir>/source
# (state and block store at H+N+1, every block from H+1 kept).
#
# Environment:
#   CELESTIA_RS_BIN  celestia-rs binary (default: celestia-rs on PATH)
#   RPC              archive RPCs holding H..H+N+2 (default: the polkachu
#                    archive, witnessed by P-OPS)
set -euo pipefail

SNAP=${1:?usage: $0 <snapshot-dir> <H> <N> <out-dir>}
H=${2:?usage: $0 <snapshot-dir> <H> <N> <out-dir>}
N=${3:?usage: $0 <snapshot-dir> <H> <N> <out-dir>}
OUT=${4:?usage: $0 <snapshot-dir> <H> <N> <out-dir>}
BIN=${CELESTIA_RS_BIN:-celestia-rs}
RPC=${RPC:-https://celestia-archive-rpc.polkachu.com,https://rpc.celestia.pops.one}
[[ $H =~ ^[0-9]+$ && $N =~ ^[0-9]+$ ]] || { echo "H and N must be numbers" >&2; exit 2; }
[[ -e $OUT/base || -e $OUT/source ]] && { echo "$OUT/base or $OUT/source exists" >&2; exit 2; }
mkdir -p "$OUT"
ulimit -n 65536 2>/dev/null || true

follow() {
  local home=$1 stop=$2
  shift 2
  RUST_LOG=info "$BIN" follow --home "$home" --chain-id celestia --rpc "$RPC" \
    --trust-period-hours 200000 --stop-at-height "$stop" --keep-blocks 0 \
    --log_format plain "$@" >>"$home.log" 2>&1 ||
    { echo "follow $home failed; last lines of $home.log:" >&2; tail -n 20 "$home.log" >&2; exit 1; }
}

# The base home: the mainnet genesis (for the handshake) and the restored
# state at H.
"$BIN" init sync-bench --network mainnet --home "$OUT/base" >"$OUT/base.log" 2>&1
follow "$OUT/base" "$H" --snapshot "$SNAP" --snapshot-height "$H"
# The source home: the same state, then blocks H+1..H+N+1 executed and
# stored. The synced node needs H+N+1 too: its LastCommit verifies H+N.
cp -a "$OUT/base" "$OUT/source"
follow "$OUT/source" $((H + N + 1))
echo "base: $OUT/base (height $H)"
echo "source: $OUT/source (blocks $((H + 1))..$((H + N + 1)))"
