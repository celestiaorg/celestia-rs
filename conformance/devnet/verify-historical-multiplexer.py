#!/usr/bin/env python3
"""Check a historical-multiplexer.sh capture against the target oracle.

usage: verify-historical-multiplexer.py <capture dir>

The capture must come from the official release archive of the target
(conformance/mainnet-rpc/oracle.py) whose SHA-256 the release publishes, start
at the previous app version under that multiplexer, upgrade to the target and
hold a Go/Rust pair for each selected height on both sides of the upgrade.
The retained v10.5.0 capture is checked by persistence/verify_closure.py.
"""
from datetime import datetime, timedelta
import hashlib
import importlib.util
import json
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[2]
ASSET = "celestia-app_Linux_x86_64.tar.gz"


def oracle_module():
    spec = importlib.util.spec_from_file_location("historical_mux_oracle", ROOT / "conformance/mainnet-rpc/oracle.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def verify(directory):
    directory = Path(directory)
    module = oracle_module()
    target = module.target()
    after = target["app_version"]
    before = after - 1
    observation = json.loads((directory / "mainnet-observation.json").read_text())
    module.check_observation(observation, target, max_age=None)

    release = json.loads((directory / "release.json").read_text())
    if release["release"] != target["celestia_app"] or release["source_commit"] != target["celestia_app_commit"]:
        raise ValueError(f"release is not the target {target['celestia_app']}")
    captured = datetime.fromisoformat(release["captured_at"])
    if not timedelta(0) <= captured - datetime.fromisoformat(observation["observed_at"]) <= timedelta(hours=24):
        raise ValueError("capture must follow its mainnet observation within 24 hours")
    published = (directory / "release-checksums.txt").read_text().splitlines()
    if release["asset"] != ASSET or f"{release['archive_sha256']}  {ASSET}" not in published:
        raise ValueError("the release does not publish the archive's SHA-256")

    lines = (directory / "multiplexer-build-info.txt").read_text().splitlines()
    if not lines or f"\tmod\t{target['app_module']}\t{target['celestia_app']}\t" not in lines:
        raise ValueError(f"multiplexer is not the official {target['build_stamp']} release")
    if not any(line.startswith(f"\t=>\tgithub.com/celestiaorg/celestia-core\t{target['celestia_core']}\t")
               for line in lines):
        raise ValueError(f"multiplexer does not embed celestia-core {target['celestia_core']}")
    if release["compiler"] != lines[0].rsplit(" ", 1)[-1]:
        raise ValueError("release compiler differs from the multiplexer build info")
    embedded = f"github.com/celestiaorg/celestia-app/v{before}"
    if release["embedded_module"] != embedded or \
            f"\tpath\t{embedded}/cmd/celestia-appd" not in (directory / "embedded-build-info.txt").read_text().splitlines():
        raise ValueError(f"embedded binary is not {embedded}")
    binaries = (directory / "binary-sha256.txt").read_text().split()
    if len(binaries) != 4 or binaries[0] != release["binary_sha256"]:
        raise ValueError("multiplexer binary SHA-256 differs from the release receipt")

    selection = json.loads((directory / "selection.json").read_text())
    info = selection["info"]
    if info["version"] != target["api_identity"] or str(info["app_version"]) != str(after):
        raise ValueError(f"the chain did not reach the target {target['api_identity']}")
    versions = selection["versions"]
    tip, upgrade = selection["tip"], selection["upgrade_height"]
    if [height for height, _ in versions] != list(range(1, tip + 1)):
        raise ValueError("block app versions do not cover heights 1..tip")
    expected = [before if height <= upgrade else after for height in range(1, tip + 1)]
    if [version for _, version in versions] != expected or upgrade <= 2:
        raise ValueError(f"block app versions are not {before} then {after} from height {upgrade + 1}")
    if selection["heights"] != sorted({1, upgrade - 1, upgrade, upgrade + 1, tip - 1}):
        raise ValueError("selected heights differ from both sides of the upgrade")
    for height in selection["heights"]:
        for kind in ("comet", "api"):
            pair = directory / f"height-{height}-{kind}.json"
            if not pair.is_file():
                raise ValueError(f"missing Go/Rust pair {pair.name}")
            json.loads(pair.read_text())
    return selection


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    try:
        selection = verify(sys.argv[1])
    except (KeyError, OSError, ValueError) as error:
        sys.exit(f"historical multiplexer capture failed: {error}")
    print(f"verified the target multiplexer capture: upgrade at {selection['upgrade_height']}, "
          f"{len(selection['heights'])} paired heights")


if __name__ == "__main__":
    main()
