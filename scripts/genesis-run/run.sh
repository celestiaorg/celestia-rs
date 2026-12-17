#!/usr/bin/env bash
# Dispatcher for a celestia-rs sync from genesis on Google Cloud (README.md).
# Run it with your own gcloud credentials. It never deletes anything.
#
#   run.sh plan     [flags]   print the commands and the price, create nothing
#   run.sh provision [flags]  create the archive peer, wait for its address
#                             in the bucket, then create the node
#   run.sh status   --run-id ID [--bucket-root gs://...]
#
# Every VM carries owner=claude-genesis,genesis-run=ID. The archive disk is
# attached read-only, and only if it carries owner=claude-genesis. Peer
# addresses travel through instance metadata and the run's bucket, never
# through the repository. Prices are inputs (--node-usd-hour,
# --peer-usd-hour): read them from the price list for --zone first.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
OWNER=claude-genesis

die() { echo "run.sh: $*" >&2; exit 1; }
usage() { sed -n '2,14p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 2; }

cmd=${1:-}
[[ $cmd =~ ^(plan|provision|status)$ ]] || usage
shift
run_id='' commit='' zone=us-central1-a bucket_root=gs://fibreda-celestia-rs-genesis
archive_disk='' public_rpc=https://rpc.celestia.pops.one days=10
node_machine=c4-standard-16-lssd peer_machine=n2-standard-8
node_usd_h='' peer_usd_h='' max_usd_day=400 max_usd=450 dry=0 peer_wait_min=60
while (($#)); do
  case $1 in
    --dry-run) dry=1; shift; continue ;;
    --run-id) run_id=$2 ;; --commit) commit=$2 ;; --zone) zone=$2 ;;
    --bucket-root) bucket_root=$2 ;; --archive-disk) archive_disk=$2 ;;
    --public-rpc) public_rpc=$2 ;; --days) days=$2 ;;
    --node-machine) node_machine=$2 ;; --peer-machine) peer_machine=$2 ;;
    --node-usd-hour) node_usd_h=$2 ;; --peer-usd-hour) peer_usd_h=$2 ;;
    --max-usd-day) max_usd_day=$2 ;; --max-usd) max_usd=$2 ;;
    --peer-wait-min) peer_wait_min=$2 ;;
    *) die "unknown flag $1" ;;
  esac
  shift 2
done
[[ $run_id =~ ^[a-z0-9-]{1,20}$ ]] || die "--run-id: lower-case letters, digits and dashes, at most 20"
bucket=$bucket_root/claude-genesis-$run_id

gc() { # every cloud call; plan and --dry-run print it instead
  if [[ $cmd == plan ]] || ((dry)); then printf '+'; printf ' %q' "$@"; printf '\n'; else "$@"; fi
}

if [[ $cmd == status ]]; then
  gcloud compute instances list --filter="labels.owner=$OWNER AND labels.genesis-run=$run_id" \
    --format='table(name,zone.basename(),status,labels.genesis-run)'
  gcloud storage cat "$bucket/summary.json" 2>/dev/null && echo
  gcloud storage cat "$bucket/heights.tsv" 2>/dev/null | tail -n 3
  gcloud storage cat "$bucket/ALERT" 2>/dev/null && echo "ALERT present" || true
  for a in ALERT-startup-peer ALERT-startup-node ALERT-overlay; do
    gcloud storage cat "$bucket/$a" 2>/dev/null && echo "$a present" || true
  done
  exit 0
fi

[[ $commit =~ ^[0-9a-f]{40}$ ]] || die "--commit: a full 40-hex celestia-rs commit"
[[ -n $archive_disk ]] || die "--archive-disk: the existing archive disk to attach read-only"
if ! [[ $days =~ ^[0-9]+$ ]] || ((days < 1 || days > 14)); then die "--days: 1 to 14"; fi
[[ $peer_wait_min =~ ^[0-9]+$ ]] || die "--peer-wait-min: whole minutes"
num='^[0-9]+(\.[0-9]+)?$'
[[ $node_usd_h =~ $num && $peer_usd_h =~ $num ]] || die "--node-usd-hour and --peer-usd-hour: list prices for $zone"

