#!/usr/bin/env python3
"""Check a live-tx fixture that record.sh wrote for the target oracle.

usage: verify.py --target <fixture dir>

It checks the receipt (oracle.py check-package: target identity, observation
window, every hash and source copy), then binds capture/metadata.json to it:
the metadata sources are the receipt's source copies, every metadata artifact
hash holds, the capture's build and observation files are the receipt inputs,
the devnet ran the target release, and each generator receipt names the
target Go toolchain. conformance/mainnet-rpc/tests/test_live_tx.py checks the
transaction behaviour of the same fixture. The retained v105-live-tx fixture
has no receipt; test_live_tx.py checks it against its original hashes.
"""
import hashlib
import importlib.util
import json
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[3]
PACKAGE = "live-tx"
# Bound by the receipt in addition to the metadata sources.
ORACLE_SOURCE = "conformance/mainnet-rpc/oracle.py"
# Capture copies that must equal the receipt inputs.
CAPTURE_INPUTS = {
    "capture/mainnet-observation.json": "mainnet-observation.json",
    "capture/app-build.json": "app-build.json",
    "capture/app-build-info.txt": "app-build-info.txt",
    "capture/core-build.json": "core-build.json",
}
GENERATORS = {"abci-recorder", "live-tx", "rpc-recorder", "devnet-oracle"}


def load_module(name, path):
    # No bytecode next to other verifiers' exact file inventories.
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    old, sys.dont_write_bytecode = sys.dont_write_bytecode, True
    try:
        spec.loader.exec_module(module)
    finally:
        sys.dont_write_bytecode = old
    return module


def sha256(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def verify_target(directory):
    directory = Path(directory)
    oracle = load_module("live_tx_target_oracle", ROOT / ORACLE_SOURCE)
    target = oracle.target()
    receipt = oracle.check_package(directory, target, package=PACKAGE)
    metadata = json.loads((directory / "capture/metadata.json").read_text())

    sources = metadata["source_sha256"]
    if set(receipt["sources"]) != set(sources) | {ORACLE_SOURCE} \
            or any(receipt["sources"][name] != digest for name, digest in sources.items()):
        raise ValueError("metadata sources are not the receipt's source copies")
    for name, digest in metadata["artifact_sha256"].items():
        if sha256(directory / name) != digest:
            raise ValueError(f"metadata hash of artifact {name} differs")
    for copy, bound in CAPTURE_INPUTS.items():
        if (directory / copy).read_bytes() != (directory / bound).read_bytes():
            raise ValueError(f"{copy} is not the receipt's {bound}")

    meta = json.loads((directory / "meta.json").read_text())
    if (meta["celestia_app"], meta["celestia_core"]) != (target["celestia_app"], target["celestia_core"]):
        raise ValueError(f"devnet release is not the target {target['celestia_app']}")

    generators = metadata["generator_binaries"]
    if set(generators) != GENERATORS:
        raise ValueError(f"generators differ from {sorted(GENERATORS)}")
    for name, generator in generators.items():
        info = directory / generator["build_info"]
        if sha256(info) != generator["build_info_sha256"]:
            raise ValueError(f"{name} build receipt differs")
        if not info.read_text().splitlines()[0].endswith(f": {target['go_toolchain']}"):
            raise ValueError(f"{name} was not built with {target['go_toolchain']}")
        if not set(generator["sources"]) <= set(sources):
            raise ValueError(f"{name} sources are not bound")
    return receipt


def main(argv):
    if len(argv) != 3 or argv[1] != "--target":
        print(__doc__.split("\n\n")[1], file=sys.stderr)
        return 2
    try:
        verify_target(argv[2])
    except (KeyError, OSError, ValueError) as error:
        print(f"live-tx target check failed: {error}", file=sys.stderr)
        return 1
    print(f"live-tx target fixture verified: {argv[2]}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
