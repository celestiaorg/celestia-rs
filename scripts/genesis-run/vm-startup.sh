#!/usr/bin/env bash
# Startup script of both genesis-run VMs (README.md). It fetches celestia-rs
# at the pinned commit and runs that commit's role script, so a VM never runs
# scripts from a different commit than the node it builds.
#
# Instance metadata (no address or node id is ever in the repository):
#   genesis-role     node or peer
#   genesis-commit   40-hex celestia-rs commit
#   genesis-bucket   gs:// prefix of the run
#   (role scripts read the other genesis-* keys)
#
# The output goes to the serial console and to $bucket/startup-<role>.log.
# On a failure it also writes $bucket/ALERT-startup-<role> and uploads the
# archive.log tail (peer), because there may be no ssh access to the VM.
set -uo pipefail
MD=http://metadata.google.internal/computeMetadata/v1/instance
attr() { curl -fsS -m 10 -H Metadata-Flavor:Google "$MD/attributes/genesis-$1"; }

role=$(attr role) || role=unknown
bucket=$(attr bucket) || bucket=''
log=${GENESIS_LOG_DIR:-/var/log}/genesis-startup-$role.log

upload() { # upload RC: the startup log, and on a failure the alert
  local rc=$1 tmp
  [[ $bucket == gs://* ]] || return 0
  gcloud storage cp -q "$log" "$bucket/startup-$role.log" || true
  ((rc == 0)) && return 0
  tmp=$(mktemp)
  { echo "$(date -u +%FT%TZ) $role startup failed (exit $rc) on $(hostname)"; tail -n 30 "$log"; } >"$tmp"
  if [[ -f /var/lib/genesis-run/archive.log ]]; then
    tail -n 200 /var/lib/genesis-run/archive.log | gcloud storage cp -q - "$bucket/archive-tail.log" || true
  fi
  gcloud storage cp -q "$tmp" "$bucket/ALERT-startup-$role" || true
}

main() {
set -e
commit=$(attr commit)
[[ $role =~ ^(node|peer)$ ]] || { echo "genesis-role must be node or peer" >&2; exit 1; }
[[ $commit =~ ^[0-9a-f]{40}$ ]] || { echo "genesis-commit must be a full commit" >&2; exit 1; }

src=/opt/genesis-run/src
if [[ ! -d $src/.git ]]; then
  apt-get update -q
  DEBIAN_FRONTEND=noninteractive apt-get install -yq git curl ca-certificates
  git init -q "$src"
  git -C "$src" fetch -q --depth 1 https://github.com/celestiaorg/celestia-rs "$commit"
  git -C "$src" checkout -q FETCH_HEAD
fi
[[ $(git -C "$src" rev-parse HEAD) == "$commit" ]] || { echo "checkout is not $commit" >&2; exit 1; }
bash "$src/scripts/genesis-run/$role.sh"
}

echo "$(date -u +%FT%TZ) genesis $role startup" >>"$log"
(main) 2>&1 | tee -a "$log"
rc=${PIPESTATUS[0]}
echo "$(date -u +%FT%TZ) genesis $role startup exit $rc" >>"$log"
upload "$rc"
exit "$rc"
