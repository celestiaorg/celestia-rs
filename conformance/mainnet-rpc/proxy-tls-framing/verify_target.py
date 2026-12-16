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
# Outcomes with no HTTP bytes: a refused TLS name and TLS sent to plaintext.
NO_RAW_RECORD = {"tls-certificate-name-mismatch", "tls-on-plaintext-port"}
FRAMING_RESPONSES = {"framing-transfer-length-keepalive": 2, "framing-conflicting-length-closes": 1,
                     "framing-invalid-chunk-closes": 1}
NODES = {"cert_only": ("cert-only", "http://127.0.0.1:6340"), "relative": ("relative", "https://localhost:6350")}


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
    return load_module("proxy_tls_oracle", HERE.parent / "oracle.py")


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


def check_answers(cases):
    """Every case holds a real answer: raw records that hash, and the reviewed outcomes."""
    retained = load_module("proxy_tls_retained_verify", HERE.parent.parent.parent / REVIEWED / "verify.py")
    for name, case in cases.items():
        if name not in NO_RAW_RECORD and not has_raw_record(case):
            raise ValueError(f"{name}: no raw answer was recorded")
        retained.verify_raw_records(case, name)
    h1, h2 = cases["tls-health-http1"]["response"], cases["tls-health-http2"]["response"]
    if (h1["http_version"], h2["http_version"]) != ("HTTP/1.1", "HTTP/2") or not \
            h1["status"] == h2["status"] == 200 or h1["body_text"] != h2["body_text"]:
        raise ValueError("TLS health was not served the same over HTTP/1.1 and HTTP/2")
    wss = cases["tls-wss-jsonrpc-clean-close"]
    if wss["handshake_response"]["status"] != 101 or wss["outcome"] != "clean-eof" or \
            json.loads(wss["response_frame"]["payload_text"]) != {"jsonrpc": "2.0", "id": 1, "result": {}} or \
            wss["close_response"]["code"] != 1000:
        raise ValueError("WSS health and clean close were not recorded")
    rest = cases["tls-node-rest-get-latest-block"]["response"]
    if rest["status"] != 200 or not json.loads(rest["body_text"])["block"]["header"]["height"]:
        raise ValueError("TLS node SDK query was not answered")
    internal, public = (cases[name]["response"]["body_text"] for name in ("proxy-root-internal-host", "proxy-root-public-host"))
    if internal != cases["proxy-forwarded-headers-inert"]["response"]["body_text"] or \
            public != cases["proxy-absolute-form-target"]["response"]["body_text"] or \
            "//backend.internal/" not in internal or "//rpc.provider.example/" not in public:
        raise ValueError("proxy Host and forwarded-header answers differ from the reviewed outcomes")
    if cases["plaintext-on-tls-port"]["response"]["body_text"] != "Client sent an HTTP request to an HTTPS server.\n":
        raise ValueError("plaintext-to-TLS diagnostic was not recorded")
    if cases["tls-certificate-name-mismatch"].get("outcome") != "certificate-name-mismatch":
        raise ValueError("certificate name mismatch was not rejected")
    for name, count in FRAMING_RESPONSES.items():
        if len(cases[name]["responses"]) != count:
            raise ValueError(f"{name}: keep-alive or close outcome differs ({count} responses expected)")


def has_raw_record(value):
    if isinstance(value, dict):
        return "raw_sha256" in value or any(has_raw_record(child) for child in value.values())
    if isinstance(value, list):
        return any(has_raw_record(child) for child in value)
    return False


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
    check_answers(cases)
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
