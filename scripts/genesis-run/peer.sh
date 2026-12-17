#!/usr/bin/env bash
# Archive peer of a genesis run (README.md): serves stored mainnet blocks over
# block sync and RPC from an existing archive disk, attached read-only.
#
# Instance metadata:
#   genesis-commit   celestia-rs commit (builds conformance/blockstore-rpc)
#   genesis-bucket   gs:// prefix of this run (peer.txt goes there)
#   genesis-archive-dir  optional: the directory on the disk that holds
#                    blockstore.db and state.db (default: found by search)
# The archive disk is attached with --device-name=archive --mode=ro.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
src=$(cd "$here/../.." && pwd)
# shellcheck source=scripts/bench/lib.sh
. "$src/scripts/bench/lib.sh" # BENCH_GOLANG, BENCH_GOLANG_SHA256
MD=http://metadata.google.internal/computeMetadata/v1/instance
attr() { curl -fsS -m 10 -H Metadata-Flavor:Google "$MD/attributes/genesis-$1" 2>/dev/null || true; }
bucket=$(attr bucket)
[[ $bucket == gs://* ]] || { echo "genesis-bucket must be a gs:// prefix" >&2; exit 1; }
STATE=/var/lib/genesis-run
mkdir -p "$STATE/p2p" /archive

if ! mountpoint -q /archive; then
  dev=/dev/disk/by-id/google-archive
  [[ -e $dev ]] || { echo "no disk attached as device name 'archive'" >&2; exit 1; }
  part=$dev
  [[ -e $dev-part1 ]] && part=$dev-part1
  # noload: ext4 does not replay its journal, so nothing is written.
  mount -o ro,noload "$part" /archive || mount -o ro "$part" /archive
fi
dir=$(attr archive-dir)
if [[ -z $dir ]]; then
  db=$(find /archive -maxdepth 5 -type d -name blockstore.db -print -quit)
  [[ -n $db ]] || { echo "no blockstore.db on the archive disk" >&2; exit 1; }
  dir=$(dirname "$db")
fi
[[ -d $dir/blockstore.db && -d $dir/state.db ]] || { echo "$dir lacks blockstore.db or state.db" >&2; exit 1; }

bin=/usr/local/bin/blockstore-rpc
if [[ ! -x $bin ]]; then
  DEBIAN_FRONTEND=noninteractive apt-get install -yq build-essential
  curl -fsSL --retry 5 --retry-all-errors -o /tmp/go.tgz "https://go.dev/dl/$BENCH_GOLANG.linux-amd64.tar.gz"
  echo "$BENCH_GOLANG_SHA256  /tmp/go.tgz" | sha256sum -c --quiet
  tar -C /usr/local -xzf /tmp/go.tgz
  (cd "$src/conformance/blockstore-rpc" && HOME=/root /usr/local/go/bin/go build -o "$bin" .)
fi

cat >/etc/systemd/system/genesis-archive.service <<EOF
[Unit]
Description=genesis run archive peer (blockstore-rpc, read-only)
After=network-online.target
[Service]
ExecStart=$bin -dir $dir -backend pebbledb -chain-id celestia -laddr tcp://0.0.0.0:26657 -p2p-laddr tcp://0.0.0.0:26656 -node-key $STATE/p2p/node_key.json
Restart=always
RestartSec=5
StandardOutput=append:$STATE/archive.log
StandardError=append:$STATE/archive.log
[Install]
WantedBy=multi-user.target
EOF
systemctl daemon-reload
systemctl enable --now genesis-archive.service

# Publish the peer address to the run's bucket (never to the repository).
ip=$(curl -fsS -m 10 -H Metadata-Flavor:Google "$MD/network-interfaces/0/ip")
for _ in $(seq 1 120); do
  id=$(sed -nE 's/.*block sync peer: ([0-9a-f]{40})@.*/\1/p' "$STATE/archive.log" | tail -n 1)
  [[ -n $id ]] && break
  sleep 5
done
if [[ -z ${id:-} ]]; then
  # The archive is mounted read-only and stays so. If Pebble needs to write
  # (a lock file, a WAL replay), stop here; never remount it read-write.
  if grep -qiE 'read-only file system|EROFS|permission denied|lock' "$STATE/archive.log"; then
    echo "blockstore-rpc cannot open the archive read-only; it is not remounted read-write. Copy the archive to a writable disk, or fix blockstore-rpc." >&2
  fi
  echo "blockstore-rpc did not report its node id; last lines of $STATE/archive.log:" >&2
  tail -n 20 "$STATE/archive.log" >&2
  systemctl stop genesis-archive.service
  exit 1
fi
printf '%s@%s:26656\n' "$id" "$ip" >"$STATE/peer.txt"
printf 'http://%s:26657\n' "$ip" >"$STATE/archive-rpc.txt"
gcloud storage cp "$STATE/peer.txt" "$STATE/archive-rpc.txt" "$bucket/"
