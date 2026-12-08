#!/usr/bin/env bash
# Runs on the fuzz VM (scripts/fuzz/cloud.sh starts it as a vmexec job):
# installs the toolchain, gets the kept corpora from the bucket, then builds
# and runs every target with scripts/fuzz/run-all.sh.
#   vm-run.sh SECONDS_FOR_EACH_TARGET
set -uo pipefail
export HOME=/root
# shellcheck disable=SC1091
. /root/.cargo/env
set -e
seconds=$1
repo=/opt/celestia-rs
out=/root/fuzz-out
corpus=/root/fuzz-corpus
# shellcheck source=scripts/fuzz/lib.sh
. "$repo/scripts/fuzz/lib.sh"
rustup toolchain install nightly --profile minimal >/dev/null 2>&1
cargo install cargo-fuzz --version 0.13.2 --locked >/dev/null 2>&1
command -v jq >/dev/null || { apt-get -qq update && apt-get -qq install -y jq >/dev/null; }
mkdir -p "$out" "$corpus"
mapfile -t targets < <(fuzz_targets "$repo/fuzz/Cargo.toml")
# The corpora of earlier long runs. A target without one starts from its
# checked-in seeds.
for t in "${targets[@]}"; do
  if vmx-gcs get "fuzz-corpus/$t.tgz" "/root/$t.tgz" 2>/dev/null; then
    tar xzf "/root/$t.tgz" -C "$corpus" && rm -f "/root/$t.tgz"
  fi
done
date -u +%s >"$out/started"
rc=0
"$repo/scripts/fuzz/run-all.sh" --seconds "$seconds" --jobs "${#targets[@]}" --out "$out" --corpus "$corpus" || rc=$?
echo "$rc" >"$out/finished"
