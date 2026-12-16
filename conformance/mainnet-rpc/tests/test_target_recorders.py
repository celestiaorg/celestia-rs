"""Target-aware recorders and the verifiers of their new packages.

Each recorder takes the target from oracle.py. Each package verifier has a
`--target <dir>` mode that checks a regenerated package against the target
identity (oracle.py check-package) and the package semantics, never against
the retained historical package. The historical verification stays unchanged.
"""
import base64
from datetime import datetime, timedelta, timezone
import gzip
import hashlib
import importlib.util
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parents[1]
ROOT = HERE.parents[1]
sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_oracle_target import PINNED_LITERALS, observation  # noqa: E402
from test_target_package import app_receipt, build_info  # noqa: E402

SPEC = importlib.util.spec_from_file_location("rpc_oracle_recorders_test", HERE / "oracle.py")
oracle = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(oracle)


def load(path, name):
    # No bytecode cache: the WebSocket verifier refuses any extra file in its tree.
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    old, sys.dont_write_bytecode = sys.dont_write_bytecode, True
    try:
        spec.loader.exec_module(module)
    finally:
        sys.dont_write_bytecode = old
    return module


class TargetPackage(unittest.TestCase):
    """Write a synthetic target package with `oracle.write_receipt`."""

    package = None
    sources = ()

    def setUp(self):
        self.target = oracle.target()
        self.directory = tempfile.TemporaryDirectory()
        self.inputs = Path(self.directory.name) / "inputs"
        self.out = Path(self.directory.name) / "package"
        self.inputs.mkdir()
        self.out.mkdir()
        self.started = datetime.now(timezone.utc) - timedelta(hours=1)
        (self.inputs / "obs.json").write_text(json.dumps(observation(observed_at=self.started.isoformat())))
        (self.inputs / "app.json").write_text(json.dumps(app_receipt(self.target)))
        (self.inputs / "info.txt").write_text(build_info(self.target))

    def tearDown(self):
        self.directory.cleanup()

    def bind(self, core=False):
        if core:
            (self.inputs / "core.json").write_text(json.dumps(
                {"module": self.target["core_stamp"], "source_commit": self.target["celestia_core_commit"],
                 "build_tags": []}))
        return oracle.write_receipt(
            self.out, self.package, self.target, observation=self.inputs / "obs.json",
            app_build=self.inputs / "app.json", app_build_info=self.inputs / "info.txt",
            core_build=self.inputs / "core.json" if core else None, sources=self.sources,
            captured_at=(self.started + timedelta(minutes=5)).isoformat())

    def rewrite(self, name, value):
        """Change a bound artifact and its receipt hash, as a relabelling would."""
        path = self.out / name
        path.write_text(value if isinstance(value, str) else json.dumps(value, indent=2) + "\n")
        receipt = json.loads((self.out / "receipt.json").read_text())
        receipt["artifacts"][name] = hashlib.sha256(path.read_bytes()).hexdigest()
        (self.out / "receipt.json").write_text(json.dumps(receipt))


class RestHeights(TargetPackage):
    package = "rest-heights"
    sources = ("conformance/mainnet-rpc/rest-boundaries/capture.py",
               "conformance/mainnet-rpc/rest-boundaries/record.sh")

    def setUp(self):
        super().setUp()
        self.verify = load(HERE / "rest-boundaries/verify.py", "rest_heights_verify_test")
        historical = json.loads((HERE / "rest-boundaries/v10.5.0/rest-heights.json").read_text())
        source = hashlib.sha256((HERE / "rest-boundaries/capture.py").read_bytes()).hexdigest()
        self.capture = {"captured_at": (self.started + timedelta(minutes=4)).isoformat(),
                        "source_sha256": source, "cases": historical["cases"]}
        (self.out / "rest-heights.json").write_text(json.dumps(self.capture))
        (self.out / "go-state.json").write_text(json.dumps(
            {"version": self.target["api_identity"], "app_version": str(self.target["app_version"]),
             "height": "20", "chain_id": "rs-devnet-1"}))

    def test_target_package_passes(self):
        self.bind()
        self.verify.verify_target(self.out)

    def test_historical_package_is_not_a_target_package(self):
        with self.assertRaises((OSError, ValueError)):
            self.verify.verify_target(HERE / "rest-boundaries/v10.5.0")

    def test_case_inventory_is_complete(self):
        self.bind()
        self.capture["cases"] = self.capture["cases"][:-1]
        self.rewrite("rest-heights.json", self.capture)
        with self.assertRaisesRegex(ValueError, "case"):
            self.verify.verify_target(self.out)

    def test_capture_source_is_the_bound_copy(self):
        self.bind()
        self.capture["source_sha256"] = "0" * 64
        self.rewrite("rest-heights.json", self.capture)
        with self.assertRaisesRegex(ValueError, "source"):
            self.verify.verify_target(self.out)

    def test_unavailable_oracle_answers_are_refused(self):
        # A REST gateway that answered before its gRPC server was up.
        self.bind()
        case = self.capture["cases"][0]
        case["status"] = 503
        case["body"] = '{"code":14, "message":"connection error", "details":[]}'
        self.rewrite("rest-heights.json", self.capture)
        with self.assertRaisesRegex(ValueError, "unavailable"):
            self.verify.verify_target(self.out)

    def test_every_case_holds_an_answer(self):
        self.bind()
        self.capture["cases"][3] = dict(self.capture["cases"][3], status=0, body="")
        self.rewrite("rest-heights.json", self.capture)
        with self.assertRaisesRegex(ValueError, "answer"):
            self.verify.verify_target(self.out)

    def test_successful_answers_are_json(self):
        self.bind()
        case = next(case for case in self.capture["cases"] if case["status"] == 200)
        case["body"] = "<html>"
        self.rewrite("rest-heights.json", self.capture)
        with self.assertRaisesRegex(ValueError, "answer"):
            self.verify.verify_target(self.out)

    def test_state_is_the_target_release(self):
        self.bind()
        self.rewrite("go-state.json", {"version": "10.5.0", "app_version": "10", "height": "20",
                                       "chain_id": "rs-devnet-1"})
        with self.assertRaisesRegex(ValueError, "state"):
            self.verify.verify_target(self.out)

    def test_committed_target_capture_verifies(self):
        self.verify.verify_target(HERE / "v11.0.0/rest-heights")

    def test_command_line_keeps_the_historical_check(self):
        subprocess.run([sys.executable, str(HERE / "rest-boundaries/verify.py")], check=True)
        self.bind()
        subprocess.run([sys.executable, str(HERE / "rest-boundaries/verify.py"), "--target", str(self.out)],
                       check=True)


