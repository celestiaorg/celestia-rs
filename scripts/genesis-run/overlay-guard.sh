#!/usr/bin/env bash
# Guard of the archive peer's overlay (peer.sh). blockstore-rpc opens the
# read-only archive through an overlay, so its writes (the Pebble LOCK file)
# land in the overlay's upper dir on the boot disk. A compaction of a 6 TB
# store must never fill that disk: above the limit, this stops the archive
# service and writes an ALERT to the run's bucket.
#
#   overlay-guard.sh UPPER_DIR LIMIT_KIB BUCKET [--once]
set -euo pipefail
upper=$1 limit_kib=$2 bucket=$3 once=${4:-}
[[ $limit_kib =~ ^[0-9]+$ ]] || { echo "LIMIT_KIB must be a number" >&2; exit 2; }
while :; do
  used=$(du -sk "$upper" | cut -f1)
  if ((used > limit_kib)); then
    msg="$(date -u +%FT%TZ) archive overlay upper dir $upper is $used KiB, over $limit_kib KiB; stopped genesis-archive.service so it cannot fill the boot disk"
    echo "$msg" >&2
    systemctl stop genesis-archive.service || true
    printf '%s\n' "$msg" | gcloud storage cp - "$bucket/ALERT-overlay" || true
    exit 1
  fi
  [[ $once == --once ]] && exit 0
  sleep 60
done
