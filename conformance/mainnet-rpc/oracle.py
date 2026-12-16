#!/usr/bin/env python3
"""The one target oracle of the current-release RPC suite.

`policy.json` `oracle` is the release that new captures use (ADR 0012:
celestia-app v11.0.0, celestia-core v0.42.8). `historical_oracles` keeps the
identities that retained evidence was captured against. Capture scripts read
the target from here; they do not repeat a version literal.

Commands (no network access):

    oracle.py shell                      export lines for capture scripts
    oracle.py check-observation <file>   fresh observe-mainnet.py output
    oracle.py check-builds <dir>         build-bins.sh receipts in DEVNET_BIN
    oracle.py check-app-build <binary>   one celestia-appd and its .build.json
    oracle.py check-capture <observation> <app build.json> <core build.json>
                                         receipts copied into a new capture
"""
from __future__ import annotations

import argparse
from datetime import datetime, timedelta, timezone
import hashlib
import json
from pathlib import Path
import re
import sys

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
POLICY = HERE / "policy.json"
IDENTITY = ("celestia_app", "celestia_app_commit", "celestia_core", "celestia_core_commit",
            "cosmos_sdk", "cosmos_sdk_commit", "app_version", "api_identity", "go_toolchain")
EXPECTATIONS = {"go-capture", "known-mismatch", "identity"}
TRANSPORTS = {"comet-uri", "comet-jsonrpc", "comet-websocket", "core-grpc", "cosmos-grpc", "rest"}
OBSERVATION_AGE = timedelta(hours=24)


# Exact capture sources of the retained v10.5.0 evidence, kept at their
# repository-relative paths after the active tooling moved to the target.
HISTORICAL_SOURCES = HERE / "v10.5.0" / "sources"


def historical_source(root, name):
    """The source file a retained v10.5.0 receipt bound under `name`.

    The active file at `name` may have been retargeted since the capture.
    The retained copy keeps the original bytes, so the original receipt hash
    still verifies. Files never retargeted resolve to their active path.
    """
    root = Path(root)
    frozen = root / HISTORICAL_SOURCES.relative_to(ROOT) / name
    if name == "conformance/devnet/build-bins.sh":
        frozen = root / HISTORICAL_SOURCES.relative_to(ROOT) / "build-bins.sh"
    return frozen if frozen.is_file() else root / name


def load_policy(policy=None):
    return policy if policy is not None else json.loads(POLICY.read_text())


def _complete(identity):
    for key in IDENTITY:
        if key not in identity:
            raise ValueError(f"oracle identity lacks {key}")
    for key in ("celestia_app_commit", "celestia_core_commit", "cosmos_sdk_commit"):
        if not re.fullmatch(r"[0-9a-f]{40}", identity[key]):
            raise ValueError(f"invalid oracle commit: {key}")
    if not re.fullmatch(r"go1\.[0-9]+\.[0-9]+", identity["go_toolchain"]):
        raise ValueError("oracle identity needs the exact Go toolchain of its build")
    version = identity["celestia_app"]
    match = re.fullmatch(r"v([0-9]+)\.[0-9]+\.[0-9]+", version)
    if not match or identity["api_identity"] != version[1:] or identity["app_version"] != int(match[1]):
        raise ValueError(f"inconsistent oracle identity: {version}")
    result = dict(identity)
    result["app_module"] = f"github.com/celestiaorg/celestia-app/v{match[1]}"
    result["build_stamp"] = f"{result['app_module']}@{version}"
    result["core_stamp"] = f"github.com/celestiaorg/celestia-core@{identity['celestia_core']}"
    # Fixture directory prefix, as in the retained `v105-*` scenarios.
    result["label"] = "v" + "".join(version[1:].split(".")[:2])
    return result


def target(policy=None):
    """The release new captures must use."""
    return _complete(load_policy(policy)["oracle"])


def lookup(policy, celestia_app):
    """The target or a historical oracle, by its celestia-app release."""
    policy = load_policy(policy)
    if policy["oracle"]["celestia_app"] == celestia_app:
        return target(policy)
    historical = policy.get("historical_oracles", {})
    if celestia_app not in historical or historical[celestia_app]["celestia_app"] != celestia_app:
        raise ValueError(f"unknown oracle: {celestia_app}")
    return _complete(historical[celestia_app])


