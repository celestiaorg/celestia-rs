#!/usr/bin/env python3
"""Check a streaming-reflection package that record.sh wrote for the target oracle.

usage: verify.py --target <package dir>

It checks the receipt (oracle.py check-package: target identity, observation
window, every hash and source), then the three transcripts:

- app.json (Cosmos SDK listener, v1alpha only) and core.json (core listener,
  v1 and v1alpha): every descriptor hashes to its digest, every linked
  candidate file was fetched over streaming reflection, every listed SDK service
  and both core reflection services are defined by a fetched descriptor, no session failed because a listener was unavailable, and core
  excluded the extension lookups that crash Go;
- app-limits.json: the 64/128-byte SDK limits of app-limits.toml were hit.

The retained v10.5.0 evidence is checked by the grpc-reflection crate tests.
"""
import gzip
import hashlib
import importlib.util
import json
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[2]
PACKAGE = "grpc-reflection"
V1 = "grpc.reflection.v1.ServerReflection"
V1ALPHA = "grpc.reflection.v1alpha.ServerReflection"
UNAVAILABLE = 14
RESOURCE_EXHAUSTED = 8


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


def transcript(directory, name):
    return json.loads(gzip.decompress((directory / f"{name}.json.gz").read_bytes()))


def check_sessions(name, capture):
    if not capture["sessions"]:
        raise ValueError(f"{name}: no reflection sessions were recorded")
    for session in capture["sessions"]:
        if session["code"] == UNAVAILABLE or any(e.get("code") == UNAVAILABLE for e in session["exchanges"] or []):
            raise ValueError(f"{name}: a listener was unavailable ({session['message']})")


def check_registry(name, capture, reflection):
    check_sessions(name, capture)
    files, digests = capture["files"], capture["descriptor_sha256"]
    if not files or set(files) != set(digests):
        raise ValueError(f"{name}: descriptor set and digests differ")
    for file, raw in files.items():
        if hashlib.sha256(bytes.fromhex(raw)).hexdigest() != digests[file]:
            raise ValueError(f"{name}: descriptor {file} does not hash to its digest")
    if not set(capture.get("candidate_files") or []) <= set(files):
        raise ValueError(f"{name}: a linked candidate file was not fetched")
    services = capture["services"]
    if [s for s in services if s.startswith("grpc.reflection.")] != reflection:
        raise ValueError(f"{name}: reflection services are not {reflection}")
    # Each listed service is defined by a fetched descriptor.
    defined = set()
    for raw in files.values():
        fields = proto_fields(bytes.fromhex(raw))
        package = b"".join(value for number, value in fields if number == 2).decode()
        for number, value in fields:
            if number == 6:
                service = b"".join(v for n, v in proto_fields(value) if n == 1).decode()
                defined.add(f"{package}.{service}" if package else service)
    # The core listener also advertises the gogo-registered BlockAPI,
    # BroadcastAPI and BlobstreamAPI, whose descriptors Go does not serve.
    missing = sorted(set(reflection if name == "core" else services) - defined)
    if missing:
        raise ValueError(f"{name}: service {missing[0]} is not defined by a fetched descriptor")


def varint(raw, offset):
    value = shift = 0
    while True:
        byte = raw[offset]
        offset += 1
        value |= (byte & 0x7F) << shift
        shift += 7
        if byte < 0x80:
            return value, offset


def proto_fields(raw):
    """(field number, value) of each varint or length-delimited field."""
    fields, offset = [], 0
    while offset < len(raw):
        tag, offset = varint(raw, offset)
        if tag & 7 == 0:
            value, offset = varint(raw, offset)
        elif tag & 7 == 2:
            size, offset = varint(raw, offset)
            value, offset = raw[offset:offset + size], offset + size
        else:
            raise ValueError(f"unexpected protobuf wire type {tag & 7}")
        fields.append((tag >> 3, value))
    return fields


def verify_target(directory):
    directory = Path(directory)
    oracle = load_module("grpc_reflection_oracle", ROOT / "conformance/mainnet-rpc/oracle.py")
    oracle.check_package(directory, oracle.target(), package=PACKAGE)
    app, core, limits = (transcript(directory, name) for name in ("app", "core", "app-limits"))
    check_registry("app", app, [V1ALPHA])
    check_registry("core", core, [V1, V1ALPHA])
    if not app["candidate_files"]:
        raise ValueError("app: the SDK listener listed no linked candidate files")
    if not core["excluded_extension_lookups"]:
        raise ValueError("core: the extension lookups that crash Go were not excluded")
    check_sessions("app-limits", limits)
    config = (directory / "app-limits.toml").read_text()
    if 'max-recv-msg-size = "64"' not in config or 'max-send-msg-size = "128"' not in config:
        raise ValueError("app-limits.toml does not set the 64/128-byte limits")
    if not any(s["code"] == RESOURCE_EXHAUSTED and s["message"].endswith(" vs. 128)") for s in limits["sessions"]):
        raise ValueError("app-limits: no session hit the 128-byte send limit")


def main():
    if len(sys.argv) != 3 or sys.argv[1] != "--target":
        sys.exit(__doc__)
    try:
        verify_target(sys.argv[2])
    except (KeyError, OSError, ValueError) as error:
        sys.exit(f"target grpc-reflection package failed: {error}")
    print(f"verified the target grpc-reflection package {sys.argv[2]}")


if __name__ == "__main__":
    main()
