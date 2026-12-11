#!/usr/bin/env bash
# Builds the pinned external signers for run.sh into $SIGNER_BIN
# (default target/remote-signers-bin). Needs cargo, Go (it fetches the Go
# toolchain cosmos/kms asks for) and git. Binaries that exist are kept.
#
#   tmkms-0.15.0            iqlusioninc/tmkms v0.15.0, softsign + yubihsm
#   tmkms-0.14.0-celestia   celestiaorg/tmkms v0.14.0-celestia, softsign
#   horcrux                 celestiaorg/horcrux v3.3.3-celestia
#   cosmos-kms              cosmos/kms v0.1.0
#   celestia-kms            celestiaorg/kms v0.1.1-celestia (adds SignRawBytes)
#   mockhsm-connector       ./mockhsm (YubiHSM 2 stand-in)
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
BIN=${SIGNER_BIN:-$ROOT/target/remote-signers-bin}
SRC=${SIGNER_SRC:-$ROOT/target/remote-signers-src}
mkdir -p "$BIN" "$SRC"
BIN=$(cd "$BIN" && pwd)

TMKMS_STOCK=v0.15.0
TMKMS_CELESTIA=v0.14.0-celestia
HORCRUX=v3.3.3-celestia
COSMOS_KMS=v0.1.0
CELESTIA_KMS=${CELESTIA_KMS:-v0.1.1-celestia}

checkout() { # <repo url> <tag> <dir>
  [ -d "$3/.git" ] || git -c advice.detachedHead=false clone -q --depth 1 --branch "$2" "$1" "$3"
  git -C "$3" fetch -q --depth 1 origin tag "$2"
  git -C "$3" -c advice.detachedHead=false checkout -q "$2"
}

tmkms() { # <repo url> <tag> <features> <binary name>
  [ -x "$BIN/$4" ] && return
  echo "== $4"
  cargo install -q --locked --git "$1" --tag "$2" --features "$3" \
    --root "$SRC/$4" --target-dir "$SRC/cargo-target" tmkms
  cp "$SRC/$4/bin/tmkms" "$BIN/$4"
}
tmkms https://github.com/iqlusioninc/tmkms $TMKMS_STOCK softsign,yubihsm tmkms-0.15.0
tmkms https://github.com/celestiaorg/tmkms $TMKMS_CELESTIA softsign tmkms-0.14.0-celestia

if [ ! -x "$BIN/horcrux" ]; then
  echo "== horcrux"
  checkout https://github.com/celestiaorg/horcrux $HORCRUX "$SRC/horcrux"
  (cd "$SRC/horcrux" && go build -o "$BIN/horcrux" ./cmd/horcrux)
fi

if [ ! -x "$BIN/cosmos-kms" ]; then
  echo "== cosmos-kms"
  checkout https://github.com/cosmos/kms $COSMOS_KMS "$SRC/cosmos-kms"
  (cd "$SRC/cosmos-kms" && GOTOOLCHAIN=auto go build -o "$BIN/cosmos-kms" ./cmd/kms)
fi

if [ ! -x "$BIN/celestia-kms" ]; then
  echo "== celestia-kms"
  checkout https://github.com/celestiaorg/kms $CELESTIA_KMS "$SRC/celestia-kms"
  (cd "$SRC/celestia-kms" && GOTOOLCHAIN=auto go build -o "$BIN/celestia-kms" ./cmd/kms)
fi

if [ ! -x "$BIN/mockhsm-connector" ]; then
  echo "== mockhsm-connector"
  # A debug build: the yubihsm crate refuses MockHSM in release builds.
  cargo build -q --locked --manifest-path "$ROOT/conformance/remote-signers/mockhsm/Cargo.toml" \
    --target-dir "$SRC/cargo-target"
  cp "$SRC/cargo-target/debug/mockhsm-connector" "$BIN/mockhsm-connector"
fi
ls -l "$BIN"
