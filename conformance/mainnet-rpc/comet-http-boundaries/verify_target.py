#!/usr/bin/env python3
"""Check a Comet HTTP boundary package that record.sh wrote for the target oracle.

usage: verify_target.py <package dir>

It checks the target identity, the observation window and every hash
(oracle.py check-package), then the case checks of the retained verifier
(exact inventory, raw request and response bytes, per-case semantics), the
case inventory of the reviewed capture,
the header-size cutoff, the bound capture source and both local node
identities. The retained capture is checked by v10.5.0/verify.py.
"""
import hashlib
import importlib.util
import json
from pathlib import Path
import sys

HERE = Path(__file__).resolve().parent
PACKAGE = "comet-http"
CAPTURE_SOURCE = "conformance/mainnet-rpc/comet-http-boundaries/capture.py"
NODES = {"zero": 6320, "custom": 6330}
SEARCH = "header-boundary-search"


def load_module(name, path):
    # No bytecode: retained verifiers check the exact files in their directory.
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    old, sys.dont_write_bytecode = sys.dont_write_bytecode, True
    try:
        spec.loader.exec_module(module)
    finally:
        sys.dont_write_bytecode = old
    return module


def oracle_module():
    return load_module("comet_http_oracle", HERE.parent / "oracle.py")


def inventory(capture):
    """Fixed cases in order; the header search depends on the cutoff it finds."""
    return [(case["name"], case["category"], case["oracle"]) for case in capture["cases"] if case["category"] != SEARCH]


def check_identity(identity, name, target):
    status = identity["responses"]["status"]
    abci = identity["responses"]["abci_info"]
    for raw in (status, abci):
        if hashlib.sha256(raw["body"].encode()).hexdigest() != raw["sha256"]:
            raise ValueError(f"{name} identity: raw response hash differs")
    node = json.loads(status["body"])["result"]
    info = json.loads(abci["body"])["result"]["response"]
    app = str(target["app_version"])
    if identity["endpoint"] != f"http://127.0.0.1:{NODES[name]}" or identity["network"] != f"rs-{name}-1" \
            or node["node_info"]["network"] != identity["network"]:
        raise ValueError(f"{name} identity: endpoint or network differs")
    if (identity["app_version"], identity["abci_app_version"], identity["protocol_app"]) != (target["api_identity"], app, app) \
            or (info["version"], str(info["app_version"]), str(node["node_info"]["protocol_version"]["app"])) != (target["api_identity"], app, app):
        raise ValueError(f"{name} identity is not {target['celestia_app']}")
    if identity["height"] != node["sync_info"]["latest_block_height"] or identity["height"] != info["last_block_height"]:
        raise ValueError(f"{name} identity: status and abci_info heights differ")


def verify_target(directory):
    directory = Path(directory)
    oracle = oracle_module()
    target = oracle.target()
    receipt = oracle.check_package(directory, target, package=PACKAGE)
    capture = json.loads((directory / "comet-http-boundaries.json").read_text())
    frozen = json.loads((HERE / "v10.5.0/comet-http-boundaries.json").read_text())
    # Exact inventory, raw request/response bytes and per-case semantics: the
    # case checks of the retained verifier, which name no release.
    retained = load_module("comet_http_retained_verify", HERE / "v10.5.0/verify.py")
    retained.verify_cases(capture)
    if inventory(capture) != inventory(frozen):
        raise ValueError("Comet HTTP case inventory differs from the reviewed capture")
    search = capture["header_search"]
    if search["first_rejected_pad"] != search["last_accepted_pad"] + 1:
        raise ValueError("header search does not bracket one cutoff")
    probes = {case["metadata"]["pad_bytes"]: case["response"]["status"]
              for case in capture["cases"] if case["category"] == SEARCH}
    if probes.get(search["first_rejected_pad"]) != 431 or probes.get(search["last_accepted_pad"], 431) == 431:
        raise ValueError("header search probes do not show the cutoff")
    if capture["oracles"] != {name: {"endpoint": f"http://127.0.0.1:{port}", "limits": frozen["oracles"][name]["limits"]}
                              for name, port in NODES.items()}:
        raise ValueError("oracle endpoints or limits differ from the reviewed configurations")
    if receipt["sources"].get(CAPTURE_SOURCE) not in capture["sources_sha256"].values():
        raise ValueError("capture was not made by the bound capture source")
    for name in NODES:
        check_identity(json.loads((directory / f"{name}-identity.json").read_text()), name, target)


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    try:
        verify_target(sys.argv[1])
    except (KeyError, OSError, ValueError) as error:
        sys.exit(f"target Comet HTTP package failed: {error}")
    print(f"verified the target Comet HTTP boundary package {sys.argv[1]}")


if __name__ == "__main__":
    main()