POST = HERE / "rest-post-boundaries"
POST_INPUTS = ("conformance/mainnet-rpc/simulation/requests.json", "conformance/fixtures/devnet/empty/abci.rec",
               "conformance/fixtures/devnet/empty/genesis.json")


class RestPost(TargetPackage):
    package = "rest-post"
    sources = ("conformance/mainnet-rpc/rest-post-boundaries/capture.py",
               "conformance/mainnet-rpc/rest-post-boundaries/record.sh") + POST_INPUTS

    def setUp(self):
        super().setUp()
        self.verify = load(POST / "verify.py", "rest_post_verify_test")
        self.capture = json.loads((POST / "v10.5.0/rest-post-boundaries.json").read_text())
        self.capture["captured_at"] = (self.started + timedelta(minutes=4)).isoformat()
        self.capture["source_sha256"] = {
            name: hashlib.sha256((ROOT / name).read_bytes()).hexdigest() for name in self.sources
            if name.endswith("capture.py") or name in POST_INPUTS}
        (self.out / "rest-post-boundaries.json").write_text(json.dumps(self.capture))
        self.state = json.loads((POST / "v10.5.0/go-state.json").read_text())
        self.state["version"] = self.target["api_identity"]
        (self.out / "go-state.json").write_text(json.dumps(self.state))

    def test_target_package_passes(self):
        self.bind()
        self.verify.verify_target(self.out)

    def test_historical_package_is_not_a_target_package(self):
        with self.assertRaises((OSError, ValueError)):
            self.verify.verify_target(POST / "v10.5.0")

    def test_case_inventory_is_complete(self):
        self.bind()
        self.capture["cases"] = self.capture["cases"][1:]
        self.rewrite("rest-post-boundaries.json", self.capture)
        with self.assertRaisesRegex(ValueError, "case"):
            self.verify.verify_target(self.out)

    def test_capture_source_is_the_bound_copy(self):
        self.bind()
        self.capture["source_sha256"]["conformance/mainnet-rpc/rest-post-boundaries/capture.py"] = "0" * 64
        self.rewrite("rest-post-boundaries.json", self.capture)
        with self.assertRaisesRegex(ValueError, "source"):
            self.verify.verify_target(self.out)

    def test_success_controls_must_succeed(self):
        self.bind()
        for case in self.capture["cases"]:
            if case["name"] == "simulate-valid-tx":
                case["response"]["status"] = 500
        self.rewrite("rest-post-boundaries.json", self.capture)
        with self.assertRaises(ValueError):
            self.verify.verify_target(self.out)

    def test_state_is_the_target_release_replay(self):
        self.bind()
        self.rewrite("go-state.json", dict(self.state, version="10.5.0"))
        with self.assertRaisesRegex(ValueError, "state"):
            self.verify.verify_target(self.out)
        self.rewrite("go-state.json", dict(self.state, app_hash="00" * 32))
        with self.assertRaisesRegex(ValueError, "state"):
            self.verify.verify_target(self.out)

    def test_committed_target_capture_verifies(self):
        self.verify.verify_target(HERE / "v11.0.0/rest-post")

    def test_command_line_keeps_the_historical_check(self):
        subprocess.run([sys.executable, str(POST / "verify.py")], check=True)
        self.bind()
        subprocess.run([sys.executable, str(POST / "verify.py"), "--target", str(self.out)], check=True)


WS = ROOT / "conformance/websocket-lifecycle"


