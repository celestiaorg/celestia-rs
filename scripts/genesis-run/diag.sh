#!/usr/bin/env bash
# Read-only diagnostics on request, for an operator who sees only the bucket
# (README.md). Every minute the VM reads $BUCKET/diag/<role>/request. Each
# line of it names one entry of the fixed list below; any other line is
# refused. Nothing from the request reaches a shell: no arguments, no paths.
# The output goes to $BUCKET/diag/<role>/out-<version>.txt, once per version
# of the request object. No entry restarts a service or writes to the node
# home or the archive disk.
#
#   diag.sh ROLE BUCKET DIR [--once]
#
# ROLE is node or peer. DIR is the run directory (node) or
# /var/lib/genesis-run (peer). To ask, as the operator:
#   printf 'status\nrates\n' | gcloud storage cp - $BUCKET/diag/node/request
#
# node: status net_info rates node-log watcher-log du config journal
# peer: status archive-log du journal
# both: uptime df free top vmstat diskstats ss
set -uo pipefail
role=$1 bucket=$2 dir=$3 once=${4:-}
[[ $role =~ ^(node|peer)$ ]] || { echo "ROLE must be node or peer" >&2; exit 2; }
home=/data/home
req=$bucket/diag/$role/request
last=$dir/diag-last
t() { timeout 60 "$@"; }
both=" uptime df free top vmstat diskstats ss "
listed() {
  case $role in
    node) [[ "$both status net_info rates node-log watcher-log du config journal " == *" $1 "* ]] ;;
    peer) [[ "$both status archive-log du journal " == *" $1 "* ]] ;;
  esac
}

one() {
  case "$role:$1" in
    *:uptime) t uptime ;;
    *:df) t df -h ;;
    *:free) t free -m ;;
    *:top) t top -b -n 1 | head -n 40 ;;
    *:vmstat) t vmstat 1 5 ;;
    *:diskstats) cat /proc/diskstats; sleep 5; cat /proc/diskstats ;;
    *:ss) t ss -tn state established ;;
    node:status) t curl -fsS -m 10 http://127.0.0.1:26657/status ;;
    node:net_info) t curl -fsS -m 10 http://127.0.0.1:26657/net_info ;;
    node:rates) tail -c 50000000 "$dir/logs/node.log" | grep -a 'Block Sync Rate' | tail -n 100 ;;
    node:node-log) tail -n 300 "$dir/logs/node.log" ;;
    node:watcher-log) tail -n 100 "$dir/logs/watcher.log" ;;
    node:du) t du -sh "$home"/data/* ;;
    node:config) cat "$home/config/app.toml" "$home/config/config.toml" ;;
    node:journal) t journalctl -u genesis-node -u genesis-watcher -n 200 --no-pager ;;
    peer:status) t curl -fsS -m 10 http://127.0.0.1:26657/status ;;
    peer:archive-log) tail -n 300 "$dir/archive.log" ;;
    peer:du) t du -sh "$dir/overlay/upper" ;;
    peer:journal) t journalctl -u genesis-archive -u genesis-overlay-guard -n 200 --no-pager ;;
    *) echo "refused: not in the list" ;;
  esac
}

poll() {
  local gen out n=0 name
  gen=$(gcloud storage objects describe "$req" --format='value(generation)' 2>/dev/null) || return 0
  [[ $gen =~ ^[0-9]+$ ]] || return 0
  [[ $(cat "$last" 2>/dev/null) == "$gen" ]] && return 0
  out=$(mktemp)
  while IFS= read -r name && ((n++ < 20)); do
    echo "===== $name ($(date -u +%FT%TZ))"
    if [[ $name =~ ^[a-z_-]{1,32}$ ]] && listed "$name"; then
      one "$name" 2>&1
    else
      echo "refused: not in the list"
    fi
  done < <(gcloud storage cat "$req" 2>/dev/null) >"$out"
  gcloud storage cp -q "$out" "$bucket/diag/$role/out-$gen.txt" && echo "$gen" >"$last"
}

while :; do
  poll
  [[ $once == --once ]] && exit 0
  sleep 60
done
