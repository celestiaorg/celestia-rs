#!/usr/bin/env python3
"""Check a node-metadata package that record.sh wrote for the target oracle.

usage: verify.py --target <package dir>

It checks the receipt (oracle.py check-package: target identity, observation
window, every hash and source), then consensus.json: all six routes answered
with a JSON-RPC result, the release identity of abci_info, the app version
query and status, a connected peer, the genesis chain, and provenance that
names the receipt's binary, genesis and recorder. The retained v10.5.0
capture is a schema baseline read by the Rust runtime_metadata tests.
"""
import base64
import hashlib
import importlib.util
import json
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[2]
PACKAGE = "node-metadata"
RECORDER = "conformance/node-metadata/record.py"
ROUTES = {
    "status": "/status",
    "net_info": "/net_info",
    "abci_info": "/abci_info",
    "app_version": '/abci_query?path=%22/app/version%22',
    "consensus_state": "/consensus_state",
    "dump_consensus_state": "/dump_consensus_state",
}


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


def results(capture):
    responses = capture["responses"]
    if set(responses) != set(ROUTES):
        raise ValueError(f"recorded routes differ from {sorted(ROUTES)}")
    out = {}
    for route, suffix in ROUTES.items():
        answer = responses[route]
        if not answer["request"].endswith(suffix):
            raise ValueError(f"{route}: route request differs")
        body = json.loads(answer["body"])
        if answer["status"] != 200 or "error" in body or not isinstance(body.get("result"), dict):
            raise ValueError(f"{route}: no successful JSON-RPC answer")
        out[route] = body["result"]
    return out


def verify_target(directory):
    directory = Path(directory)
    oracle = load_module("node_metadata_oracle", ROOT / "conformance/mainnet-rpc/oracle.py")
    target = oracle.target()
    receipt = oracle.check_package(directory, target, package=PACKAGE)
    capture = json.loads((directory / "consensus.json").read_text())
    genesis = directory / "genesis.json"
    chain = json.loads(genesis.read_text())["chain_id"]
    answers = results(capture)

    info = answers["abci_info"]["response"]
    app = str(target["app_version"])
    query = answers["app_version"]["response"]
    node = answers["status"]["node_info"]
    if (info.get("data"), info.get("version"), str(info.get("app_version"))) != \
            ("celestia-app", target["api_identity"], app) or node["protocol_version"]["app"] != app:
        raise ValueError(f"runtime identity is not {target['celestia_app']}")
    if query.get("code", 0) != 0 or not query.get("value"):
        raise ValueError("the /app/version query did not answer")
    if base64.b64decode(query["value"]) != target["api_identity"].encode():
        raise ValueError(f"/app/version identity is not {target['api_identity']}")
    if node["network"] != chain or answers["dump_consensus_state"]["round_state"]["height"] in (None, "0"):
        raise ValueError("answers are not from the genesis chain")
    net = answers["net_info"]
    if net["n_peers"] in ("0", 0) or not net["peers"] or not answers["dump_consensus_state"]["peers"]:
        raise ValueError("no connected peer was recorded")

    provenance = capture["provenance"]
    build = json.loads((directory / "app-build.json").read_text())
    if provenance["application_module"] != target["build_stamp"] or \
            provenance["application_commit"] != target["celestia_app_commit"] or \
            provenance["binary_sha256"] != build["binary_sha256"] or \
            provenance["build_recipe"] != build or \
            provenance["genesis_sha256"] != hashlib.sha256(genesis.read_bytes()).hexdigest() or \
            provenance["recorder_sha256"] != receipt["sources"].get(RECORDER) or \
            provenance["go_build_info"].splitlines()[0].split()[-1] != target["go_toolchain"]:
        raise ValueError("provenance is not the receipt's binary, genesis and recorder")


def main():
    if len(sys.argv) != 3 or sys.argv[1] != "--target":
        sys.exit(__doc__)
    try:
        verify_target(sys.argv[2])
    except (KeyError, OSError, ValueError) as error:
        sys.exit(f"target node-metadata package failed: {error}")
    print(f"verified the target node-metadata package {sys.argv[2]}")


if __name__ == "__main__":
    main()