class WebsocketLifecycle(TargetPackage):
    package = "websocket-lifecycle"
    sources = ("conformance/websocket-lifecycle/record.sh", "conformance/websocket-lifecycle/main.go")

    def setUp(self):
        super().setUp()
        self.verify = load(WS / "verify.py", "websocket_lifecycle_target_test")
        identity = {"celestia_app": self.target["celestia_app"],
                    "celestia_app_commit": self.target["celestia_app_commit"],
                    "celestia_core": self.target["celestia_core"], "cosmos_sdk": self.target["cosmos_sdk"],
                    "go_builder": self.target["go_toolchain"], "rpc": "http://127.0.0.1:28657"}
        start = self.started + timedelta(minutes=2)
        for historical, name, offset in (("go-v10.5.0.json", "go.json", 0),
                                         ("go-v10.5.0-cors-disabled.json", "go-cors-disabled.json", 3)):
            capture = json.loads((WS / "testdata" / historical).read_text())
            capture["baseline"] = identity
            capture["captured_at_start"] = (start + timedelta(minutes=offset)).isoformat()
            capture["captured_at_end"] = (start + timedelta(minutes=offset + 2)).isoformat()
            (self.out / name).write_text(json.dumps(capture))
        (self.out / "oracle").mkdir()
        for name in ("genesis.json", "config-cors-enabled.toml", "config-cors-disabled.toml", "app.toml"):
            shutil.copy(WS / "testdata/oracle" / name, self.out / "oracle" / name)

    def test_historical_evidence_still_verifies(self):
        # record.sh, main.go, verify.py and README.md moved to the target; the
        # manifest still binds their v10.5.0 bytes, kept under v10.5.0/sources.
        subprocess.run([sys.executable, str(WS / "verify.py")], check=True, cwd=WS)

    def test_target_package_passes(self):
        self.bind()
        self.verify.verify_target(self.out)

    def test_historical_baseline_is_refused(self):
        self.bind()
        capture = json.loads((self.out / "go.json").read_text())
        capture["baseline"]["celestia_app"] = "v10.5.0"
        self.rewrite("go.json", capture)
        with self.assertRaisesRegex(ValueError, "baseline"):
            self.verify.verify_target(self.out)

    def test_quota_invariant_is_checked(self):
        self.bind()
        capture = json.loads((self.out / "go.json").read_text())
        capture["quota"]["reclaimed_after_disconnect"] = False
        self.rewrite("go.json", capture)
        with self.assertRaises((AssertionError, ValueError)):
            self.verify.verify_target(self.out)

    def test_ping_and_read_deadline_windows_are_checked(self):
        self.bind()
        capture = json.loads((self.out / "go.json").read_text())
        capture["timing"]["server_ping_ms"] = 10000
        self.rewrite("go.json", capture)
        with self.assertRaises((AssertionError, ValueError)):
            self.verify.verify_target(self.out)

    def test_committed_target_capture_verifies(self):
        self.verify.verify_target(HERE / "v11.0.0/websocket-lifecycle")

    def test_historical_package_is_not_a_target_package(self):
        with self.assertRaises((OSError, ValueError)):
            self.verify.verify_target(WS / "testdata")

    def test_command_line(self):
        self.bind()
        subprocess.run([sys.executable, str(WS / "verify.py"), "--target", str(self.out)], check=True)


COMET = HERE / "comet-http-boundaries"


def identity(target, name, port):
    status = json.dumps({"result": {"node_info": {"network": f"rs-{name}-1", "version": "0.38.17",
                                                  "protocol_version": {"app": str(target["app_version"])}},
                                    "sync_info": {"latest_block_height": "5"}}})
    abci = json.dumps({"result": {"response": {"version": target["api_identity"],
                                               "app_version": str(target["app_version"]),
                                               "last_block_height": "5"}}})
    return {"schema_version": 1, "observed_at": datetime.now(timezone.utc).isoformat(),
            "endpoint": f"http://127.0.0.1:{port}", "network": f"rs-{name}-1", "comet_version": "0.38.17",
            "protocol_app": str(target["app_version"]), "height": "5", "app_version": target["api_identity"],
            "abci_app_version": str(target["app_version"]),
            "responses": {"status": {"body": status, "sha256": hashlib.sha256(status.encode()).hexdigest()},
                          "abci_info": {"body": abci, "sha256": hashlib.sha256(abci.encode()).hexdigest()}}}


class CometHttp(TargetPackage):
    package = "comet-http"
    sources = ("conformance/mainnet-rpc/comet-http-boundaries/capture.py",
               "conformance/mainnet-rpc/comet-http-boundaries/record.sh",
               "conformance/mainnet-rpc/comet-http-boundaries/observe-local.py")

    def setUp(self):
        super().setUp()
        self.verify = load(COMET / "verify_target.py", "comet_http_target_test")
        self.capture = json.loads((COMET / "v10.5.0/comet-http-boundaries.json").read_text())
        self.capture["sources_sha256"] = {
            "/tmp/capture.py": hashlib.sha256((COMET / "capture.py").read_bytes()).hexdigest()}
        (self.out / "comet-http-boundaries.json").write_text(json.dumps(self.capture))
        for name, port in (("zero", 6320), ("custom", 6330)):
            (self.out / f"{name}-identity.json").write_text(json.dumps(identity(self.target, name, port)))

    def test_target_package_passes(self):
        self.bind()
        self.verify.verify_target(self.out)

    def test_retained_package_is_not_a_target_package(self):
        with self.assertRaises((OSError, ValueError)):
            self.verify.verify_target(COMET / "v10.5.0")

    def test_committed_target_capture_verifies(self):
        self.verify.verify_target(HERE / "v11.0.0/comet-http")

    def test_case_inventory_is_complete(self):
        self.bind()
        self.capture["cases"] = [case for case in self.capture["cases"] if case["name"] != "post-normal-cors"]
        self.rewrite("comet-http-boundaries.json", self.capture)
        with self.assertRaisesRegex(ValueError, "inventory"):
            self.verify.verify_target(self.out)

    def test_header_search_must_bracket_the_cutoff(self):
        self.bind()
        self.capture["header_search"]["first_rejected_pad"] += 2
        self.rewrite("comet-http-boundaries.json", self.capture)
        with self.assertRaisesRegex(ValueError, "header"):
            self.verify.verify_target(self.out)

    def test_capture_source_is_the_bound_copy(self):
        self.bind()
        self.capture["sources_sha256"] = {"/tmp/capture.py": "0" * 64}
        self.rewrite("comet-http-boundaries.json", self.capture)
        with self.assertRaisesRegex(ValueError, "source"):
            self.verify.verify_target(self.out)

    def test_responses_are_real_raw_records(self):
        self.bind()
        case = next(case for case in self.capture["cases"] if "response" in case)
        case["response"]["raw_sha256"] = "0" * 64
        self.rewrite("comet-http-boundaries.json", self.capture)
        with self.assertRaises(ValueError):
            self.verify.verify_target(self.out)

    def test_local_identity_is_the_target_release(self):
        self.bind()
        self.rewrite("zero-identity.json", dict(identity(self.target, "zero", 6320), app_version="10.5.0"))
        with self.assertRaisesRegex(ValueError, "identity"):
            self.verify.verify_target(self.out)


