"""The live-tx-closure verifier checks a capture against the oracle its receipt names.

The retained v10.5.0 capture keeps verifying (its capture-time verify.py is
kept under conformance/mainnet-rpc/v10.5.0/sources). A capture of the target
oracle is checked against the target identity, and it fails closed until its
semantic digest has been reviewed.
"""
import base64
import hashlib
import json
from pathlib import Path
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[3]
SOURCE = ROOT / "conformance/mainnet-rpc/live-tx-closure"
OLD_DONT_WRITE_BYTECODE = sys.dont_write_bytecode
sys.path.insert(0, str(SOURCE))
try:
    sys.dont_write_bytecode = True
    import harness  # noqa: E402
    import test_verify as mutation  # noqa: E402
finally:
    sys.dont_write_bytecode = OLD_DONT_WRITE_BYTECODE
    sys.path.pop(0)
verify = mutation.verify


def load(path):
    return harness.strict_json(path.read_bytes())


def retarget(root, oracle, app_version=None):
    """Rewrite the synthetic v10.5.0 capture as a capture of `oracle`."""
    observation = load(root / "mainnet-observation.json")
    abci = json.loads(observation["responses"]["abci_info"]["body"])
    abci["result"]["response"]["version"] = oracle["api_identity"]
    abci["result"]["response"]["app_version"] = str(app_version or oracle["app_version"])
    body = json.dumps(abci, separators=(",", ":"))
    observation["responses"]["abci_info"] = {"body": body, "sha256": hashlib.sha256(body.encode()).hexdigest()}
    observation["version"] = oracle["api_identity"]
    observation["app_protocol"] = app_version or oracle["app_version"]
    mutation.dump(root / "mainnet-observation.json", observation)

    receipts = load(root / "build-receipts.json")
    go = receipts["go"]
    build_info = (f"celestia-appd: {oracle['go_toolchain']}\npath\t{oracle['app_module']}/cmd/celestia-appd\n"
                  f"mod\t{oracle['app_module']}\t(devel)\n=>\tgithub.com/celestiaorg/celestia-core\t{oracle['celestia_core']}\n")
    ldflags = (
        "-X github.com/cosmos/cosmos-sdk/version.Name=celestia-app "
        "-X github.com/cosmos/cosmos-sdk/version.AppName=celestia-appd "
        f"-X github.com/cosmos/cosmos-sdk/version.Version={oracle['api_identity']} "
        f"-X github.com/cosmos/cosmos-sdk/version.Commit={oracle['celestia_app_commit']} "
        "-X github.com/cosmos/cosmos-sdk/version.BuildTags=ledger "
        f"-X {oracle['app_module']}/cmd/celestia-appd/cmd.v2UpgradeHeight=0")
    go.update({"module": oracle["build_stamp"], "source_commit": oracle["celestia_app_commit"],
               "core_commit": oracle["celestia_core_commit"], "compiler": oracle["go_toolchain"],
               "build_info": build_info, "build_info_sha256": hashlib.sha256(build_info.encode()).hexdigest()})
    go["command"][4] = f"-ldflags={ldflags}"
    receipts["transport_client"]["compiler"] = oracle["go_toolchain"]
    mutation.dump(root / "build-receipts.json", receipts)

    genesis = load(root / "genesis.json")
    genesis["app_version"] = oracle["api_identity"]
    mutation.dump(root / "genesis.json", genesis)
    support = load(root / "manifest.json")["support"]
    (root / "manifest.json").unlink()
    harness.finalize_manifest(root, support)


class TargetCapture(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        mutation.fixture(self.root)
        self.target = verify.oracle_module().target()
        self.saved = dict(verify.REVIEWED_SEMANTIC_DIGESTS)

    def tearDown(self):
        verify.REVIEWED_SEMANTIC_DIGESTS.clear()
        verify.REVIEWED_SEMANTIC_DIGESTS.update(self.saved)
        self.temp.cleanup()

    def test_retained_capture_still_verifies(self):
        verify.verify(SOURCE / "v10.5.0/2026-10-31-d2e72cb")

    def test_receipt_names_the_oracle(self):
        receipts = load(SOURCE / "v10.5.0/2026-10-31-d2e72cb/build-receipts.json")
        self.assertEqual(verify.receipt_oracle(receipts)["celestia_app"], "v10.5.0")
        retarget(self.root, self.target)
        self.assertEqual(verify.receipt_oracle(load(self.root / "build-receipts.json"))["celestia_app"],
                         self.target["celestia_app"])

    def test_target_capture_fails_closed_until_reviewed(self):
        retarget(self.root, self.target)
        with self.assertRaisesRegex(verify.VerificationError, "no reviewed semantic digest for v11.0.0"):
            verify.verify(self.root)
        verify.REVIEWED_SEMANTIC_DIGESTS[self.target["celestia_app"]] = verify.semantic_digest(self.root)
        verify.verify(self.root)

    def test_target_capture_with_historical_observation_is_refused(self):
        retarget(self.root, self.target)
        verify.REVIEWED_SEMANTIC_DIGESTS[self.target["celestia_app"]] = verify.semantic_digest(self.root)
        observation = load(self.root / "mainnet-observation.json")
        observation["version"] = "10.5.0"
        observation["app_protocol"] = 10
        mutation.dump(self.root / "mainnet-observation.json", observation)
        support = load(self.root / "manifest.json")["support"]
        (self.root / "manifest.json").unlink()
        harness.finalize_manifest(self.root, support)
        with self.assertRaisesRegex(verify.VerificationError, "observation.release"):
            verify.verify(self.root)

    def test_mixed_identity_receipt_is_refused(self):
        retarget(self.root, self.target)
        receipts = load(self.root / "build-receipts.json")
        receipts["go"]["source_commit"] = "6013e758d5dceb75827ad191c8d739d7c43cfa04"
        with self.assertRaisesRegex(verify.VerificationError, "receipt.go"):
            verify.verify_receipts(receipts, load(self.root / "manifest.json")["support"])

    def test_unknown_release_is_refused(self):
        receipts = load(self.root / "build-receipts.json")
        receipts["go"]["module"] = "github.com/celestiaorg/celestia-app/v10@v10.4.0"
        with self.assertRaisesRegex(verify.VerificationError, "receipt.go"):
            verify.receipt_oracle(receipts)

    def test_target_genesis_must_be_the_target_release(self):
        retarget(self.root, self.target)
        with self.assertRaisesRegex(verify.VerificationError, "genesis.identity"):
            verify.verify_genesis(dict(load(self.root / "genesis.json"), app_version="10.5.0"), self.target)

    def test_raw_observation_app_version(self):
        retarget(self.root, self.target, app_version=10)
        with self.assertRaisesRegex(verify.VerificationError, "observation.release"):
            verify.verify(self.root)


if __name__ == "__main__":
    unittest.main()
