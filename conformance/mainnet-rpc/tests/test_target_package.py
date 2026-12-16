"""A regenerated package is checked against the target oracle, not a historical package.

`oracle.py write-receipt` binds a new capture directory to the target identity
(module, commits, ledger tag, Go toolchain), its mainnet observation, its
artifacts and copies of its capture sources. `oracle.py check-package` refuses
any other release, a changed or extra file and a stale observation.
"""
from datetime import datetime, timedelta, timezone
import hashlib
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parents[1]
ROOT = HERE.parents[1]
sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_oracle_target import V10_5, observation  # noqa: E402

SPEC = importlib.util.spec_from_file_location("rpc_oracle_package_test", HERE / "oracle.py")
oracle = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(oracle)

SOURCE = "conformance/mainnet-rpc/rest-boundaries/capture.py"


def app_receipt(target, module=None, commit=None, tags=("ledger",), compiler=None):
    return {"module": module or target["build_stamp"], "source_commit": commit or target["celestia_app_commit"],
            "build_tags": list(tags), "binary_sha256": "ab" * 32,
            "compiler": compiler or f"go version {target['go_toolchain']} linux/amd64"}


def build_info(target, core=None):
    module = target["app_module"]
    return (f"celestia-appd: {target['go_toolchain']}\n\tpath\t{module}/cmd/celestia-appd\n"
            f"\tmod\t{module}\t(devel)\t\n\tdep\tgithub.com/cometbft/cometbft\tv0.38.17\n"
            f"\t=>\tgithub.com/celestiaorg/celestia-core\t{core or target['celestia_core']}\th1:x=\n")


class Package(unittest.TestCase):
    def setUp(self):
        self.target = oracle.target()
        self.directory = tempfile.TemporaryDirectory()
        self.inputs = Path(self.directory.name) / "inputs"
        self.out = Path(self.directory.name) / "package"
        self.inputs.mkdir()
        self.out.mkdir()
        self.started = datetime.now(timezone.utc) - timedelta(hours=1)
        self.write_inputs()
        (self.out / "capture.json").write_text('{"cases": []}\n')

    def tearDown(self):
        self.directory.cleanup()

    def write_inputs(self, **app):
        (self.inputs / "obs.json").write_text(json.dumps(observation(observed_at=self.started.isoformat())))
        (self.inputs / "app.json").write_text(json.dumps(app_receipt(self.target, **app)))
        (self.inputs / "info.txt").write_text(build_info(self.target))

    def receipt(self, captured_at=None):
        return oracle.write_receipt(
            self.out, "rest-heights", self.target, observation=self.inputs / "obs.json",
            app_build=self.inputs / "app.json", app_build_info=self.inputs / "info.txt",
            sources=[SOURCE], captured_at=captured_at or (self.started + timedelta(minutes=5)).isoformat())

    def check(self):
        return oracle.check_package(self.out, self.target, package="rest-heights")

    def test_target_package_passes(self):
        self.receipt()
        receipt = self.check()
        self.assertEqual(receipt["oracle"]["celestia_app"], "v11.0.0")
        self.assertEqual(receipt["oracle"]["label"], "v110")
        self.assertEqual(set(receipt["artifacts"]), {"capture.json"})
        copy = self.out / "sources" / SOURCE
        self.assertEqual(copy.read_bytes(), (ROOT / SOURCE).read_bytes())

    def test_historical_build_is_refused(self):
        self.write_inputs(module="github.com/celestiaorg/celestia-app/v10@v10.5.0",
                          commit=V10_5["celestia_app_commit"])
        with self.assertRaisesRegex(ValueError, "celestia-appd"):
            self.receipt()

    def test_ledger_tag_and_toolchain_are_required(self):
        self.write_inputs(tags=())
        with self.assertRaisesRegex(ValueError, "ledger"):
            self.receipt()
        self.write_inputs(compiler="go version go1.26.9 linux/amd64")
        with self.assertRaisesRegex(ValueError, "toolchain"):
            self.receipt()

    def test_embedded_core_must_be_the_target_core(self):
        (self.inputs / "info.txt").write_text(build_info(self.target, core="v0.42.3"))
        with self.assertRaisesRegex(ValueError, "celestia-core"):
            self.receipt()

    def test_historical_observation_is_refused(self):
        (self.inputs / "obs.json").write_text(json.dumps(observation(version="10.5.0", app_version="10")))
        with self.assertRaisesRegex(ValueError, "version"):
            self.receipt()

    def test_capture_must_follow_observation_within_24_hours(self):
        with self.assertRaisesRegex(ValueError, "24 hours"):
            self.receipt(captured_at=(self.started + timedelta(hours=25)).isoformat())
        with self.assertRaisesRegex(ValueError, "24 hours"):
            self.receipt(captured_at=(self.started - timedelta(minutes=1)).isoformat())

    def test_changed_artifact_is_refused(self):
        self.receipt()
        (self.out / "capture.json").write_text('{"cases": [1]}\n')
        with self.assertRaisesRegex(ValueError, "capture.json"):
            self.check()

    def test_extra_or_missing_file_is_refused(self):
        self.receipt()
        (self.out / "unreviewed.txt").write_text("extra")
        with self.assertRaisesRegex(ValueError, "inventory"):
            self.check()
        (self.out / "unreviewed.txt").unlink()
        (self.out / "capture.json").unlink()
        with self.assertRaisesRegex(ValueError, "inventory"):
            self.check()

    def test_changed_source_copy_is_refused(self):
        self.receipt()
        (self.out / "sources" / SOURCE).write_text("# changed\n")
        with self.assertRaisesRegex(ValueError, "source"):
            self.check()

    def test_relabelled_receipt_is_refused(self):
        self.receipt()
        path = self.out / "receipt.json"
        receipt = json.loads(path.read_text())
        receipt["oracle"]["celestia_app_commit"] = V10_5["celestia_app_commit"]
        path.write_text(json.dumps(receipt))
        with self.assertRaisesRegex(ValueError, "oracle"):
            self.check()

    def test_wrong_package_is_refused(self):
        self.receipt()
        with self.assertRaisesRegex(ValueError, "package"):
            oracle.check_package(self.out, self.target, package="rest-post")

    def test_command_line(self):
        command = [sys.executable, str(HERE / "oracle.py")]
        subprocess.run(command + ["write-receipt", "--package", "rest-heights", "--dir", str(self.out),
                                  "--observation", str(self.inputs / "obs.json"),
                                  "--app-build", str(self.inputs / "app.json"),
                                  "--app-build-info", str(self.inputs / "info.txt"),
                                  "--source", SOURCE], check=True)
        subprocess.run(command + ["check-package", "--package", "rest-heights", str(self.out)], check=True)
        (self.out / "capture.json").write_text("changed")
        result = subprocess.run(command + ["check-package", str(self.out)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn("capture.json", result.stderr)


if __name__ == "__main__":
    unittest.main()