PROXY = HERE / "proxy-tls-framing"


class ProxyTlsFraming(TargetPackage):
    package = "proxy-tls-framing"
    sources = ("conformance/mainnet-rpc/proxy-tls-framing/record.sh",) + tuple(
        f"conformance/mainnet-rpc/proxy-tls-framing/v10.5.0/{name}" for name in
        ("capture-source.py", "config-probe-source.py", "observe-local-source.py", "aggregate-source.py",
         "campaign.json"))

    def setUp(self):
        super().setUp()
        self.verify = load(PROXY / "verify_target.py", "proxy_tls_target_test")
        self.capture = json.loads((HERE / "v11.0.0/proxy-tls-framing/proxy-tls-framing.json").read_text())
        (self.out / "proxy-tls-framing.json").write_text(json.dumps(self.capture))
        for name, node, endpoint in (("cert_only", "cert-only", "http://127.0.0.1:6340"),
                                     ("relative", "relative", "https://localhost:6350")):
            row = identity(self.target, f"proxy-{node}", 0)
            row["endpoint"] = endpoint
            (self.out / f"{name}-identity.json").write_text(json.dumps(row))

    def test_target_package_passes(self):
        self.bind()
        self.verify.verify_target(self.out)

    def test_retained_package_is_not_a_target_package(self):
        with self.assertRaises((OSError, ValueError)):
            self.verify.verify_target(PROXY / "v10.5.0")

    def test_case_inventory_is_the_campaign(self):
        self.bind()
        self.capture["cases"] = self.capture["cases"][1:]
        self.rewrite("proxy-tls-framing.json", self.capture)
        with self.assertRaisesRegex(ValueError, "inventory"):
            self.verify.verify_target(self.out)

    def test_receipt_binds_the_reviewed_programs(self):
        self.sources = self.sources[:2]
        self.bind()
        with self.assertRaisesRegex(ValueError, "reviewed capture program"):
            self.verify.verify_target(self.out)

    def test_bad_tls_pair_must_fail_closed(self):
        self.bind()
        for case in self.capture["cases"]:
            if case["name"] == "config-missing-pair-no-plaintext-fallback":
                case["expected_transport"] = "plain"
        self.rewrite("proxy-tls-framing.json", self.capture)
        with self.assertRaisesRegex(ValueError, "fail closed"):
            self.verify.verify_target(self.out)

    def case(self, name):
        return next(case for case in self.capture["cases"] if case["name"] == name)

    def test_responses_are_real_raw_records(self):
        self.bind()
        response = self.case("framing-nul-header-value")["response"]
        response["raw_sha256"] = "0" * 64
        self.rewrite("proxy-tls-framing.json", self.capture)
        with self.assertRaisesRegex(ValueError, "raw hash"):
            self.verify.verify_target(self.out)

    def test_a_case_without_an_answer_is_refused(self):
        self.bind()
        self.case("proxy-root-public-host").pop("response")
        self.rewrite("proxy-tls-framing.json", self.capture)
        with self.assertRaises((KeyError, ValueError)):
            self.verify.verify_target(self.out)

    def test_framing_connection_outcomes_are_checked(self):
        self.bind()
        case = self.case("framing-conflicting-length-closes")
        case["responses"] = case["responses"] * 2
        self.rewrite("proxy-tls-framing.json", self.capture)
        with self.assertRaisesRegex(ValueError, "close"):
            self.verify.verify_target(self.out)

    def test_local_identity_is_the_target_release(self):
        self.bind()
        row = json.loads((self.out / "relative-identity.json").read_text())
        row["abci_app_version"] = "10"
        self.rewrite("relative-identity.json", row)
        with self.assertRaisesRegex(ValueError, "identity"):
            self.verify.verify_target(self.out)


