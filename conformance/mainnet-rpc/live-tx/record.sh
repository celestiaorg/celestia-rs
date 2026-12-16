#!/usr/bin/env bash
# Generate fresh transaction-submission evidence on an isolated Go devnet.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
# The one target oracle: APP_VERSION, CORE_VERSION, ORACLE_* (oracle.py).
eval "$(python3 "$ROOT/conformance/mainnet-rpc/oracle.py" shell)"
BIN=${DEVNET_BIN:-$ROOT/target/live-tx-bin}
OBSERVATION=${MAINNET_OBSERVATION:?set MAINNET_OBSERVATION to a fresh observation from observe-mainnet.py}
OUT=$ROOT/conformance/fixtures/devnet/$ORACLE_LABEL-live-tx
export DEVNET_BIN=$BIN
"$ROOT/conformance/devnet/build-bins.sh"
# The capture tools sign and encode transactions: build them with the target
# Go release too.
export GOTOOLCHAIN=$ORACLE_GO_TOOLCHAIN
(cd "$ROOT/conformance/rpccorpus/recorder" && go build -buildvcs=false \
  -o "$BIN/abci-recorder" ./cmd/abci-frame-recorder && \
  go build -buildvcs=false -o "$BIN/live-tx" ./cmd/live-tx && \
  go build -buildvcs=false -o "$BIN/rpc-recorder" .)
(cd "$ROOT/conformance/devnet-oracle" && go build -buildvcs=false \
  -o "$BIN/devnet-oracle" .)
# Refuse a build or an observation of any release but the target oracle.
python3 "$ROOT/conformance/mainnet-rpc/oracle.py" check-builds "$BIN"
python3 "$ROOT/conformance/mainnet-rpc/oracle.py" check-observation "$OBSERVATION"
DEVNET_CAPTURE="$ROOT/conformance/mainnet-rpc/live-tx/capture.sh" \
DEVNET_DETERMINISTIC=1 DEVNET_KEYS_DIR="$ROOT/conformance/mainnet-rpc/live-tx/devnet-keys" \
DEVNET_TX_INDEX=kv SAVE_BLOCKS=1 DEVNET_PORT_OFFSET=${DEVNET_PORT_OFFSET:-9000} \
  "$ROOT/conformance/devnet/devnet.sh" "$ORACLE_LABEL-live-tx" 4
cp "$OBSERVATION" "$OUT/capture/mainnet-observation.json"
cp "$BIN/celestia-appd.build.json" "$OUT/capture/app-build.json"
cp "$BIN/cometbft.build.json" "$OUT/capture/core-build.json"
cp "$BIN/celestia-appd.build-info.txt" "$OUT/capture/app-build-info.txt"
cp "$BIN/cometbft.build-info.txt" "$OUT/capture/core-build-info.txt"
for tool in abci-recorder live-tx rpc-recorder devnet-oracle; do
  go version -m "$BIN/$tool" > "$OUT/capture/$tool-build-info.txt"
done
python3 - "$ROOT" "$OUT" "$BIN" <<'PY'
import datetime,hashlib,json,os,pathlib,sys
root,out,bin_dir=map(pathlib.Path,sys.argv[1:]);cap=out/'capture'
last=json.loads((out/'meta.json').read_text())['committed_heights']
sources=[
 'conformance/devnet/devnet.sh','conformance/devnet/build-bins.sh',
 'conformance/mainnet-rpc/observe-mainnet.py','conformance/mainnet-rpc/live-tx/capture.sh',
 'conformance/mainnet-rpc/live-tx/record.sh',
 'conformance/mainnet-rpc/live-tx/devnet-keys/node_key.json',
 'conformance/mainnet-rpc/live-tx/devnet-keys/priv_validator_key.json',
 'conformance/rpccorpus/recorder/cmd/abci-frame-recorder/main.go',
 'conformance/rpccorpus/recorder/cmd/live-tx/main.go',
 'conformance/rpccorpus/recorder/main.go','conformance/rpccorpus/recorder/record.go',
 'conformance/rpccorpus/recorder/validation.go',
 'conformance/rpccorpus/recorder/go.mod','conformance/rpccorpus/recorder/go.sum',
 'conformance/devnet-oracle/main.go','conformance/devnet-oracle/go.mod',
 'conformance/devnet-oracle/go.sum']
