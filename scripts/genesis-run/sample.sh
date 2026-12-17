#!/usr/bin/env bash
# One progress sample of a genesis run, then the upload (README.md).
#
#   sample.sh RUN_DIR PUBLIC_RPC BUCKET_PREFIX
#
# Appends "epoch height catching_up peers public_tip" to heights.tsv. A
# source that does not answer writes "?" (report.py does not count it as
# within the lag). It also appends a row of machine and block sync figures
# to sys.tsv (sysstat.py). Every call uploads the small files; the checks
# chunks and the log tail go once an hour.
set -uo pipefail
run=$1 public=$2 bucket=$3
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
node=http://127.0.0.1:26657
now=$(date -u +%s)

status=$(curl -fsS -m 10 "$node/status" 2>/dev/null)
height=$(jq -r '.result.sync_info.latest_block_height // "?"' <<<"$status" 2>/dev/null || echo "?")
catching=$(jq -r '.result.sync_info.catching_up // "?"' <<<"$status" 2>/dev/null || echo "?")
peers=$(curl -fsS -m 10 "$node/net_info" 2>/dev/null | jq -r '.result.n_peers // "?"' 2>/dev/null || echo "?")
tip=$(curl -fsS -m 10 "$public/status" 2>/dev/null | jq -r '.result.sync_info.latest_block_height // "?"' 2>/dev/null || echo "?")
[[ $height =~ ^[0-9]+$ ]] || height="?"
[[ $tip =~ ^[0-9]+$ ]] || tip="?"
if [[ $height != "?" ]]; then
  printf '%s\t%s\t%s\t%s\t%s\n' "$now" "$height" "$catching" "$peers" "$tip" >>"$run/heights.tsv"
fi
pid=$(systemctl show -p MainPID --value genesis-node.service 2>/dev/null || echo 0)
python3 "$here/sysstat.py" "$run/sys.tsv" "$run/sysstat-state.json" --data /data --home /data/home \
  --log "$run/logs/node.log" --pid "${pid:-0}" 2>>"$run/logs/sample.log" || true
if ! systemctl is-active -q genesis-node.service 2>/dev/null; then
  grep -q "node not running" "$run/ALERT" 2>/dev/null ||
    echo "$(date -u +%FT%TZ) node not running" >>"$run/ALERT"
fi

small=("$run/heights.tsv" "$run/sys.tsv" "$run/starts.tsv" "$run/summary.json" "$run/build.txt")
[[ -f $run/ALERT ]] && small+=("$run/ALERT")
existing=()
for f in "${small[@]}"; do [[ -f $f ]] && existing+=("$f"); done
((${#existing[@]})) && gcloud storage cp -q "${existing[@]}" "$bucket/" || true

# Hourly: the checks chunks, gaps, exec samples and a log tail.
if (($(date -u +%M) < 5)); then
  tail -n 20000 "$run/logs/node.log" 2>/dev/null | gzip >"$run/node-tail.log.gz"
  # The switch evidence that report.py reads; logs/ is not uploaded.
  grep -aE 'block sync finished|Time to switch to consensus reactor!' "$run/logs/node.log" >"$run/switch.log" 2>/dev/null || true
  gcloud storage rsync -q -x '^(logs/|node\.db.*|.*\.tmp$)' "$run" "$bucket/run" || true
fi
