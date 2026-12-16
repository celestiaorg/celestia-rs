#!/usr/bin/env python3
"""Check a proxy/TLS/framing package that record.sh wrote for the target oracle.

usage: verify_target.py <package dir>
       verify_target.py --programs   (print the reviewed program directory)

It checks the target identity, the observation window and every hash
(oracle.py check-package), then the frozen campaign inventory, the TLS
configuration outcomes (half pairs stay plaintext, bad pairs fail closed),
the HTTP/2 negotiation and both local node identities. The retained capture
is checked by v10.5.0/verify.py.
"""
import hashlib
import importlib.util
import json
from pathlib import Path
import sys

HERE = Path(__file__).resolve().parent
PACKAGE = "proxy-tls-framing"
TLS_CONFIG = {
    "config-cert-only-plaintext": "plain",
    "config-key-only-plaintext": "plain",
    "config-relative-path-tls": "tls",
    "config-absolute-path-tls": "tls",
    "config-missing-pair-no-plaintext-fallback": "unavailable",
    "config-mismatched-pair-no-plaintext-fallback": "unavailable",
}
# The reviewed capture programs name no release and run unchanged on the target.
REVIEWED = "conformance/mainnet-rpc/proxy-tls-framing/v10.5.0"
PROGRAMS = ("capture-source.py", "config-probe-source.py", "observe-local-source.py", "aggregate-source.py")
NODES = {"cert_only": ("cert-only", "http://127.0.0.1:6340"), "relative": ("relative", "https://localhost:6350")}


def oracle_module():
    spec = importlib.util.spec_from_file_location("proxy_tls_oracle", HERE.parent / "oracle.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def check_identity(identity, name, target):
    node_name, endpoint = NODES[name]
    status, abci = identity["responses"]["status"], identity["responses"]["abci_info"]
    for raw in (status, abci):
        if hashlib.sha256(raw["body"].encode()).hexdigest() != raw["sha256"]:
            raise ValueError(f"{name} identity: raw response hash differs")
    node = json.loads(status["body"])["result"]
    info = json.loads(abci["body"])["result"]["response"]
    app = str(target["app_version"])
    if identity["endpoint"] != endpoint or identity["network"] != f"rs-proxy-{node_name}-1" \
            or node["node_info"]["network"] != identity["network"]:
        raise ValueError(f"{name} identity: endpoint or network differs")
    if (identity["app_version"], identity["abci_app_version"], identity["protocol_app"]) != (target["api_identity"], app, app) \
            or (info["version"], str(info["app_version"])) != (target["api_identity"], app):
        raise ValueError(f"{name} identity is not {target['celestia_app']}")


def verify_target(directory):
    directory = Path(directory)
    oracle = oracle_module()
    target = oracle.target()
    oracle.check_package(directory, target, package=PACKAGE)
    receipt = json.loads((directory / oracle.RECEIPT).read_text())
    for program in PROGRAMS:
        path = f"{REVIEWED}/{program}"
        if receipt["sources"].get(path) != hashlib.sha256((HERE.parent.parent.parent / path).read_bytes()).hexdigest():
            raise ValueError(f"the receipt does not bind the reviewed capture program {program}")
    capture = json.loads((directory / "proxy-tls-framing.json").read_text())
    campaign = json.loads((HERE.parent.parent.parent / REVIEWED / "campaign.json").read_text())
    expected = [name for names in campaign["categories"].values() for name in names]
    if [case["name"] for case in capture["cases"]] != expected:
        raise ValueError("case inventory differs from the frozen campaign")
    cases = {case["name"]: case for case in capture["cases"]}
    for name, transport in TLS_CONFIG.items():
        case = cases[name]
        if case["expected_transport"] != transport:
            raise ValueError(f"{name}: TLS configuration did not {'fail closed' if transport == 'unavailable' else 'match'}")
        if transport == "unavailable" and not case.get("tls_start_error"):
            raise ValueError(f"{name}: the oracle TLS startup failure was not recorded (fail closed)")
    http2 = cases["tls-health-http2"]["response"]
    if http2.get("http_version") != "HTTP/2" or http2.get("status") != 200:
        raise ValueError("TLS health was not served over HTTP/2")
    for name in NODES:
        check_identity(json.loads((directory / f"{name}-identity.json").read_text()), name, target)


def main():
    if sys.argv[1:] == ["--programs"]:
        print(REVIEWED)
        return
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    try:
        verify_target(sys.argv[1])
    except (KeyError, OSError, ValueError) as error:
        sys.exit(f"target proxy/TLS/framing package failed: {error}")
    print(f"verified the target proxy/TLS/framing package {sys.argv[1]}")


if __name__ == "__main__":
    main()
