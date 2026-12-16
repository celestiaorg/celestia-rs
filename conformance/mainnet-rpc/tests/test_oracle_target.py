"""The suite has one target oracle (ADR 0012) and keeps v10.5.0 as historical."""
from datetime import datetime, timedelta, timezone
import hashlib
import importlib.util
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parents[1]
ROOT = HERE.parents[1]
SPEC = importlib.util.spec_from_file_location("rpc_oracle_test", HERE / "oracle.py")
oracle = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(oracle)

V11 = {
    "celestia_app": "v11.0.0",
    "celestia_app_commit": "58be8ae90d00518800df5506b3a1e988f009c1c6",
    "celestia_core": "v0.42.8",
    "celestia_core_commit": "aa1b5ebeec1b9b0c1392ea2b625ad8874ce4db21",
    "cosmos_sdk": "v0.52.12",
    "cosmos_sdk_commit": "2dd23a60cf34c3ab90c8a4f15a7f35d9b2ac69b4",
    "app_version": 11,
    "api_identity": "11.0.0",
    "go_toolchain": "go1.26.10",
}
V10_5 = {
    "celestia_app": "v10.5.0",
    "celestia_app_commit": "6013e758d5dceb75827ad191c8d739d7c43cfa04",
    "celestia_core": "v0.42.3",
    "celestia_core_commit": "a5537d84a008d566abc503d2ea41e30f2301403d",
    "app_version": 10,
}
# Capture tooling that selects the oracle for a new capture. Each must take
# the target from oracle.py and not repeat a version literal.
RETARGETED = [
    "conformance/mainnet-rpc/observe-mainnet.py",
    "conformance/mainnet-rpc/empty-query/record.sh",
    "conformance/mainnet-rpc/live-tx/record.sh",
    "conformance/mainnet-rpc/simulation/record.sh",
    "conformance/mainnet-rpc/populated-staking/record.sh",
    "conformance/mainnet-rpc/populated-governance/record.sh",
    "conformance/mainnet-rpc/module-closure/record.sh",
    "conformance/devnet/rpc-persistence-closure.sh",
    "conformance/devnet/soak/provider.py",
    "conformance/mainnet-rpc/populated-authz/record.sh",
    "conformance/mainnet-rpc/populated-authz/receipt.py",
    "conformance/grpc-limits/record.sh",
    "conformance/grpc-lifecycle/record.sh",
    "conformance/node-metadata/record.py",
]
PINNED_LITERALS = ("10.5.0", "v105", "6013e758", "a5537d84", "0.42.3", "11.0.0", "58be8ae9", "0.42.8")


def observation(version="11.0.0", app_version="11", observed_at=None, chain="celestia"):
    observed_at = observed_at or datetime.now(timezone.utc).isoformat()
    status = json.dumps({"result": {"node_info": {"network": chain, "protocol_version": {"app": app_version}},
                                    "sync_info": {"latest_block_height": "100"}}})
    info = json.dumps({"result": {"response": {"version": version, "app_version": app_version,
                                               "last_block_height": "100"}}})
    return {"endpoint": "https://rpc.example.org", "observed_at": observed_at, "version": version,
            "chain_id": chain, "responses": {
                "status": {"sha256": hashlib.sha256(status.encode()).hexdigest(), "body": status},
                "abci_info": {"sha256": hashlib.sha256(info.encode()).hexdigest(), "body": info}}}


