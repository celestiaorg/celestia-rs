#!/usr/bin/env bash
# Node of a genesis run (README.md): builds celestia-rs at the pinned commit,
# block-syncs Celestia mainnet from height 1 over P2P on local NVMe, and runs
# the watcher and the progress uploads.
#
# Instance metadata:
#   genesis-commit       celestia-rs commit
#   genesis-bucket       gs:// prefix of this run
#   genesis-public-rpc   public RPC with full history (watcher reference)
#   genesis-archive-peer optional id@host:port; else read from the bucket
#   genesis-archive-rpc  optional http://host:26657; else read from the bucket
#
# The node is never restarted automatically: if it exits, the run stops
# there (fail closed). A VM boot starts it again and records the start.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
src=$(cd "$here/../.." && pwd)
MD=http://metadata.google.internal/computeMetadata/v1/instance
attr() { curl -fsS -m 10 -H Metadata-Flavor:Google "$MD/attributes/genesis-$1" 2>/dev/null || true; }
commit=$(attr commit)
bucket=$(attr bucket)
public=$(attr public-rpc)
[[ $bucket == gs://* ]] || { echo "genesis-bucket must be a gs:// prefix" >&2; exit 1; }
[[ $public == https://* ]] || { echo "genesis-public-rpc must be an https URL" >&2; exit 1; }
DATA=/data
STATE=/var/lib/genesis-run
mkdir -p "$STATE"

# Local NVMe, striped. Local SSD data does not survive a VM stop: if this
# is a boot after the home was made, the run is over.
if ! mountpoint -q "$DATA"; then
  if [[ -f $STATE/home-created ]]; then
    echo "$(date -u +%FT%TZ) local SSD data lost after a VM stop" >>"$STATE/ALERT"
    gcloud storage cp "$STATE/ALERT" "$bucket/ALERT" || true
    exit 1
  fi
  DEBIAN_FRONTEND=noninteractive apt-get install -yq mdadm
  mapfile -t devs < <(ls /dev/disk/by-id/google-local-nvme-ssd-* 2>/dev/null)
  ((${#devs[@]} > 0)) || { echo "no local NVMe SSD" >&2; exit 1; }
  dev=${devs[0]}
  if ((${#devs[@]} > 1)); then
    mdadm --create /dev/md0 --level=0 --raid-devices="${#devs[@]}" --run "${devs[@]}"
    dev=/dev/md0
  fi
  mkfs.ext4 -q -m 0 -E lazy_itable_init=0,lazy_journal_init=0 "$dev"
  mkdir -p "$DATA"
  mount -o noatime "$dev" "$DATA"
fi
RUN=$DATA/run
mkdir -p "$RUN/logs"

# Build once, at the pinned commit.
bin=/usr/local/bin/celestia-rs
if [[ ! -x $bin ]]; then
  apt-get update -q
  DEBIAN_FRONTEND=noninteractive apt-get install -yq build-essential clang libclang-dev cmake \
    pkg-config jq python3
  export HOME=/root PATH=/root/.cargo/bin:$PATH
  curl -fsSL --retry 5 --retry-all-errors --proto =https https://sh.rustup.rs -o /tmp/rustup-init.sh
  sh /tmp/rustup-init.sh -y --profile minimal --default-toolchain none
  (cd "$src" && cargo build -q --release --locked -p celestia-rs)
  install -m 755 "$src/target/release/celestia-rs" "$bin"
  { echo "commit $commit"; sha256sum "$bin"; "$bin" version 2>/dev/null || true; } >"$RUN/build.txt"
fi

# Peers: from metadata, else from the archive peer's files in the bucket.
peer=$(attr archive-peer)
archive_rpc=$(attr archive-rpc)
for _ in $(seq 1 60); do
  [[ -n $peer && -n $archive_rpc ]] && break
  peer=$(gcloud storage cat "$bucket/peer.txt" 2>/dev/null || true)
  archive_rpc=$(gcloud storage cat "$bucket/archive-rpc.txt" 2>/dev/null || true)
  sleep 30
done
[[ $peer =~ ^[0-9a-f]{40}@[^@[:space:]]+:[0-9]+$ ]] || { echo "no archive peer" >&2; exit 1; }
[[ $archive_rpc =~ ^http://[^[:space:]]+$ ]] || { echo "no archive RPC" >&2; exit 1; }

HOME_DIR=$DATA/home
if [[ ! -f $HOME_DIR/config/genesis.json ]]; then
  # Downloads and checks the mainnet genesis (SHA-256 pinned in the binary).
  # If the download fails, init keeps a placeholder genesis; `start
  # --network mainnet` checks the genesis at every start and downloads it
  # again, or exits, so the node never runs on the placeholder.
  "$bin" init genesis-sync --network mainnet --home "$HOME_DIR"
  "$bin" config set app state-sync.snapshot-interval 0 --home "$HOME_DIR"
  # App-state pruning as in the December benchmark (keep 100 versions,
  # prune every commit). Since #821, pruning = "default" keeps Go's 362,880
  # versions, which doubled the apply time per block at 733k-753k in run
  # g1217b. Pruning removes old versions only; the app hash is the same.
  "$bin" config set app pruning custom --home "$HOME_DIR"
  "$bin" config set app pruning-keep-recent 100 --home "$HOME_DIR"
  "$bin" config set app pruning-interval 1 --home "$HOME_DIR"
  # The watcher captures every height before it is pruned. It captures
  # about 5,000 heights/s from the local RPC; sync averaged 46 blocks/s
  # in the December run and peaks at a few hundred on empty early blocks.
  # Worst case disk: 30,000 blocks of 8.2 MB (heights 8.97M-9.51M) is
  # about 246 GB of the ~750 GB local SSD.
  "$bin" config set app min-retain-blocks 30000 --home "$HOME_DIR"
  # The archive peer has a private address and answers within 1 ms.
  "$bin" config set config p2p.addr_book_strict false --home "$HOME_DIR"
  "$bin" config set config p2p.flush_throttle_timeout 1ms --home "$HOME_DIR"
  touch "$STATE/home-created"
fi

# Add the archive peer to the mainnet peers that init wrote. The
# --p2p.persistent_peers flag would replace them, not add to them.
peers=$("$bin" config get config p2p.persistent_peers --home "$HOME_DIR" 2>/dev/null || true)
if [[ ,$peers, != *",$peer,"* ]]; then
  "$bin" config set config p2p.persistent_peers "${peers:+$peers,}$peer" --home "$HOME_DIR"
fi
retain=$("$bin" config get app min-retain-blocks --home "$HOME_DIR")

printf '%s\t%s\t%s\n' "$(date -u +%s)" "$commit" "${GENESIS_START_REASON:-vm boot}" >>"$RUN/starts.tsv"

cat >/etc/systemd/system/genesis-node.service <<EOF
[Unit]
Description=genesis run node (celestia-rs block sync from height 1)
After=network-online.target
[Service]
LimitNOFILE=65536
ExecStart=$bin start --home $HOME_DIR --network mainnet --db-cache-mib 8192
Restart=no
StandardOutput=append:$RUN/logs/node.log
StandardError=append:$RUN/logs/node.log
EOF
cat >/etc/systemd/system/genesis-watcher.service <<EOF
[Unit]
Description=genesis run watcher (every height against the archive and public RPC)
After=genesis-node.service
[Service]
ExecStart=/usr/bin/python3 $here/watcher.py --archive $archive_rpc --public $public --retain $retain --out $RUN
Restart=always
RestartSec=10
StandardOutput=append:$RUN/logs/watcher.log
StandardError=append:$RUN/logs/watcher.log
EOF
cat >/etc/systemd/system/genesis-sample.service <<EOF
[Unit]
Description=genesis run sample and upload
[Service]
Type=oneshot
ExecStart=/bin/bash $here/sample.sh $RUN $public $bucket
EOF
cat >/etc/systemd/system/genesis-sample.timer <<EOF
[Unit]
Description=genesis run sample every 5 minutes
[Timer]
OnBootSec=2min
OnUnitActiveSec=5min
[Install]
WantedBy=timers.target
EOF
cat >/etc/systemd/system/genesis-diag.service <<EOF
[Unit]
Description=genesis run: read-only diagnostics on request from the bucket
[Service]
ExecStart=/bin/bash $here/diag.sh node $bucket $RUN
Restart=always
RestartSec=60
EOF
systemctl daemon-reload
systemctl start genesis-node.service genesis-watcher.service genesis-diag.service
systemctl enable --now genesis-sample.timer