def is_target(policy, celestia_app):
    return load_policy(policy)["oracle"]["celestia_app"] == celestia_app


def target_deltas(policy=None, root=ROOT):
    """ADR-listed RPC-visible changes of the target, each bound to Rust source by path."""
    rows = load_policy(policy)["oracle"].get("target_deltas", [])
    if not rows or len({row["id"] for row in rows}) != len(rows):
        raise ValueError("target deltas must be listed once each")
    for row in rows:
        if set(row) != {"id", "adr", "expectation", "endpoints", "description", "rust_sources"}:
            raise ValueError(f"unknown target delta fields: {row.get('id')}")
        if row["expectation"] not in EXPECTATIONS or not row["description"]:
            raise ValueError(f"invalid target delta expectation: {row['id']}")
        if not (root / row["adr"]).is_file():
            raise ValueError(f"target delta ADR missing: {row['id']}")
        if not row["endpoints"] or any(e["transport"] not in TRANSPORTS or not e["endpoint"] for e in row["endpoints"]):
            raise ValueError(f"invalid target delta endpoint: {row['id']}")
        if not row["rust_sources"]:
            raise ValueError(f"target delta needs a Rust source anchor: {row['id']}")
        for anchor in row["rust_sources"]:
            path = (root / anchor["path"]).resolve()
            if not path.is_relative_to(root.resolve()) or not path.is_file():
                raise ValueError(f"target delta source missing: {anchor['path']}")
            if not re.search(anchor["pattern"], path.read_text()):
                raise ValueError(f"target delta source does not implement {row['id']}: {anchor['path']}")
    return rows


def check_observation(observation, oracle, now=None, max_age=OBSERVATION_AGE):
    """A raw observe-mainnet.py record of `oracle` on chain celestia."""
    if observation.get("chain_id") != "celestia":
        raise ValueError("observation is not of mainnet (chain ID celestia)")
    if observation.get("version") != oracle["api_identity"]:
        raise ValueError(f"observed version {observation.get('version')} is not the oracle {oracle['api_identity']}")
    for route in ("status", "abci_info"):
        response = observation["responses"][route]
        if hashlib.sha256(response["body"].encode()).hexdigest() != response["sha256"]:
            raise ValueError(f"raw {route} hash mismatch")
    status = json.loads(observation["responses"]["status"]["body"])["result"]
    info = json.loads(observation["responses"]["abci_info"]["body"])["result"]["response"]
    if status["node_info"]["network"] != "celestia" or info["version"] != observation["version"]:
        raise ValueError("raw responses disagree with the observation (celestia)")
    app = str(oracle["app_version"])
    if str(info["app_version"]) != app or str(status["node_info"]["protocol_version"]["app"]) != app:
        raise ValueError(f"observed app version is not {app}")
    if str(status["sync_info"]["latest_block_height"]) != str(info["last_block_height"]):
        raise ValueError("status and abci_info were not observed at the same height")
    if status["sync_info"].get("catching_up", False) is not False:
        raise ValueError("observed node is catching up")
    observed = datetime.fromisoformat(observation["observed_at"])
    if observed.utcoffset() is None:
        raise ValueError("observation time needs a timezone")
    if max_age is not None:
        now = now or datetime.now(timezone.utc)
        if not timedelta(0) <= now - observed <= max_age:
            raise ValueError("capture must follow its mainnet observation within 24 hours")


def check_app_build(binary, oracle):
    """One build-bins.sh celestia-appd and its `.build.json` receipt."""
    binary = Path(binary)
    receipt = json.loads(binary.with_name(binary.name + ".build.json").read_text())
    if receipt["module"] != oracle["build_stamp"] or receipt["source_commit"] != oracle["celestia_app_commit"]:
        raise ValueError(f"celestia-appd was not built from {oracle['build_stamp']} ({oracle['celestia_app_commit']})")
    if hashlib.sha256(binary.read_bytes()).hexdigest() != receipt["binary_sha256"]:
        raise ValueError("celestia-appd binary SHA-256 differs from its receipt")
    if receipt["build_tags"] != ["ledger"]:
        raise ValueError("celestia-appd must use the release recipe's ledger build tag")


