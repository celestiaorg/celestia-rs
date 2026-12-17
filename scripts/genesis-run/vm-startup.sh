#!/usr/bin/env bash
# Startup script of both genesis-run VMs (README.md). It fetches celestia-rs
# at the pinned commit and runs that commit's role script, so a VM never runs
# scripts from a different commit than the node it builds.
#
# Instance metadata (no address or node id is ever in the repository):
#   genesis-role     node or peer
#   genesis-commit   40-hex celestia-rs commit
#   (role scripts read the other genesis-* keys)
set -euo pipefail
MD=http://metadata.google.internal/computeMetadata/v1/instance
attr() { curl -fsS -m 10 -H Metadata-Flavor:Google "$MD/attributes/genesis-$1"; }

role=$(attr role)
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
exec bash "$src/scripts/genesis-run/$role.sh"