class CommittedPackage(unittest.TestCase):
    """Mutate a copy of a committed target package; keep its receipt hashes consistent."""

    committed = None

    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.out = Path(self.directory.name) / "package"
        shutil.copytree(self.committed, self.out)

    def tearDown(self):
        self.directory.cleanup()

    def read(self, name):
        return json.loads((self.out / name).read_text())

    def rewrite(self, name, value):
        path = self.out / name
        path.write_text(value if isinstance(value, str) else json.dumps(value, indent=2) + "\n")
        receipt = json.loads((self.out / "receipt.json").read_text())
        receipt["artifacts"][name] = hashlib.sha256(path.read_bytes()).hexdigest()
        (self.out / "receipt.json").write_text(json.dumps(receipt))


class NodeMetadata(CommittedPackage):
    """node-metadata/verify.py --target: runtime identity on the target oracle."""

    committed = HERE / "v11.0.0/node-metadata"

    def setUp(self):
        super().setUp()
        self.verify = load(ROOT / "conformance/node-metadata/verify.py", "node_metadata_target_test")
        self.capture = self.read("consensus.json")

    def body(self, route):
        return json.loads(self.capture["responses"][route]["body"])

    def set_body(self, route, value):
        self.capture["responses"][route]["body"] = json.dumps(value)
        self.rewrite("consensus.json", self.capture)

    def test_committed_target_capture_verifies(self):
        self.verify.verify_target(self.committed)

    def test_retained_capture_is_not_a_target_package(self):
        with self.assertRaises((OSError, ValueError)):
            self.verify.verify_target(ROOT / "conformance/node-metadata/v10.5.0")

    def test_every_route_is_recorded(self):
        del self.capture["responses"]["dump_consensus_state"]
        self.rewrite("consensus.json", self.capture)
        with self.assertRaisesRegex(ValueError, "route"):
            self.verify.verify_target(self.out)

    def test_failed_answers_are_refused(self):
        self.set_body("consensus_state", {"jsonrpc": "2.0", "id": -1, "error": {"code": -32603}})
        with self.assertRaisesRegex(ValueError, "answer"):
            self.verify.verify_target(self.out)

    def test_identity_is_the_target_release(self):
        info = self.body("abci_info")
        info["result"]["response"]["version"] = "10.5.0"
        self.set_body("abci_info", info)
        with self.assertRaisesRegex(ValueError, "identity"):
            self.verify.verify_target(self.out)

    def test_app_version_query_is_the_target_identity(self):
        query = self.body("app_version")
        query["result"]["response"]["value"] = base64.b64encode(b"10.5.0").decode()
        self.set_body("app_version", query)
        with self.assertRaisesRegex(ValueError, "identity"):
            self.verify.verify_target(self.out)

    def test_status_reports_the_target_app_version(self):
        status = self.body("status")
        status["result"]["node_info"]["protocol_version"]["app"] = "10"
        self.set_body("status", status)
        with self.assertRaisesRegex(ValueError, "identity"):
            self.verify.verify_target(self.out)

    def test_a_peer_is_recorded(self):
        net = self.body("net_info")
        net["result"].update(n_peers="0", peers=[])
        self.set_body("net_info", net)
        with self.assertRaisesRegex(ValueError, "peer"):
            self.verify.verify_target(self.out)

    def test_provenance_is_bound_to_the_receipt(self):
        self.capture["provenance"]["binary_sha256"] = "0" * 64
        self.rewrite("consensus.json", self.capture)
        with self.assertRaisesRegex(ValueError, "provenance"):
            self.verify.verify_target(self.out)
        self.capture = self.read("consensus.json")
        self.capture["provenance"]["recorder_sha256"] = "0" * 64
        self.rewrite("consensus.json", self.capture)
        with self.assertRaisesRegex(ValueError, "provenance"):
            self.verify.verify_target(self.out)

    def test_answers_come_from_the_genesis_chain(self):
        genesis = self.read("genesis.json")
        genesis["chain_id"] = "other-1"
        self.rewrite("genesis.json", genesis)
        with self.assertRaisesRegex(ValueError, "genesis"):
            self.verify.verify_target(self.out)