class Target(unittest.TestCase):
    def setUp(self):
        self.policy = json.loads((HERE / "policy.json").read_text())

    def test_target_is_adr_0012_release(self):
        target = oracle.target(self.policy)
        for key, value in V11.items():
            self.assertEqual(target[key], value, key)
        self.assertEqual(target["app_module"], "github.com/celestiaorg/celestia-app/v11")
        self.assertEqual(target["build_stamp"], "github.com/celestiaorg/celestia-app/v11@v11.0.0")

    def test_target_agrees_with_rust_identity_and_go_oracle(self):
        target = oracle.target(self.policy)
        lib = (ROOT / "crates/tier-4-runtime/app/src/lib.rs").read_text()
        self.assertIn(f'pub const COMPATIBILITY_VERSION: &str = "{target["api_identity"]}";', lib)
        version = (ROOT / "crates/tier-5-node/celestia-rs/src/version.rs").read_text()
        self.assertIn(f'CORE_COMPATIBILITY_VERSION: &str = "{target["celestia_core"][1:]}";', version)
        gomod = (ROOT / "conformance/fuzzoracle/v11/go.mod").read_text()
        self.assertIn(f"{target['app_module']} {target['celestia_app']}", gomod)
        self.assertIn(f"github.com/celestiaorg/celestia-core {target['celestia_core']}", gomod)
        self.assertIn(f"github.com/celestiaorg/cosmos-sdk {target['cosmos_sdk']}", gomod)
        # build-bins.sh selects this toolchain for the target from the same go.mod.
        self.assertIn(f"\ngo {target['go_toolchain'].removeprefix('go')}\n", gomod)

    def test_historical_v10_5_remains_a_known_oracle(self):
        historical = oracle.lookup(self.policy, "v10.5.0")
        for key, value in V10_5.items():
            self.assertEqual(historical[key], value, key)
        self.assertFalse(oracle.is_target(self.policy, "v10.5.0"))
        self.assertTrue(oracle.is_target(self.policy, "v11.0.0"))
        with self.assertRaisesRegex(ValueError, "unknown oracle"):
            oracle.lookup(self.policy, "v10.4.0")

    def test_shell_exports_select_the_target(self):
        out = subprocess.run([sys.executable, str(HERE / "oracle.py"), "shell"],
                             check=True, capture_output=True, text=True).stdout
        values = dict(line.removeprefix("export ").split("=", 1) for line in out.splitlines())
        self.assertEqual(values["APP_VERSION"], "v11.0.0")
        self.assertEqual(values["CORE_VERSION"], "v0.42.8")
        self.assertEqual(values["ORACLE_APP_COMMIT"], V11["celestia_app_commit"])
        self.assertEqual(values["ORACLE_CORE_COMMIT"], V11["celestia_core_commit"])
        self.assertEqual(values["ORACLE_APP_STAMP"], "github.com/celestiaorg/celestia-app/v11@v11.0.0")
        self.assertEqual(values["ORACLE_APP_VERSION_NUMBER"], "11")
        self.assertEqual(values["ORACLE_LABEL"], "v110")
        self.assertEqual(values["ORACLE_GO_TOOLCHAIN"], "go1.26.10")

    def test_recorders_do_not_verify_the_historical_package_as_the_new_capture(self):
        # The package verifiers check the retained v105 capture. A target
        # recorder checks its own new capture against the target instead.
        for name in ("populated-authz", "populated-governance"):
            text = (HERE / name / "record.sh").read_text()
            self.assertNotIn(f'python3 "$ROOT/conformance/mainnet-rpc/{name}/verify.py"', text, name)
            self.assertIn("oracle.py\" check-capture", text, name)

    def test_capture_tooling_takes_the_version_from_one_place(self):
        for name in RETARGETED:
            text = (ROOT / name).read_text()
            self.assertIn("oracle", text, name)
            for literal in PINNED_LITERALS:
                self.assertNotIn(literal, text, f"{name} repeats {literal}")


class Observation(unittest.TestCase):
    def setUp(self):
        self.target = oracle.target(json.loads((HERE / "policy.json").read_text()))

    def test_fresh_target_observation_passes(self):
        oracle.check_observation(observation(), self.target)

    def test_historical_version_is_refused(self):
        with self.assertRaisesRegex(ValueError, "version"):
            oracle.check_observation(observation(version="10.5.0", app_version="10"), self.target)

    def test_app_version_must_be_11(self):
        with self.assertRaisesRegex(ValueError, "app version"):
            oracle.check_observation(observation(app_version="10"), self.target)

    def test_stale_observation_is_refused(self):
        old = (datetime.now(timezone.utc) - timedelta(hours=25)).isoformat()
        with self.assertRaisesRegex(ValueError, "24 hours"):
            oracle.check_observation(observation(observed_at=old), self.target)
        oracle.check_observation(observation(observed_at=old), self.target, max_age=None)

    def test_raw_hash_and_chain_are_checked(self):
        changed = observation()
        changed["responses"]["status"]["sha256"] = "0" * 64
        with self.assertRaisesRegex(ValueError, "hash"):
            oracle.check_observation(changed, self.target)
        with self.assertRaisesRegex(ValueError, "celestia"):
            oracle.check_observation(observation(chain="mocha-4"), self.target)


