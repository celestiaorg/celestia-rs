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
    oracle.py write-receipt --package <name> --dir <capture> --observation <file>
              --app-build <build.json> --app-build-info <go version -m output>
              [--core-build <build.json>] [--source <repository path>]...
                                         bind a new capture to the target
    oracle.py check-package [--package <name>] <capture>
                                         a capture bound by write-receipt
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


RECEIPT = "receipt.json"
RECEIPT_ORACLE = ("celestia_app", "celestia_app_commit", "celestia_core", "celestia_core_commit",
                  "cosmos_sdk", "app_version", "api_identity", "go_toolchain", "label")
# Inputs copied into a package next to its artifacts, by fixed name.
RECEIPT_INPUTS = {"observation": "mainnet-observation.json", "app_build": "app-build.json",
                  "app_build_info": "app-build-info.txt", "core_build": "core-build.json"}


def _sha256(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def _package_files(directory):
    """Regular files below `directory`, without following or accepting a symlink."""
    files = set()
    for path in sorted(Path(directory).rglob("*")):
        name = path.relative_to(directory).as_posix()
        if path.is_symlink():
            raise ValueError(f"symlinked package path: {name}")
        if path.is_file():
            files.add(name)
        elif not path.is_dir():
            raise ValueError(f"non-regular package path: {name}")
    return files


def _check_target_build(app_build, app_build_info, core_build, oracle):
    """The standalone ledger celestia-appd of `oracle`, its toolchain and its embedded core."""
    if app_build["module"] != oracle["build_stamp"] or app_build["source_commit"] != oracle["celestia_app_commit"]:
        raise ValueError(f"celestia-appd was not built from {oracle['build_stamp']} ({oracle['celestia_app_commit']})")
    if app_build["build_tags"] != ["ledger"]:
        raise ValueError("celestia-appd must use the release recipe's ledger build tag")
    if not str(app_build.get("compiler", "")).startswith(f"go version {oracle['go_toolchain']} "):
        raise ValueError(f"celestia-appd was not built with the target toolchain {oracle['go_toolchain']}")
    lines = app_build_info.splitlines()
    if not lines or not lines[0].endswith(f": {oracle['go_toolchain']}"):
        raise ValueError(f"build info does not name the target toolchain {oracle['go_toolchain']}")
    if f"\tpath\t{oracle['app_module']}/cmd/celestia-appd" not in lines:
        raise ValueError(f"build info is not the standalone {oracle['app_module']} celestia-appd")
    if not any(line.startswith(f"\t=>\tgithub.com/celestiaorg/celestia-core\t{oracle['celestia_core']}\t")
               for line in lines):
        raise ValueError(f"celestia-appd does not embed celestia-core {oracle['celestia_core']}")
    if core_build is not None and (core_build["module"] != oracle["core_stamp"]
                                   or core_build["source_commit"] != oracle["celestia_core_commit"]):
        raise ValueError(f"cometbft receipt is not {oracle['core_stamp']} ({oracle['celestia_core_commit']})")


def _check_window(observation, captured_at):
    observed = datetime.fromisoformat(observation["observed_at"])
    captured = datetime.fromisoformat(captured_at)
    if captured.utcoffset() is None:
        raise ValueError("capture time needs a timezone")
    if not timedelta(0) <= captured - observed <= OBSERVATION_AGE:
        raise ValueError("capture must follow its mainnet observation within 24 hours")


def write_receipt(directory, package, oracle, *, observation, app_build, app_build_info,
                  core_build=None, sources=(), captured_at=None, root=ROOT):
    """Bind a new capture in `directory` to `oracle`: copy its inputs and sources, hash everything.

    The capture artifacts must already be in `directory`. The receipt lists each
    file once; `check_package` refuses any other file.
    """
    directory = Path(directory)
    if (directory / RECEIPT).exists():
        raise ValueError("package already has a receipt")
    captured_at = captured_at or datetime.now(timezone.utc).isoformat()
    observed = json.loads(Path(observation).read_text())
    check_observation(observed, oracle, max_age=None)
    _check_window(observed, captured_at)
    app = json.loads(Path(app_build).read_text())
    core = json.loads(Path(core_build).read_text()) if core_build else None
    _check_target_build(app, Path(app_build_info).read_text(), core, oracle)
    artifacts = {name: _sha256(directory / name) for name in sorted(_package_files(directory))}
    if not artifacts:
        raise ValueError("package has no capture artifacts")
    inputs = {"observation": observation, "app_build": app_build, "app_build_info": app_build_info}
    if core_build:
        inputs["core_build"] = core_build
    bound = {}
    for key, path in inputs.items():
        name = RECEIPT_INPUTS[key]
        if name in artifacts:
            raise ValueError(f"capture artifact collides with receipt input {name}")
        (directory / name).write_bytes(Path(path).read_bytes())
        bound[key] = {"path": name, "sha256": _sha256(directory / name)}
    copied = {}
    for name in sorted(set(sources)):
        source = Path(root) / name
        if Path(name).is_absolute() or ".." in Path(name).parts or not source.is_file():
            raise ValueError(f"unsafe or missing capture source: {name}")
        copy = directory / "sources" / name
        copy.parent.mkdir(parents=True, exist_ok=True)
        copy.write_bytes(source.read_bytes())
        copied[name] = _sha256(copy)
    receipt = {"schema_version": 1, "package": package, "captured_at": captured_at,
               "oracle": {key: oracle[key] for key in RECEIPT_ORACLE},
               "inputs": bound, "artifacts": artifacts, "sources": copied}
    (directory / RECEIPT).write_text(json.dumps(receipt, indent=2, sort_keys=True) + "\n")
    return receipt


def check_package(directory, oracle, package=None):
    """A package written by `write_receipt` for `oracle`. Returns its receipt.

    It checks the target identity, the observation window and every hash, and
    refuses a missing or extra file. It does not check the package semantics;
    each package verifier does that next.
    """
    directory = Path(directory)
    receipt = json.loads((directory / RECEIPT).read_text())
    if set(receipt) != {"schema_version", "package", "captured_at", "oracle", "inputs", "artifacts", "sources"} \
            or receipt["schema_version"] != 1:
        raise ValueError("unknown package receipt schema")
    if package is not None and receipt["package"] != package:
        raise ValueError(f"receipt is for package {receipt['package']}, not {package}")
    if receipt["oracle"] != {key: oracle[key] for key in RECEIPT_ORACLE}:
        raise ValueError(f"receipt oracle is not the target {oracle['celestia_app']}")
    inputs = receipt["inputs"]
    if not {"observation", "app_build", "app_build_info"} <= set(inputs) <= set(RECEIPT_INPUTS):
        raise ValueError("package receipt inputs differ")
    expected = {RECEIPT} | set(receipt["artifacts"]) | {f"sources/{name}" for name in receipt["sources"]}
    for key, row in inputs.items():
        if row["path"] != RECEIPT_INPUTS[key]:
            raise ValueError(f"receipt input {key} is not {RECEIPT_INPUTS[key]}")
        expected.add(row["path"])
    files = _package_files(directory)
    if files != expected:
        raise ValueError(f"package inventory differs; missing={sorted(expected - files)}, extra={sorted(files - expected)}")
    for name, digest in [(row["path"], row["sha256"]) for row in inputs.values()] + list(receipt["artifacts"].items()):
        if _sha256(directory / name) != digest:
            raise ValueError(f"package file hash differs: {name}")
    for name, digest in receipt["sources"].items():
        if _sha256(directory / "sources" / name) != digest:
            raise ValueError(f"capture source copy differs: {name}")
    observed = json.loads((directory / inputs["observation"]["path"]).read_text())
    check_observation(observed, oracle, max_age=None)
    _check_window(observed, receipt["captured_at"])
    core = inputs.get("core_build")
    _check_target_build(json.loads((directory / inputs["app_build"]["path"]).read_text()),
                        (directory / inputs["app_build_info"]["path"]).read_text(),
                        json.loads((directory / core["path"]).read_text()) if core else None, oracle)
    return receipt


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
    write = commands.add_parser("write-receipt")
    write.add_argument("--package", required=True)
    write.add_argument("--dir", required=True, type=Path)
    write.add_argument("--observation", required=True, type=Path)
    write.add_argument("--app-build", required=True, type=Path)
    write.add_argument("--app-build-info", required=True, type=Path)
    write.add_argument("--core-build", type=Path)
    write.add_argument("--source", action="append", default=[])
    package = commands.add_parser("check-package")
    package.add_argument("--package")
    package.add_argument("dir", type=Path)
    args = parser.parse_args()
    try:
        oracle = target()
        if args.command == "shell":
            sys.stdout.write(shell(oracle))
        elif args.command == "check-observation":
            check_observation(json.loads(args.observation.read_text()), oracle)
        elif args.command == "check-capture":
            check_capture(args.observation, args.app_build, args.core_build, oracle)
        elif args.command == "write-receipt":
            write_receipt(args.dir, args.package, oracle, observation=args.observation,
                          app_build=args.app_build, app_build_info=args.app_build_info,
                          core_build=args.core_build, sources=args.source)
        elif args.command == "check-package":
            check_package(args.dir, oracle, package=args.package)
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