class GrpcReflection(CommittedPackage):
    """grpc-reflection/verify.py --target: streaming reflection on the target oracle."""

    committed = HERE / "v11.0.0/grpc-reflection"

    def setUp(self):
        super().setUp()
        self.verify = load(ROOT / "conformance/grpc-reflection/verify.py", "grpc_reflection_target_test")

    def transcript(self, name):
        return json.loads(gzip.decompress((self.out / f"{name}.json.gz").read_bytes()))

    def store(self, name, value):
        path = self.out / f"{name}.json.gz"
        path.write_bytes(gzip.compress(json.dumps(value).encode(), mtime=0))
        receipt = json.loads((self.out / "receipt.json").read_text())
        receipt["artifacts"][path.name] = hashlib.sha256(path.read_bytes()).hexdigest()
        (self.out / "receipt.json").write_text(json.dumps(receipt))

    def test_committed_target_capture_verifies(self):
        self.verify.verify_target(self.committed)

    def test_retained_capture_is_not_a_target_package(self):
        with self.assertRaises((OSError, ValueError)):
            self.verify.verify_target(ROOT / "conformance/grpc-reflection/v10.5.0")

    def test_empty_transcripts_are_not_evidence(self):
        app = self.transcript("app")
        app.update(sessions=[], files={}, descriptor_sha256={})
        self.store("app", app)
        with self.assertRaises(ValueError):
            self.verify.verify_target(self.out)

    def test_descriptors_hash_to_their_digest(self):
        app = self.transcript("app")
        name = sorted(app["files"])[0]
        app["descriptor_sha256"][name] = "0" * 64
        self.store("app", app)
        with self.assertRaisesRegex(ValueError, "descriptor"):
            self.verify.verify_target(self.out)

    def test_every_candidate_file_is_fetched(self):
        app = self.transcript("app")
        name = sorted(app["files"])[0]
        del app["files"][name], app["descriptor_sha256"][name]
        self.store("app", app)
        with self.assertRaisesRegex(ValueError, "candidate"):
            self.verify.verify_target(self.out)

    def test_unavailable_listener_is_refused(self):
        core = self.transcript("core")
        core["sessions"][3].update(code=14, message="connection refused")
        self.store("core", core)
        with self.assertRaisesRegex(ValueError, "unavailable"):
            self.verify.verify_target(self.out)

    def test_every_service_is_resolved(self):
        app = self.transcript("app")
        app["services"].append("celestia.missing.v1.Query")
        self.store("app", app)
        with self.assertRaisesRegex(ValueError, "service"):
            self.verify.verify_target(self.out)

    def test_core_registers_both_reflection_versions(self):
        core = self.transcript("core")
        core["services"].remove("grpc.reflection.v1.ServerReflection")
        self.store("core", core)
        with self.assertRaisesRegex(ValueError, "reflection"):
            self.verify.verify_target(self.out)

    def test_limits_capture_hits_the_send_limit(self):
        limits = self.transcript("app-limits")
        for session in limits["sessions"]:
            if session["code"] == 8:
                session.update(code=0, message="")
        self.store("app-limits", limits)
        with self.assertRaisesRegex(ValueError, "limit"):
            self.verify.verify_target(self.out)


MUX_RETAINED = HERE / "persistence/closure-evidence/historical"