artifacts=['genesis.json','abci.rec','blocks.bin.gz','meta.json','go-build-info.txt',
 'capture/transactions.json','capture/inputs/account.json','capture/inputs/account-rest.json',
 'capture/inputs/manifest.json','capture/blob-submission.json','capture/blob-cli-response.json',
 'capture/blob-inclusion.json','capture/blob-before-status.json','capture/blob-before-unconfirmed.json',
 'capture/blob-after-status.json','capture/blob-after-unconfirmed.json',
 'capture/final-abci-info.json',
 'capture/mainnet-observation.json','capture/app-build.json','capture/core-build.json',
 'capture/app-build-info.txt','capture/core-build-info.txt',
 'capture/abci-recorder-build-info.txt','capture/live-tx-build-info.txt',
 'capture/rpc-recorder-build-info.txt','capture/devnet-oracle-build-info.txt',
 'state/1.json',f'state/{last}.json']
artifacts += [str(path.relative_to(out)) for path in sorted((cap/'inputs').glob('*.tx'))]
digest=lambda p:hashlib.sha256(p.read_bytes()).hexdigest()
groups={
 'abci-recorder':('github.com/celestiaorg/celestia-rs/conformance/rpccorpus/recorder',
   ['conformance/rpccorpus/recorder/cmd/abci-frame-recorder/main.go','conformance/rpccorpus/recorder/go.mod','conformance/rpccorpus/recorder/go.sum']),
 'live-tx':('github.com/celestiaorg/celestia-rs/conformance/rpccorpus/recorder',
   ['conformance/rpccorpus/recorder/cmd/live-tx/main.go','conformance/rpccorpus/recorder/go.mod','conformance/rpccorpus/recorder/go.sum']),
 'rpc-recorder':('github.com/celestiaorg/celestia-rs/conformance/rpccorpus/recorder',
   ['conformance/rpccorpus/recorder/main.go','conformance/rpccorpus/recorder/record.go','conformance/rpccorpus/recorder/validation.go','conformance/rpccorpus/recorder/go.mod','conformance/rpccorpus/recorder/go.sum']),
 'devnet-oracle':('github.com/celestiaorg/celestia-rs/conformance/devnet-oracle',
   ['conformance/devnet-oracle/main.go','conformance/devnet-oracle/go.mod','conformance/devnet-oracle/go.sum'])}
generators={name:{'sha256':digest(bin_dir/name),'module':module,'sources':files,
 'build_info':f'capture/{name}-build-info.txt','build_info_sha256':digest(cap/f'{name}-build-info.txt')}
 for name,(module,files) in groups.items()}
tx=json.loads((cap/'transactions.json').read_text())
covered=tx['covered']+['representative pay-for-blob transaction through Comet sync via the '+os.environ['APP_VERSION']+' CLI']
metadata={'schema_version':1,'captured_at':datetime.datetime.now(datetime.timezone.utc).isoformat(),
 'method':'fresh tagged '+os.environ['APP_VERSION']+' live transaction submission on one isolated Go devnet',
 'state_identity':{'chain_id':tx['chain_id'],'initial_height':tx['initial_height'],
                   'final_height':tx['final_height'],'committed_heights':last},
 'source_sha256':{p:digest(root/p) for p in sources},
 'artifact_sha256':{p:digest(out/p) for p in artifacts},
 'generator_binaries':generators,'covered':covered,'omissions':tx['omissions'],
 'regenerate':'MAINNET_OBSERVATION=<fresh observation.json> conformance/mainnet-rpc/live-tx/record.sh'}
(cap/'metadata.json').write_text(json.dumps(metadata,indent=2)+'\n')
PY
# Bind the fixture to the target: copies of the observation, builds and every
# metadata source, then the package and metadata checks.
mapfile -t SOURCES < <(python3 -c 'import json,sys
print("\n".join(json.load(open(sys.argv[1]))["source_sha256"]))' "$OUT/capture/metadata.json")
python3 "$ROOT/conformance/mainnet-rpc/oracle.py" write-receipt --package live-tx --dir "$OUT" \
  --observation "$OBSERVATION" --app-build "$BIN/celestia-appd.build.json" \
  --app-build-info "$OUT/capture/app-build-info.txt" --core-build "$BIN/cometbft.build.json" \
  --source conformance/mainnet-rpc/oracle.py "${SOURCES[@]/#/--source=}"
python3 "$ROOT/conformance/mainnet-rpc/live-tx/verify.py" --target "$OUT"
echo "wrote $OUT"