def check_capture(observation, app_build, core_build, oracle):
    """The observation and build receipts a recorder copied into a new capture.

    The package verifiers check the retained historical capture; this checks
    that a new capture was made against `oracle`. The 24-hour window was
    checked before the capture started.
    """
    check_observation(json.loads(Path(observation).read_text()), oracle, max_age=None)
    for name, path, module, commit in (
            ("celestia-appd", app_build, oracle["build_stamp"], oracle["celestia_app_commit"]),
            ("cometbft", core_build, oracle["core_stamp"], oracle["celestia_core_commit"])):
        receipt = json.loads(Path(path).read_text())
        if receipt["module"] != module or receipt["source_commit"] != commit:
            raise ValueError(f"{name} receipt is not {module} ({commit})")
        if name == "celestia-appd" and receipt["build_tags"] != ["ledger"]:
            raise ValueError("celestia-appd must use the release recipe's ledger build tag")


def check_builds(bin_dir, oracle):
    """build-bins.sh receipts of celestia-appd and cometbft for `oracle`."""
    bin_dir = Path(bin_dir)
    for name, module, commit in (("celestia-appd", oracle["build_stamp"], oracle["celestia_app_commit"]),
                                 ("cometbft", oracle["core_stamp"], oracle["celestia_core_commit"])):
        receipt = json.loads((bin_dir / f"{name}.build.json").read_text())
        if receipt["module"] != module or receipt["source_commit"] != commit:
            raise ValueError(f"{name} was not built from {module} ({commit})")
        if hashlib.sha256((bin_dir / name).read_bytes()).hexdigest() != receipt["binary_sha256"]:
            raise ValueError(f"{name} binary SHA-256 differs from its receipt")
        if name == "celestia-appd" and receipt["build_tags"] != ["ledger"]:
            raise ValueError("celestia-appd must use the release recipe's ledger build tag")


def shell(oracle):
    values = {
        "APP_VERSION": oracle["celestia_app"],
        "CORE_VERSION": oracle["celestia_core"],
        # conformance/devnet/devnet.sh and populated-closure.sh
        "DEVNET_APP_VERSION": oracle["celestia_app"],
        "DEVNET_CORE_VERSION": oracle["celestia_core"],
        "ORACLE_APP_COMMIT": oracle["celestia_app_commit"],
        "ORACLE_CORE_COMMIT": oracle["celestia_core_commit"],
        "ORACLE_SDK": oracle["cosmos_sdk"],
        "ORACLE_APP_STAMP": oracle["build_stamp"],
        "ORACLE_CORE_STAMP": oracle["core_stamp"],
        "ORACLE_API_IDENTITY": oracle["api_identity"],
        "ORACLE_APP_VERSION_NUMBER": str(oracle["app_version"]),
        "ORACLE_GO_TOOLCHAIN": oracle["go_toolchain"],
        "ORACLE_LABEL": oracle["label"],
    }
    return "".join(f"export {key}={value}\n" for key, value in values.items())


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("shell")
    observe = commands.add_parser("check-observation")
    observe.add_argument("observation", type=Path)
    builds = commands.add_parser("check-builds")
    builds.add_argument("bin_dir", type=Path)
    app_build = commands.add_parser("check-app-build")
    app_build.add_argument("binary", type=Path)
    capture = commands.add_parser("check-capture")
    capture.add_argument("observation", type=Path)
    capture.add_argument("app_build", type=Path)
    capture.add_argument("core_build", type=Path)
    args = parser.parse_args()
    try:
        oracle = target()
        if args.command == "shell":
            sys.stdout.write(shell(oracle))
        elif args.command == "check-observation":
            check_observation(json.loads(args.observation.read_text()), oracle)
        elif args.command == "check-capture":
            check_capture(args.observation, args.app_build, args.core_build, oracle)
        elif args.command == "check-builds":
            check_builds(args.bin_dir, oracle)
        else:
            check_app_build(args.binary, oracle)
    except (KeyError, OSError, ValueError) as error:
        print(f"oracle check failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