class HistoricalMultiplexer(unittest.TestCase):
    """verify-historical-multiplexer.py: pre-upgrade heights through the target multiplexer."""

    def setUp(self):
        self.target = oracle.target()
        self.verify = load(ROOT / "conformance/devnet/verify-historical-multiplexer.py", "historical_mux_test")
        self.directory = tempfile.TemporaryDirectory()
        self.out = Path(self.directory.name)
        started = datetime.now(timezone.utc) - timedelta(hours=1)
        (self.out / "mainnet-observation.json").write_text(json.dumps(observation(observed_at=started.isoformat())))
        before, after = self.target["app_version"] - 1, self.target["app_version"]
        module = self.target["app_module"]
        (self.out / "multiplexer-build-info.txt").write_text(
            f"/tmp/celestia-appd: {self.target['go_toolchain']}\n\tpath\t{module}/cmd/celestia-appd\n"
            f"\tmod\t{module}\t{self.target['celestia_app']}\t\n"
            f"\t=>\tgithub.com/celestiaorg/celestia-core\t{self.target['celestia_core']}\th1:x=\n")
        (self.out / "embedded-build-info.txt").write_text(
            f"/tmp/prev: go1.26.10\n\tpath\tgithub.com/celestiaorg/celestia-app/v{before}/cmd/celestia-appd\n")
        (self.out / "release-checksums.txt").write_text("ab" * 32 + "  celestia-app_Linux_x86_64.tar.gz\n")
        self.release = {"captured_at": (started + timedelta(minutes=5)).isoformat(),
                        "release": self.target["celestia_app"], "source_commit": self.target["celestia_app_commit"],
                        "asset": "celestia-app_Linux_x86_64.tar.gz", "url": "https://example.org/a",
                        "archive_sha256": "ab" * 32, "binary_sha256": "cd" * 32,
                        "compiler": self.target["go_toolchain"],
                        "embedded_module": f"github.com/celestiaorg/celestia-app/v{before}",
                        "embedded_binary_sha256": "ef" * 32}
        (self.out / "release.json").write_text(json.dumps(self.release))
        (self.out / "binary-sha256.txt").write_text("cd" * 32 + "  /tmp/celestia-appd\n" + "12" * 32 + "  /tmp/rs\n")
        versions = [[h, before if h <= 14 else after] for h in range(1, 31)]
        self.selection = {"tip": 30, "upgrade_height": 14, "heights": [1, 13, 14, 15, 29], "tx": "AB",
                          "info": {"version": self.target["api_identity"], "app_version": str(after)},
                          "versions": versions}
        (self.out / "selection.json").write_text(json.dumps(self.selection))
        # A real minimal Go/Rust capture: the retained pairs, their block
        # archive and genesis (the same heights, tip and upgrade height).
        for name in [f"height-{h}-{kind}.json" for h in self.selection["heights"] for kind in ("comet", "api")] + \
                ["blocks.bin.gz", "genesis.json"]:
            shutil.copyfile(MUX_RETAINED / name, self.out / name)
        (self.out / "capture-source.sh").write_text((ROOT / "conformance/devnet/historical-multiplexer.sh").read_text())

    def tearDown(self):
        self.directory.cleanup()

    def test_target_capture_passes(self):
        self.verify.verify(self.out)

    def test_retained_capture_is_not_a_target_capture(self):
        with self.assertRaises((KeyError, OSError, ValueError)):
            self.verify.verify(HERE / "persistence/closure-evidence/historical")

    def test_upgrade_must_reach_the_target_version(self):
        self.selection["info"]["version"] = "10.5.0"
        (self.out / "selection.json").write_text(json.dumps(self.selection))
        with self.assertRaisesRegex(ValueError, "target"):
            self.verify.verify(self.out)

    def test_chain_must_start_at_the_previous_version(self):
        self.selection["versions"][0][1] = self.target["app_version"] - 2
        (self.out / "selection.json").write_text(json.dumps(self.selection))
        with self.assertRaisesRegex(ValueError, "version"):
            self.verify.verify(self.out)

    def test_multiplexer_must_be_the_official_target_release(self):
        (self.out / "multiplexer-build-info.txt").write_text(
            "/tmp/celestia-appd: go1.26.6\n\tmod\tgithub.com/celestiaorg/celestia-app/v10\tv10.5.0\t\n")
        with self.assertRaisesRegex(ValueError, "multiplexer"):
            self.verify.verify(self.out)

    def test_archive_must_be_published(self):
        (self.out / "release-checksums.txt").write_text("00" * 32 + "  celestia-app_Linux_x86_64.tar.gz\n")
        with self.assertRaisesRegex(ValueError, "publish"):
            self.verify.verify(self.out)

    def test_every_selected_height_has_its_pairs(self):
        (self.out / "height-13-api.json").unlink()
        with self.assertRaisesRegex(ValueError, "height-13-api"):
            self.verify.verify(self.out)

    def edit(self, name, change):
        value = json.loads((self.out / name).read_text())
        change(value)
        (self.out / name).write_text(json.dumps(value))

    def test_empty_pairs_are_not_evidence(self):
        (self.out / "height-13-comet.json").write_text("{}")
        with self.assertRaises((KeyError, ValueError)):
            self.verify.verify(self.out)
        shutil.copyfile(MUX_RETAINED / "height-13-comet.json", self.out / "height-13-comet.json")
        (self.out / "height-13-api.json").write_text("{}")
        with self.assertRaises((KeyError, ValueError)):
            self.verify.verify(self.out)

    def test_every_comet_case_is_present(self):
        self.edit("height-14-comet.json", lambda value: value["cases"].pop())
        with self.assertRaisesRegex(ValueError, "incomplete Comet"):
            self.verify.verify(self.out)

    def test_every_api_case_is_present(self):
        self.edit("height-14-api.json", lambda value: value["pairs"].pop())
        with self.assertRaisesRegex(ValueError, "incomplete API"):
            self.verify.verify(self.out)

    def test_go_and_rust_must_agree(self):
        def change(value):
            pair = value["pairs"][0]
            pair["RS"] = dict(pair["RS"], code=pair["Go"]["code"] + 1)
        self.edit("height-15-api.json", change)
        with self.assertRaisesRegex(ValueError, "mismatch"):
            self.verify.verify(self.out)

    def test_query_root_is_bound_to_the_block_archive(self):
        self.edit("height-1-comet.json", lambda value: value.update(matched_app_hash="00" * 32))
        with self.assertRaisesRegex(ValueError, "root"):
            self.verify.verify(self.out)

    def test_pair_heights_are_bound(self):
        self.edit("height-29-api.json", lambda value: value.update(historical_height=28))
        with self.assertRaisesRegex(ValueError, "height"):
            self.verify.verify(self.out)
        shutil.copyfile(MUX_RETAINED / "height-29-api.json", self.out / "height-29-api.json")
        self.edit("height-29-comet.json", lambda value: value.update(height=28))
        with self.assertRaisesRegex(ValueError, "height"):
            self.verify.verify(self.out)

    def test_pairs_are_on_the_genesis_chain(self):
        self.edit("genesis.json", lambda value: value.update(chain_id="other"))
        with self.assertRaisesRegex(ValueError, "chain"):
            self.verify.verify(self.out)