# Upper-bound price before anything is created (VMs run until --days).
per_day=$(awk -v n="$node_usd_h" -v p="$peer_usd_h" 'BEGIN { printf "%.2f", (n + p) * 24 }')
total=$(awk -v d="$per_day" -v n="$days" 'BEGIN { printf "%.2f", d * n }')
echo "price: \$$per_day/day for $node_machine + $peer_machine, at most \$$total for $days days (plus boot disks and storage)"
awk -v t="$per_day" -v m="$max_usd_day" 'BEGIN { exit !(t <= m) }' || die "refusing: \$$per_day/day exceeds --max-usd-day $max_usd_day"
awk -v t="$total" -v m="$max_usd" 'BEGIN { exit !(t <= m) }' || die "refusing: \$$total exceeds --max-usd $max_usd"

# The archive disk must be ours and unattached.
if [[ $cmd == provision ]] && ((dry == 0)); then
  owner=$(gcloud compute disks describe "$archive_disk" --zone "$zone" --format='value(labels.owner)')
  [[ $owner == "$OWNER" ]] || die "disk $archive_disk is not labelled owner=$OWNER (found '$owner')"
  users=$(gcloud compute disks describe "$archive_disk" --zone "$zone" --format='value(users)')
  [[ -z $users ]] || die "disk $archive_disk is attached to $users"
  # A used bucket holds an old peer address or alert; it is never deleted.
  if gcloud storage ls "$bucket/" >/dev/null 2>&1; then die "$bucket already exists; choose a new --run-id"; fi
else
  echo "check: gcloud compute disks describe $archive_disk --zone $zone --format='value(labels.owner,users)'  (must be $OWNER, unattached)"
fi

labels="owner=$OWNER,genesis-run=$run_id"
common=(--zone "$zone" --image-family ubuntu-2404-lts-amd64 --image-project ubuntu-os-cloud
  --scopes storage-rw --labels "$labels" --max-run-duration "${days}d" --instance-termination-action STOP
  --metadata-from-file "startup-script=$here/vm-startup.sh")

gc gcloud compute instances create "genesis-peer-$run_id" "${common[@]}" \
  --machine-type "$peer_machine" --boot-disk-size 50GB \
  --disk "name=$archive_disk,device-name=archive,mode=ro,auto-delete=no" \
  --metadata "genesis-role=peer,genesis-commit=$commit,genesis-bucket=$bucket"

# The node (the expensive VM) is created only after the peer has published
# its address to the bucket; the node reads it from there.
wait_for_peer() {
  if [[ $cmd == plan ]] || ((dry)); then
    echo "+ wait for $bucket/peer.txt (at most $peer_wait_min min; stop on $bucket/ALERT-startup-peer)"
    return
  fi
  local deadline=$((SECONDS + peer_wait_min * 60))
  echo "waiting for $bucket/peer.txt (at most $peer_wait_min min)"
  until gcloud storage cat "$bucket/peer.txt" >/dev/null 2>&1; do
    if gcloud storage ls "$bucket/ALERT-startup-peer" >/dev/null 2>&1; then
      die "the archive peer failed to start; read $bucket/ALERT-startup-peer and $bucket/startup-peer.log. The node VM was not created."
    fi
    ((SECONDS < deadline)) || die "no $bucket/peer.txt after $peer_wait_min min; read $bucket/startup-peer.log. The node VM was not created."
    sleep "${GENESIS_POLL_S:-30}"
  done
}
wait_for_peer

# c4 -lssd machines need an explicit choice for their local SSDs on stop.
# The run ends on a stop anyway (node.sh writes ALERT on lost data).
gc gcloud compute instances create "genesis-node-$run_id" "${common[@]}" \
  --machine-type "$node_machine" --boot-disk-size 100GB --boot-disk-type hyperdisk-balanced \
  --discard-local-ssds-at-termination-timestamp=true \
  --metadata "genesis-role=node,genesis-commit=$commit,genesis-bucket=$bucket,genesis-public-rpc=$public_rpc"

echo "bucket: $bucket (progress: heights.tsv, summary.json; ALERT on a problem)"
