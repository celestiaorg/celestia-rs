#!/usr/bin/env bash
# Fresh queries of pre-upgrade heights through the official multiplexer of the
# target oracle (conformance/mainnet-rpc/oracle.py). The chain starts at the
# previous app version (target - 1) under the multiplexer, upgrades to the
# target by MsgSignalVersion + MsgTryUpgrade, and Go and Rust providers then
# answer for heights on both sides of the upgrade.
#
#   DEVNET_BIN=<helper binaries> RS_BIN=<celestia-rs> \
#   EMBEDDED_PREV_BIN=<previous-version binary extracted by the multiplexer> \
#   MAINNET_OBSERVATION=<fresh observation> HISTORICAL_CAPTURE_OUT=<new dir> \
#   conformance/devnet/historical-multiplexer.sh
#
# The script downloads the official Linux x86_64 release archive and its
# checksums (or takes MULTIPLEXER_ARCHIVE and RELEASE_CHECKSUMS) and refuses
# an archive whose SHA-256 the release does not publish. Check the capture with
# conformance/devnet/verify-historical-multiplexer.py. The retained historical
# capture (persistence/closure-evidence/historical) keeps its capture-time copy
# of the earlier script as capture-source.sh.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
BIN=${DEVNET_BIN:?pinned helper binaries}
RS=${RS_BIN:?native provider binary}
PREV_BIN=${EMBEDDED_PREV_BIN:?previous-version binary extracted by the official multiplexer}
OUT=${HISTORICAL_CAPTURE_OUT:?new output directory}
OBSERVATION=${MAINNET_OBSERVATION:?set MAINNET_OBSERVATION to a fresh observe-mainnet.py output}
OFF=${DEVNET_PORT_OFFSET:-15000}
# APP_VERSION, ORACLE_APP_VERSION_NUMBER, ORACLE_API_IDENTITY, ... (oracle.py).
eval "$(python3 "$ROOT/conformance/mainnet-rpc/oracle.py" shell)"
python3 "$ROOT/conformance/mainnet-rpc/oracle.py" check-observation "$OBSERVATION"
TO=$ORACLE_APP_VERSION_NUMBER
FROM=$((TO - 1))
W=$(mktemp -d)
FAIL=()
CHAIN_ID="test"
mkdir "$OUT"
source "$ROOT/conformance/devnet/lib-mixed.sh"
trap 'cleanup; echo "node logs: $W"' EXIT
# The official release archive of the target and the checksums it publishes.
ASSET=celestia-app_Linux_x86_64.tar.gz
URL=https://github.com/celestiaorg/celestia-app/releases/download/$APP_VERSION
if [ -z "${MULTIPLEXER_ARCHIVE:-}" ]; then
  MULTIPLEXER_ARCHIVE=$W/$ASSET
  curl -fsSL --retry 4 -o "$MULTIPLEXER_ARCHIVE" "$URL/$ASSET"
fi
if [ -z "${RELEASE_CHECKSUMS:-}" ]; then
  RELEASE_CHECKSUMS=$W/checksums.txt
  curl -fsSL --retry 4 -o "$RELEASE_CHECKSUMS" "$URL/checksums.txt"
fi
cp "$RELEASE_CHECKSUMS" "$OUT/release-checksums.txt"
grep -qx "$(sha256sum "$MULTIPLEXER_ARCHIVE" | cut -d' ' -f1)  $ASSET" "$OUT/release-checksums.txt" \
  || { echo "the release does not publish this archive's SHA-256" >&2; exit 1; }
mkdir "$W/release"
tar -xzf "$MULTIPLEXER_ARCHIVE" -C "$W/release" celestia-appd
MUX=$W/release/celestia-appd
go version -m "$MUX" > "$OUT/multiplexer-build-info.txt"
go version -m "$PREV_BIN" > "$OUT/embedded-build-info.txt"
python3 - "$OUT" "$MULTIPLEXER_ARCHIVE" "$MUX" "$URL/$ASSET" "$FROM" <<'PY'
import datetime, hashlib, json, os, pathlib, sys
out, archive, mux, url, previous = pathlib.Path(sys.argv[1]), *sys.argv[2:]
module = os.environ["ORACLE_APP_STAMP"].split("@")[0]
lines = (out / "multiplexer-build-info.txt").read_text().splitlines()
# The official multiplexer: the tagged target module and its core.
assert f"\tmod\t{module}\t{os.environ['APP_VERSION']}\t" in lines, "not the official target multiplexer"
assert any(line.startswith(f"\t=>\tgithub.com/celestiaorg/celestia-core\t{os.environ['CORE_VERSION']}\t")
           for line in lines), "multiplexer does not embed the target celestia-core"
