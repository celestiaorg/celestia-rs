#!/usr/bin/env python3
"""Verify the REST height-boundary evidence.

Without arguments it checks the frozen v10.5.0 package and its local
provenance files. `--target <dir>` checks a package that `record.sh` wrote
for the target oracle (oracle.py): the target identity and every hash
(oracle.py check-package), then the same case inventory as the frozen
package, the bound capture source and the target state.
"""

import argparse
import hashlib
import importlib.util
import json
import pathlib
import sys


HERE = pathlib.Path(__file__).parent / "v10.5.0"
PACKAGE = "rest-heights"
CAPTURE_SOURCE = "conformance/mainnet-rpc/rest-boundaries/capture.py"


def digest(name: str) -> str:
    return hashlib.sha256((HERE / name).read_bytes()).hexdigest()


def oracle_module():
    spec = importlib.util.spec_from_file_location("rest_heights_oracle", pathlib.Path(__file__).parents[1] / "oracle.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def inventory(capture) -> list:
    """The request inventory of a capture: case name, path and height headers, in order."""
    return [(case["name"], case["path"], case["heights"]) for case in capture["cases"]]


def verify_target(directory: pathlib.Path) -> None:
    directory = pathlib.Path(directory)
    oracle = oracle_module()
    target = oracle.target()
    receipt = oracle.check_package(directory, target, package=PACKAGE)
    capture = json.loads((directory / "rest-heights.json").read_text())
    frozen = json.loads((HERE / "rest-heights.json").read_text())
    if inventory(capture) != inventory(frozen):
        raise ValueError("REST height case inventory differs from the reviewed 42 cases")
    if capture["source_sha256"] != receipt["sources"].get(CAPTURE_SOURCE):
        raise ValueError("capture was not made by the bound capture source")
    state = json.loads((directory / "go-state.json").read_text())
    if state["version"] != target["api_identity"] or str(state["app_version"]) != str(target["app_version"]):
        raise ValueError(f"captured state is not {target['celestia_app']}")
    height = str(state["height"])
    for case in capture["cases"]:
        if not isinstance(case["status"], int) or not 100 <= case["status"] < 600 or not case["body"] \
                or not isinstance(case["headers"], list):
            raise ValueError(f"{case['name']}: no HTTP answer was recorded")
        try:
            json.loads(case["body"])
        except ValueError:
            if case["status"] == 200:
                raise ValueError(f"{case['name']}: a successful answer is not JSON") from None
        # gRPC code 14 is the gateway failing to reach its own app, not an answer.
        if case["status"] == 503 or '"code":14,' in case["body"].replace(" ", ""):
            raise ValueError(f"{case['name']}: the oracle gRPC server was unavailable")
        # A request without a height header is answered at the latest height.
        if case["status"] == 200 and not case["heights"]:
            values = [value for name, value in case["headers"] if name.lower() == "grpc-metadata-x-cosmos-block-height"]
            if values != [height]:
                raise ValueError(f"{case['name']}: answered at another height than the captured state")


def verify_historical() -> None:
    provenance = json.loads((HERE / "provenance.json").read_text())
    evidence = provenance["evidence"]
    expected = {
        "rest-heights.json": evidence["capture_sha256"],
        "capture-source.py": evidence["capture_source_sha256"],
        "go-state.json": evidence["go_state_sha256"],
        "mainnet-observation.json": evidence["mainnet_observation_sha256"],
        "oracle-build.json": provenance["oracle"]["build_recipe_sha256"],
    }
    mismatches = [name for name, wanted in expected.items() if digest(name) != wanted]
    if mismatches:
        raise SystemExit(f"provenance hash mismatch: {', '.join(mismatches)}")
    capture = json.loads((HERE / "rest-heights.json").read_text())
    if len(capture["cases"]) != 42:
        raise SystemExit("expected 42 REST cases")
    build = json.loads((HERE / "oracle-build.json").read_text())
    for key in ("binary_sha256", "compiler", "module", "source_commit"):
        if build[key] != provenance["oracle"][key]:
            raise SystemExit(f"oracle {key} does not match the build recipe")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", type=pathlib.Path, help="a package record.sh wrote for the target oracle")
    args = parser.parse_args()
    if args.target is None:
        verify_historical()
        return
    try:
        verify_target(args.target)
    except (KeyError, OSError, ValueError) as error:
        raise SystemExit(f"target REST height package failed: {error}")
    print(f"verified the target REST height package {args.target}")


if __name__ == "__main__":
    main()
