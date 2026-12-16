#!/usr/bin/env bash
# Generate fresh target-oracle populated governance evidence on an isolated devnet.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
# The one target oracle: APP_VERSION, CORE_VERSION, ORACLE_* (oracle.py).
eval "$(python3 "$ROOT/conformance/mainnet-rpc/oracle.py" shell)"
BIN=${DEVNET_BIN:-$ROOT/target/populated-governance-bin}
OBSERVATION=${MAINNET_OBSERVATION:?set MAINNET_OBSERVATION to a fresh observation from observe-mainnet.py}
OUT=$ROOT/conformance/fixtures/devnet/$ORACLE_LABEL-populated-governance
export DEVNET_BIN=$BIN
"$ROOT/conformance/devnet/build-bins.sh"
(cd "$ROOT/conformance/rpccorpus/recorder" && go build -buildvcs=false \
  -o "$BIN/abci-recorder" ./cmd/abci-frame-recorder && \
  go build -buildvcs=false -o "$BIN/populated-governance" ./cmd/populated-governance && \
  go build -buildvcs=false -o "$BIN/rpc-recorder" .)
(cd "$ROOT/conformance/devnet-oracle" && go build -buildvcs=false \
  -o "$BIN/devnet-oracle" .)
# Refuse a build or an observation of any release but the target oracle.
python3 "$ROOT/conformance/mainnet-rpc/oracle.py" check-builds "$BIN"
python3 "$ROOT/conformance/mainnet-rpc/oracle.py" check-observation "$OBSERVATION"
DEVNET_CAPTURE="$ROOT/conformance/mainnet-rpc/populated-governance/capture.sh" \
DEVNET_DETERMINISTIC=1 DEVNET_KEYS_DIR="$ROOT/conformance/mainnet-rpc/populated-governance/devnet-keys" \
SAVE_BLOCKS=1 DEVNET_TX_INDEX=kv DEVNET_PORT_OFFSET=${DEVNET_PORT_OFFSET:-6400} \
  "$ROOT/conformance/devnet/devnet.sh" "$ORACLE_LABEL-populated-governance" 35 \
  "$ROOT/conformance/devnet/workloads/populated-governance.sh"
cp "$OBSERVATION" "$OUT/capture/mainnet-observation.json"
cp "$BIN/celestia-appd.build.json" "$OUT/capture/app-build.json"
cp "$BIN/cometbft.build.json" "$OUT/capture/core-build.json"
cp "$BIN/celestia-appd.build-info.txt" "$OUT/capture/app-build-info.txt"
cp "$BIN/cometbft.build-info.txt" "$OUT/capture/core-build-info.txt"
for tool in abci-recorder populated-governance rpc-recorder devnet-oracle; do
  go version -m "$BIN/$tool" > "$OUT/capture/$tool-build-info.txt"
done
python3 - "$ROOT" "$OUT" "$BIN" <<'PY'
import datetime,hashlib,json,os,pathlib,sys
root,out,bin_dir=map(pathlib.Path,sys.argv[1:]); cap=out/'capture'
sources=[
 'conformance/devnet/devnet.sh','conformance/devnet/build-bins.sh',
 'conformance/devnet/workloads/lib.sh','conformance/devnet/workloads/wait_tx.py',
 'conformance/devnet/workloads/populated-governance.sh',
 'conformance/devnet/workloads/populated-governance.genesis.py',
 'conformance/mainnet-rpc/populated-governance/README.md',
 'conformance/mainnet-rpc/populated-governance/capture.sh',
 'conformance/mainnet-rpc/populated-governance/record.sh',
 'conformance/mainnet-rpc/populated-governance/verify.py',
 'conformance/mainnet-rpc/observe-mainnet.py',
 'conformance/mainnet-rpc/populated-governance/devnet-keys/node_key.json',
 'conformance/mainnet-rpc/populated-governance/devnet-keys/priv_validator_key.json',
 'conformance/rpccorpus/recorder/cmd/populated-governance/main.go',
 'conformance/rpccorpus/recorder/cmd/populated-governance/main_test.go',
 'conformance/rpccorpus/recorder/cmd/abci-frame-recorder/main.go',
 'conformance/rpccorpus/recorder/main.go','conformance/rpccorpus/recorder/record.go',
 'conformance/rpccorpus/recorder/validation.go',
 'conformance/rpccorpus/recorder/go.mod','conformance/rpccorpus/recorder/go.sum',
 'crates/devnet-conformance/tests/populated_governance_transports.rs',
 'Cargo.toml','Cargo.lock','crates/devnet-conformance/Cargo.toml',
 'crates/tier-4-runtime/api-server/Cargo.toml',
 'crates/tier-4-runtime/api-server/src/rest.rs',
 'conformance/devnet-oracle/main.go','conformance/devnet-oracle/go.mod',
 'conformance/devnet-oracle/go.sum']