embedded = (out / "embedded-build-info.txt").read_text().splitlines()
prev = f"github.com/celestiaorg/celestia-app/v{previous}"
assert f"\tpath\t{prev}/cmd/celestia-appd" in embedded, f"embedded binary is not {prev}"
digest = lambda path: hashlib.sha256(pathlib.Path(path).read_bytes()).hexdigest()
release = {"captured_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
           "release": os.environ["APP_VERSION"], "source_commit": os.environ["ORACLE_APP_COMMIT"],
           "asset": pathlib.Path(url).name, "url": url, "archive_sha256": digest(archive),
           "binary_sha256": digest(mux), "compiler": lines[0].rsplit(" ", 1)[-1],
           "embedded_module": prev, "embedded_binary_sha256": digest(os.environ["EMBEDDED_PREV_BIN"])}
(out / "release.json").write_text(json.dumps(release, indent=2) + "\n")
PY
PATH=$(dirname "$PREV_BIN"):$BIN:$PATH
export PATH
D=$W/network
mkdir "$D"
make_net "$D" "$CHAIN_ID" "go rs go" "5000000000 0 0"
python3 - "$D" <<'PY'
import pathlib,re,sys
for home in pathlib.Path(sys.argv[1]).glob('n*'):
 if not home.is_dir():continue
 p=home/'config/app.toml';s=p.read_text();s=re.sub(r'^pruning = .*$', 'pruning = "nothing"',s,flags=re.M)
 s=re.sub(r'(\[api\]\n[^\[]*?^enable = )false',r'\g<1>true',s,flags=re.M)
 s=re.sub(r'(\[grpc\]\n[^\[]*?^enable = )false',r'\g<1>true',s,flags=re.M);p.write_text(s)
 p=home/'config/config.toml';s=p.read_text();s=re.sub(r'^indexer = .*$','indexer = "kv"',s,flags=re.M);s=re.sub(r'^discard_abci_responses = .*$','discard_abci_responses = false',s,flags=re.M);p.write_text(s)
PY
# Every running Go node is the official target multiplexer; the previous
# release is only the CLI that writes the genesis and signs transactions.
mkdir "$W/current"
ln -s "$MUX" "$W/current/celestia-appd"
export PATH=$W/current:$BIN:$PATH
height() {
 curl -fsS --max-time 5 "$(rpc "$1" "$2")/status" 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin)["result"]["sync_info"]["latest_block_height"])' 2>/dev/null || echo 0
}
wait_height() {
 local deadline=$((SECONDS+$4))
 while [ "$SECONDS" -lt "$deadline" ]; do
  kill -0 "$(cat "$1/n$2/pid")" 2>/dev/null || { tail -20 "$1/n$2/node.log" >&2; return 1; }
  [ "$(height "$1" "$2")" -ge "$3" ] && return 0
  sleep 1
 done
 return 1
}
start_node() {
 local h=$1/n$2
 if [ "$(cat "$h/kind")" = go ]; then
  "$MUX" start --force-no-bbr --home "$h" --address "tcp://127.0.0.1:$((36658+OFF+10*$2))" >> "$h/node.log" 2>&1 &
 else
  RUST_LOG=${RUST_LOG:-info} "$RS" start --home "$h" --p2p-laddr "127.0.0.1:$((26656+OFF+10*$2))" --persistent-peers "$(cat "$h/peers")" --moniker "node$2" --allow-duplicate-ip >> "$h/node.log" 2>&1 &
 fi
 echo $! > "$h/pid"; PIDS+=($!)
}
for i in 0 1 2; do start_node "$D" "$i"; done
ensure_up "$D" 0 1 2
for i in 0 1 2; do wait_height "$D" "$i" 3 180; done
HOME_DIR=$D/n0 CHAIN_ID=$CHAIN_ID NODE=tcp://127.0.0.1:$((26657+OFF)) UPGRADE_TO=$TO \
 PATH=$(dirname "$PREV_BIN"):$PATH bash "$ROOT/conformance/devnet/workloads/signal-upgrade.sh" > "$OUT/workload.log" 2>&1