class Builds(unittest.TestCase):
    def setUp(self):
        self.target = oracle.target(json.loads((HERE / "policy.json").read_text()))
        self.directory = tempfile.TemporaryDirectory()
        self.bin = Path(self.directory.name)
        self.write("celestia-appd", self.target["build_stamp"], self.target["celestia_app_commit"], ["ledger"])
        self.write("cometbft", "github.com/celestiaorg/celestia-core@v0.42.8", self.target["celestia_core_commit"], [])

    def tearDown(self):
        self.directory.cleanup()

    def write(self, name, module, commit, tags):
        binary = self.bin / name
        binary.write_bytes(name.encode())
        receipt = {"module": module, "source_commit": commit, "build_tags": tags,
                   "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest()}
        (self.bin / f"{name}.build.json").write_text(json.dumps(receipt))

    def test_target_builds_pass(self):
        oracle.check_builds(self.bin, self.target)

    def test_historical_build_is_refused(self):
        self.write("celestia-appd", "github.com/celestiaorg/celestia-app/v10@v10.5.0", V10_5["celestia_app_commit"], ["ledger"])
        with self.assertRaisesRegex(ValueError, "celestia-appd"):
            oracle.check_builds(self.bin, self.target)

    def test_ledger_tag_and_binary_hash_are_required(self):
        self.write("celestia-appd", self.target["build_stamp"], self.target["celestia_app_commit"], [])
        with self.assertRaisesRegex(ValueError, "ledger"):
            oracle.check_builds(self.bin, self.target)
        self.write("celestia-appd", self.target["build_stamp"], self.target["celestia_app_commit"], ["ledger"])
        (self.bin / "celestia-appd").write_bytes(b"changed")
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            oracle.check_builds(self.bin, self.target)


class Capture(unittest.TestCase):
    """check-capture: the receipts a recorder copied into its new capture."""

    def setUp(self):
        self.target = oracle.target(json.loads((HERE / "policy.json").read_text()))
        self.directory = tempfile.TemporaryDirectory()
        self.dir = Path(self.directory.name)
        (self.dir / "obs.json").write_text(json.dumps(observation()))
        self.write("app.json", self.target["build_stamp"], self.target["celestia_app_commit"], ["ledger"])
        self.write("core.json", self.target["core_stamp"], self.target["celestia_core_commit"], [])

    def tearDown(self):
        self.directory.cleanup()

    def write(self, name, module, commit, tags):
        (self.dir / name).write_text(json.dumps({"module": module, "source_commit": commit, "build_tags": tags}))

    def check(self):
        oracle.check_capture(self.dir / "obs.json", self.dir / "app.json", self.dir / "core.json", self.target)

    def test_target_capture_passes(self):
        self.check()

    def test_historical_receipt_is_refused(self):
        self.write("app.json", "github.com/celestiaorg/celestia-app/v10@v10.5.0", V10_5["celestia_app_commit"], ["ledger"])
        with self.assertRaisesRegex(ValueError, "celestia-appd"):
            self.check()
        self.write("app.json", self.target["build_stamp"], self.target["celestia_app_commit"], ["ledger"])
        self.write("core.json", "github.com/celestiaorg/celestia-core@v0.42.3", V10_5["celestia_core_commit"], [])
        with self.assertRaisesRegex(ValueError, "cometbft"):
            self.check()

    def test_historical_observation_is_refused(self):
        (self.dir / "obs.json").write_text(json.dumps(observation(version="10.5.0", app_version="10")))
        with self.assertRaisesRegex(ValueError, "version"):
            self.check()


class Deltas(unittest.TestCase):
    """ADR 0012's RPC-visible v11.0.0 changes are explicit expectations."""

    def setUp(self):
        self.policy = json.loads((HERE / "policy.json").read_text())

    def test_every_adr_0012_rpc_delta_is_declared(self):
        deltas = {row["id"]: row for row in oracle.target_deltas(self.policy)}
        self.assertEqual(set(deltas), {
            "inclusion-proof-querier-bounds", "tx-status-batch-limit",
            "cosmos-abci-query-inclusion-proof-permission-denied",
            "app-version-11", "api-identity-11.0.0"})
        self.assertEqual(deltas["cosmos-abci-query-inclusion-proof-permission-denied"]["expectation"], "known-mismatch")
        for row in deltas.values():
            self.assertIn(row["expectation"], {"go-capture", "known-mismatch", "identity"})

    def test_deltas_name_rust_sources_that_implement_them(self):
        for row in oracle.target_deltas(self.policy):
            for anchor in row["rust_sources"]:
                text = (ROOT / anchor["path"]).read_text()
                self.assertRegex(text, anchor["pattern"], row["id"])

    def test_validation_refuses_a_missing_source_anchor(self):
        policy = json.loads(json.dumps(self.policy))
        policy["oracle"]["target_deltas"][0]["rust_sources"][0]["pattern"] = "no such source text"
        with self.assertRaisesRegex(ValueError, "source"):
            oracle.target_deltas(policy)

    def test_permission_denied_deviation_is_a_known_mismatch(self):
        mismatches = [row for row in self.policy["known_mismatches"] if "PermissionDenied" in row["description"]]
        self.assertEqual(len(mismatches), 1)
        self.assertIn("1336489d", mismatches[0]["description"])
        self.assertEqual(mismatches[0]["oracle"], "v11.0.0")


class Inventory(unittest.TestCase):
    """coverage.py reports the target, its deltas and the historical oracles."""

    def setUp(self):
        spec = importlib.util.spec_from_file_location("rpc_coverage_oracle_test", HERE / "coverage.py")
        self.coverage = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.coverage)
        self.policy = json.loads((HERE / "policy.json").read_text())

    def test_inventory_reports_target_and_historical_oracles(self):
        report = self.coverage.inventory(self.policy)
        self.assertEqual(report["oracle"]["celestia_app"], "v11.0.0")
        self.assertEqual(set(report["historical_oracles"]), {"v10.5.0"})
        self.assertEqual(len(report["target_deltas"]), 5)
        self.assertEqual(report["scoped_current_release"]["oracle"], "v10.5.0")

    def test_known_mismatch_delta_needs_its_policy_mismatch(self):
        self.policy["known_mismatches"] = [row for row in self.policy["known_mismatches"]
                                           if row.get("oracle") != "v11.0.0"]
        with self.assertRaisesRegex(ValueError, "known mismatch"):
            self.coverage.inventory(self.policy)


if __name__ == "__main__":
    unittest.main()