artifacts=['genesis.json','abci.rec','blocks.bin.gz','meta.json','capture/transports.json',
 'capture/mainnet-observation.json','capture/app-build.json','capture/core-build.json',
 'capture/app-build-info.txt','capture/core-build-info.txt','go-build-info.txt',
 'capture/abci-recorder-build-info.txt','capture/populated-governance-build-info.txt',
 'capture/rpc-recorder-build-info.txt','capture/devnet-oracle-build-info.txt',
 'state/1.json','state/35.json']
digest=lambda p: hashlib.sha256(p.read_bytes()).hexdigest()
transport=json.loads((cap/'transports.json').read_text())
groups={
 'abci-recorder':{
   'binary':bin_dir/'abci-recorder',
   'module':'github.com/celestiaorg/celestia-rs/conformance/rpccorpus/recorder',
   'sources':['conformance/rpccorpus/recorder/cmd/abci-frame-recorder/main.go',
              'conformance/rpccorpus/recorder/go.mod','conformance/rpccorpus/recorder/go.sum']},
 'populated-governance':{
   'binary':bin_dir/'populated-governance',
   'module':'github.com/celestiaorg/celestia-rs/conformance/rpccorpus/recorder',
   'sources':['conformance/rpccorpus/recorder/cmd/populated-governance/main.go',
              'conformance/rpccorpus/recorder/go.mod','conformance/rpccorpus/recorder/go.sum']},
 'rpc-recorder':{
   'binary':bin_dir/'rpc-recorder',
   'module':'github.com/celestiaorg/celestia-rs/conformance/rpccorpus/recorder',
   'sources':['conformance/rpccorpus/recorder/main.go','conformance/rpccorpus/recorder/record.go',
              'conformance/rpccorpus/recorder/validation.go',
              'conformance/rpccorpus/recorder/go.mod','conformance/rpccorpus/recorder/go.sum']},
 'devnet-oracle':{
   'binary':bin_dir/'devnet-oracle',
   'module':'github.com/celestiaorg/celestia-rs/conformance/devnet-oracle',
   'sources':['conformance/devnet-oracle/main.go','conformance/devnet-oracle/go.mod',
              'conformance/devnet-oracle/go.sum']}}
generators={name:{'sha256':digest(value['binary']),'module':value['module'],
 'sources':value['sources'],'build_info':f'capture/{name}-build-info.txt',
 'build_info_sha256':digest(cap/f'{name}-build-info.txt')}
 for name,value in groups.items()}
metadata={
 'schema_version':1,'captured_at':datetime.datetime.now(datetime.timezone.utc).isoformat(),
 'method':'fresh tagged '+os.environ['APP_VERSION']+' governance workload and live four-transport capture on one isolated devnet',
 'state_identity':{k:transport[k] for k in ('chain_id','tip_height','query_height','app_hash')},
 'source_sha256':{p:digest(root/p) for p in sources},
 'artifact_sha256':{p:digest(out/p) for p in artifacts},
 'generator_binaries':generators,
 'omissions':transport['omissions'],
 'regenerate':'MAINNET_OBSERVATION=<fresh observation.json> conformance/mainnet-rpc/populated-governance/record.sh'}
(cap/'metadata.json').write_text(json.dumps(metadata,indent=2)+'\n')
PY
# verify.py checks the retained historical package, not this capture.
# Check that the new capture's own receipts are of the target oracle.
python3 "$ROOT/conformance/mainnet-rpc/oracle.py" check-capture \
  "$OUT/capture/mainnet-observation.json" \
  "$OUT/capture/app-build.json" \
  "$OUT/capture/core-build.json"
echo "wrote $OUT"