for i in 0 1 2; do wait_height "$D" "$i" 30 240; done
kill_node "$D" 0
sleep 3
TIP=$(height "$D" 2)
for i in 1 2; do wait_height "$D" "$i" "$TIP" 90; done
SENDER=$("$PREV_BIN" keys show user0 -a --home "$D/n0" --keyring-backend test)
python3 - "$(rpc "$D" 2)" "$OUT/selection.json" "$FROM" "$TO" <<'PY'
import base64,hashlib,json,os,sys,urllib.request
base,out=sys.argv[1:3];before,after=map(int,sys.argv[3:])
def rpc(path):return json.load(urllib.request.urlopen(base+path,timeout=10))['result']
info=rpc('/abci_info')['response'];tip=int(info['last_block_height'])
assert info['version']==os.environ['ORACLE_API_IDENTITY'] and info['app_version']==str(after)
versions=[];hashes=[]
for h in range(1,tip+1):
 b=rpc('/block?height='+str(h))['block'];versions.append((h,int(b['header']['version']['app'])))
 hashes.extend(hashlib.sha256(base64.b64decode(tx)).hexdigest().upper() for tx in b['data']['txs'] or [])
upgrade=next(h-1 for h,v in versions if v==after)
assert upgrade>2 and hashes and versions[0][1]==before
json.dump({'tip':tip,'upgrade_height':upgrade,'heights':sorted(set([1,upgrade-1,upgrade,upgrade+1,tip-1])),'tx':hashes[-1],'info':info,'versions':versions},open(out,'w'),indent=2)
PY
HASH=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["tx"])' "$OUT/selection.json")
for H in $(python3 -c 'import json,sys; print(*json.load(open(sys.argv[1]))["heights"])' "$OUT/selection.json"); do
 python3 "$ROOT/conformance/mainnet-rpc/persistence/capture.py" \
  --go "$(rpc "$D" 2)" --rs "$(rpc "$D" 1)" --height "$H" --sender "$SENDER" --tx "$HASH" --chain-id "$CHAIN_ID" --out "$OUT/height-$H-comet.json" || FAIL+=("height-$H-comet")
 persistent-api --go-grpc "127.0.0.1:$((9090+OFF+20))" --rs-grpc "127.0.0.1:$((9090+OFF+10))" \
  --go-rest "http://127.0.0.1:$((1317+OFF+20))" --rs-rest "http://127.0.0.1:$((1317+OFF+10))" \
  --sender "$SENDER" --height "$H" --tip "$TIP" --out "$OUT/height-$H-api.json" || FAIL+=("height-$H-api")
done
for i in 1 2; do kill_node "$D" "$i"; done
rpc-recorder dump -data "$D/n0/data" -out "$OUT/blocks.bin.gz"
cp "$D/n0/config/genesis.json" "$OUT/genesis.json"
for i in 0 1 2; do
 cp "$D/n$i/config/config.toml" "$OUT/config-$i.toml"
 cp "$D/n$i/config/app.toml" "$OUT/app-$i.toml"
 cp "$D/n$i/node.log" "$OUT/node-$i.log"
done
cp "$OBSERVATION" "$OUT/mainnet-observation.json"
sha256sum "$MUX" "$RS" > "$OUT/binary-sha256.txt"
cp "$ROOT/conformance/devnet/historical-multiplexer.sh" "$OUT/capture-source.sh"
cp "$ROOT/conformance/devnet/workloads/signal-upgrade.sh" "$OUT/workload-source.sh"
if [ "${#FAIL[@]}" -ne 0 ]; then printf 'FAILED: %s\n' "${FAIL[@]}"; exit 1; fi
python3 "$ROOT/conformance/devnet/verify-historical-multiplexer.py" "$OUT"