class LiveTx(CommittedPackage):
    """live-tx/verify.py --target: the live transaction fixture on the target oracle."""

    committed = ROOT / "conformance/fixtures/devnet/v110-live-tx"

    def setUp(self):
        super().setUp()
        self.verify = load(HERE / "live-tx/verify.py", "live_tx_target_test")
        self.metadata = self.read("capture/metadata.json")

    def set_metadata(self):
        self.rewrite("capture/metadata.json", self.metadata)

    def rewrite(self, name, value):
        # Keep the metadata hash too, so only the check under test fails.
        super().rewrite(name, value)
        if name in self.metadata["artifact_sha256"]:
            self.metadata["artifact_sha256"][name] = hashlib.sha256((self.out / name).read_bytes()).hexdigest()
            self.set_metadata()

    def test_committed_target_capture_verifies(self):
        self.verify.verify_target(self.committed)

    def test_retained_capture_is_not_a_target_package(self):
        with self.assertRaises((OSError, ValueError)):
            self.verify.verify_target(ROOT / "conformance/fixtures/devnet/v105-live-tx")

    def test_metadata_sources_are_the_receipt_copies(self):
        name = "conformance/devnet/devnet.sh"
        self.metadata["source_sha256"][name] = "0" * 64
        self.set_metadata()
        with self.assertRaisesRegex(ValueError, "sources are not the receipt"):
            self.verify.verify_target(self.out)

    def test_metadata_names_every_receipt_source(self):
        del self.metadata["source_sha256"]["conformance/devnet/devnet.sh"]
        self.set_metadata()
        with self.assertRaisesRegex(ValueError, "sources are not the receipt"):
            self.verify.verify_target(self.out)

    def test_metadata_artifact_hashes_hold(self):
        self.metadata["artifact_sha256"]["genesis.json"] = "0" * 64
        self.set_metadata()
        with self.assertRaisesRegex(ValueError, "artifact genesis.json"):
            self.verify.verify_target(self.out)

    def test_capture_builds_are_the_receipt_builds(self):
        build = self.read("capture/core-build.json")
        build["binary_sha256"] = "0" * 64
        self.rewrite("capture/core-build.json", build)
        with self.assertRaisesRegex(ValueError, "capture/core-build.json is not the receipt"):
            self.verify.verify_target(self.out)

    def test_devnet_names_the_target_release(self):
        meta = self.read("meta.json")
        meta["celestia_app"] = "v10.5.0"
        self.rewrite("meta.json", meta)
        with self.assertRaisesRegex(ValueError, "devnet release"):
            self.verify.verify_target(self.out)

    def test_generators_use_the_target_toolchain(self):
        path = self.out / "capture/live-tx-build-info.txt"
        text = path.read_text()
        self.rewrite("capture/live-tx-build-info.txt", text.replace(oracle.target()["go_toolchain"], "go1.0.0", 1))
        self.metadata["generator_binaries"]["live-tx"]["build_info_sha256"] = \
            hashlib.sha256((self.out / "capture/live-tx-build-info.txt").read_bytes()).hexdigest()
        self.set_metadata()
        with self.assertRaisesRegex(ValueError, "live-tx was not built with"):
            self.verify.verify_target(self.out)

    def test_generator_receipts_hold(self):
        self.metadata["generator_binaries"]["rpc-recorder"]["build_info_sha256"] = "0" * 64
        self.set_metadata()
        with self.assertRaisesRegex(ValueError, "rpc-recorder build receipt"):
            self.verify.verify_target(self.out)


# Recorders that write a new package for the target. Like the retargeted
# capture scripts, they take the release from oracle.py only.
RECORDERS = [
    "conformance/mainnet-rpc/target-node.sh",
    "conformance/mainnet-rpc/rest-boundaries/record.sh",
    "conformance/websocket-lifecycle/record.sh",
    "conformance/mainnet-rpc/comet-http-boundaries/record.sh",
    "conformance/mainnet-rpc/proxy-tls-framing/record.sh",
    "conformance/mainnet-rpc/rest-post-boundaries/record.sh",
    "conformance/node-metadata/record.sh",
    "conformance/grpc-reflection/record.sh",
    "conformance/devnet/historical-multiplexer.sh",
    "conformance/devnet/workloads/signal-upgrade.sh",
    "conformance/mainnet-rpc/live-tx/record.sh",
]


class Recorders(unittest.TestCase):
    def test_target_verifiers_leave_no_bytecode_in_retained_packages(self):
        # Retained verifiers check their exact on-disk inventory.
        retained = [HERE / "comet-http-boundaries/v10.5.0", HERE / "proxy-tls-framing/v10.5.0",
                    HERE / "persistence", HERE / "populated-governance"]
        for directory in retained:
            shutil.rmtree(directory / "__pycache__", ignore_errors=True)
        subprocess.run([sys.executable, "-c",
                        "import importlib.util,sys\n"
                        "for p,d in zip(sys.argv[1::2],sys.argv[2::2]):\n"
                        "    s=importlib.util.spec_from_file_location('m',p);m=importlib.util.module_from_spec(s);s.loader.exec_module(m)\n"
                        "    getattr(m,'verify_target',getattr(m,'verify',None))(d)\n",
                        str(COMET / "verify_target.py"), str(HERE / "v11.0.0/comet-http"),
                        str(PROXY / "verify_target.py"), str(HERE / "v11.0.0/proxy-tls-framing")], check=True)
        for directory in retained:
            self.assertFalse((directory / "__pycache__").exists(), directory)

    def test_recorders_take_the_target_from_oracle(self):
        for name in RECORDERS:
            text = (ROOT / name).read_text()
            self.assertIn("oracle", text, name)
            for literal in PINNED_LITERALS:
                self.assertNotIn(literal, text, f"{name} repeats {literal}")

    def test_recorders_bind_and_check_their_package(self):
        for name in RECORDERS[1:8]:
            text = (ROOT / name).read_text()
            self.assertIn("target_finish", text, name)
            self.assertRegex(text, r'verify(_target)?\.py"( --target)? "\$OUT"', name)

    def test_live_tx_recorder_binds_and_checks_its_fixture(self):
        text = (HERE / "live-tx/record.sh").read_text()
        self.assertIn("write-receipt --package live-tx", text)
        self.assertIn('live-tx/verify.py" --target "$OUT"', text)

    def test_websocket_recorder_names_no_default_oracle(self):
        text = (WS / "main.go").read_text()
        for literal in PINNED_LITERALS:
            self.assertNotIn(literal, text, f"main.go repeats {literal}")

    def test_recorders_parse(self):
        for name in RECORDERS:
            subprocess.run(["bash", "-n", str(ROOT / name)], check=True)


if __name__ == "__main__":
    unittest.main()
