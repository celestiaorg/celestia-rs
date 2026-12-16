"""Fresh Go v11.0.0 empty-query capture (#186) on the target oracle.

The Go v11.0.0 answers equal the retained v10.5.0 answers except for the
dynamic headers the package already excludes, so the existing Rust regression
p2p_empty_query_matches_current_go_over_reusable_http_and_websocket, which
compares Rust with those answers, also holds for the target oracle.
"""
import hashlib
import importlib.util
import json
from pathlib import Path
import unittest

HERE = Path(__file__).resolve().parents[1]
V11 = HERE / "v11.0.0"
V10_5 = HERE / "v10.5.0"
SPEC = importlib.util.spec_from_file_location("rpc_oracle_empty_query", HERE / "oracle.py")
oracle = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(oracle)
DYNAMIC_HEADERS = {"x-server-time", "date"}
CAPTURE_FIELDS = {"captured_at", "binary_sha256", "go_build_info", "capture_source_sha256"}


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def stable(value):
    """Drop capture identity fields and the dynamic HTTP headers."""
    if isinstance(value, dict):
        return {k: stable(v) for k, v in value.items() if k not in CAPTURE_FIELDS}
    if isinstance(value, list):
        if all(isinstance(item, list) and len(item) == 2 and isinstance(item[0], str) for item in value):
            return [stable(item) for item in value if item[0].lower() not in DYNAMIC_HEADERS]
        return [stable(item) for item in value]
    return value


class EmptyQueryV11(unittest.TestCase):
    def setUp(self):
        self.meta = json.loads((V11 / "empty-query-meta.json").read_text())
        self.target = oracle.target()

    def test_capture_is_bound_to_the_target_oracle(self):
        build = self.meta["build"]
        self.assertEqual(self.meta["release"], self.target["celestia_app"])
        self.assertEqual(self.meta["module_stamp"], self.target["build_stamp"])
        self.assertEqual(build["module"], self.target["build_stamp"])
        self.assertEqual(build["source_commit"], self.target["celestia_app_commit"])
        self.assertEqual(build["compiler"], f"go version {self.target['go_toolchain']} linux/amd64")
        self.assertEqual(build["build_tags"], ["ledger"])
        self.assertEqual(self.meta["sources"]["celestia_core"]["Version"], self.target["celestia_core"])
        self.assertEqual(self.meta["sources"]["celestia_core"]["Origin"]["Hash"], self.target["celestia_core_commit"])
        observed = self.meta["mainnet_release_observation"]["result"]["response"]
        self.assertEqual((observed["version"], observed["app_version"]), ("11.0.0", "11"))

    def test_artifacts_and_capture_sources_are_hash_bound(self):
        self.assertEqual(digest(V11 / "empty-query.json"), self.meta["fixture_sha256"])
        self.assertEqual(digest(V11 / "empty-query-abci.json"), self.meta["abci_fixture_sha256"])
        for name, expected in self.meta["capture_sources_sha256"].items():
            self.assertEqual(digest(V11 / "sources" / name), expected, name)
        for name in ("empty-query.json", "empty-query-abci.json"):
            capture = json.loads((V11 / name).read_text())
            self.assertEqual(capture["binary_sha256"], self.meta["binary_sha256"])

    def test_go_answers_equal_the_retained_v10_5_answers(self):
        for name in ("empty-query.json", "empty-query-abci.json"):
            new = json.loads((V11 / name).read_text())
            old = json.loads((V10_5 / name).read_text())
            self.assertNotEqual(new["binary_sha256"], old["binary_sha256"])
            self.assertEqual(stable(new), stable(old), name)


if __name__ == "__main__":
    unittest.main()
