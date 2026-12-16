"""Receipts of the F1.7 consensus volume run (scripts/fuzz/consensus-cloud.sh)."""

import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

HERE = Path(__file__).parent
sys.path.insert(0, str(HERE))
SPEC = importlib.util.spec_from_file_location(
    "consensus_receipt", HERE / "consensus_receipt.py"
)
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)
sys.path.pop(0)

COMMIT = "4abc8eb2" + "0" * 32
CLEAN_DONE = (
    "app version 11: 10 tx seeds, 3 amino seeds, ops [\"c_vote\"]\n"
    'CONSENSUS_GO_SEED_OUTCOMES={"c_vote":{"inputs":3,"oracle_errors":0,"fields":{}}}\n'
    'done: 1000 inputs in 12s; per op (inputs, Go accepts): {"c_vote": (1000, 640)}\n'
)
MISMATCH_DONE = (
    'done: 500 inputs in 7s; per op (inputs, Go accepts): {"c_vote": (500, 300)}\n'
    "       3  c_vote: go err:# rust ok\n"
    "       1  c_vote: go ok rust err:bad sig\n"
)
BUILD_INFO = """target/fuzzoracle/fuzzoracle-v11: go1.26.10
\tpath\tgithub.com/rootulp/celestia-rs/conformance/fuzzoracle/v11
\tdep\tgithub.com/celestiaorg/celestia-app/v11\tv11.0.0\th1:x=
\tdep\tgithub.com/cometbft/cometbft\tv1.0.1
\t=>\tgithub.com/celestiaorg/celestia-core\tv0.42.8\th1:y=
\tdep\tgithub.com/tendermint/tendermint\tv0.34.29
\t=>\tgithub.com/celestiaorg/celestia-core\tv1.55.0-tm-v0.34.35\th1:z=
"""


def meta(op="c_vote", shard=0, seed=7, iters=1000):
    return {"op": op, "shard": shard, "seed": seed, "iters": iters, "app_version": 11}


def vm(name="vm0", shards=None, commit=COMMIT, sha="ab" * 32, core="v0.42.8", clean=True):
    return {
        "schema_version": 1,
        "vm": name,
        "app_version": 11,
        "source": {"commit": commit, "clean": clean},
        "oracle": {"label": "fuzzoracle-v11", "sha256": sha, "size": 1,
                   "go": "go1.26.10", "celestia_core": core, "protobuf_go_detrand": "x"},
        "shards": shards if shards is not None else [],
    }


def shard(op="c_vote", k=0, seed=7, iters=1000, inputs=1000, status="ok", mismatches=0, sigs=()):
    return {"op": op, "shard": k, "seed": seed, "iters": iters, "inputs": inputs,
            "go_accepts": inputs // 2, "status": status, "mismatches": mismatches,
            "mismatch_signatures": list(sigs), "exit_code": 0, "seconds": 1.0}


class ParseTest(unittest.TestCase):
    def test_parses_the_done_line(self):
        run = MODULE.parse_run(CLEAN_DONE)
        self.assertEqual(run["inputs"], 1000)
        self.assertEqual(run["seconds"], 12.0)
        self.assertEqual(run["ops"], {"c_vote": {"inputs": 1000, "go_accepts": 640}})
        self.assertEqual(run["signatures"], {})

    def test_parses_mismatch_signatures(self):
        run = MODULE.parse_run(MISMATCH_DONE)
        self.assertEqual(run["signatures"], {
            "c_vote: go err:# rust ok": 3,
            "c_vote: go ok rust err:bad sig": 1,
        })

    def test_parses_the_nightly_multi_op_line(self):
        text = ('done: 3 inputs in 1s; per op (inputs, Go accepts): '
                '{"c_block": (1, 1), "c_vote": (2, 0)}\n')
        self.assertEqual(MODULE.parse_run(text)["ops"], {
            "c_block": {"inputs": 1, "go_accepts": 1},
            "c_vote": {"inputs": 2, "go_accepts": 0},
        })

    def test_no_done_line_is_none(self):
        self.assertIsNone(MODULE.parse_run("thread 'main' panicked at oracle.rs\n"))

    def test_core_version_comes_from_the_cometbft_replace(self):
        self.assertEqual(MODULE.build_identity(BUILD_INFO),
                         {"go": "go1.26.10", "celestia_core": "v0.42.8"})

    def test_core_version_missing(self):
        self.assertEqual(MODULE.build_identity("x: go1.26.10\n")["celestia_core"], None)


class ShardTest(unittest.TestCase):
    def test_clean_shard(self):
        receipt = MODULE.shard_receipt(meta(), CLEAN_DONE, 0)
        self.assertEqual(receipt["status"], "ok")
        self.assertEqual(receipt["inputs"], 1000)
        self.assertEqual(receipt["go_accepts"], 640)
        self.assertEqual(receipt["mismatches"], 0)
        self.assertEqual(receipt["seed"], 7)

    def test_mismatch_shard_counts_every_occurrence(self):
        receipt = MODULE.shard_receipt(meta(), MISMATCH_DONE, 1)
        self.assertEqual(receipt["status"], "mismatch")
        self.assertEqual(receipt["mismatches"], 4)
        self.assertEqual(len(receipt["mismatch_signatures"]), 2)

    def test_panic_is_a_crash(self):
        receipt = MODULE.shard_receipt(meta(), "thread 'main' panicked\n", 101)
        self.assertEqual(receipt["status"], "crash")
        self.assertEqual(receipt["inputs"], 0)

    def test_external_deadline_kill_is_a_timeout(self):
        # consensus-vm-run.sh kills a shard that hangs past the deadline.
        for code in (124, 137):
            receipt = MODULE.shard_receipt(meta(), "app version 11\n", code)
            self.assertEqual(receipt["status"], "timeout")
            self.assertEqual(receipt["inputs"], 0)

    def test_exit_one_without_signatures_is_a_crash(self):
        # anyhow errors (the oracle died) also exit 1.
        self.assertEqual(MODULE.shard_receipt(meta(), "Error: oracle closed\n", 1)["status"], "crash")

    def test_clean_exit_with_signatures_is_a_crash(self):
        self.assertEqual(MODULE.shard_receipt(meta(), MISMATCH_DONE, 0)["status"], "crash")

    def test_missing_exit_code(self):
        self.assertEqual(MODULE.shard_receipt(meta(), "", None)["status"], "missing")

    def test_skipped_shard(self):
        receipt = MODULE.shard_receipt(meta(), "", None, skipped=True)
        self.assertEqual(receipt["status"], "skipped")
        self.assertEqual(receipt["inputs"], 0)

    def test_other_op_in_the_output_is_invalid(self):
        with self.assertRaises(ValueError):
            MODULE.shard_receipt(meta(op="c_block"), CLEAN_DONE, 0)


class AggregateTest(unittest.TestCase):
    OPS = ["c_vote", "c_block"]

    def full(self, **kw):
        return [
            vm("vm0", [shard("c_vote", 0, 1, 500, 500), shard("c_block", 0, 3, 500, 500)], **kw),
            vm("vm1", [shard("c_vote", 1, 2, 500, 500), shard("c_block", 1, 4, 500, 500)], **kw),
        ]

    def test_sums_shards_and_qualifies(self):
        agg = MODULE.aggregate(self.full(), 1000, self.OPS, "v0.42.8", COMMIT)
        self.assertTrue(agg["qualified"], agg["reasons"])
        vote = agg["ops"]["c_vote"]
        self.assertEqual(vote["inputs"], 1000)
        self.assertEqual(vote["go_accepts"], 500)
        self.assertEqual(vote["seeds"], [1, 2])
        self.assertEqual(vote["shards"], 2)
        self.assertTrue(vote["reached"])
        self.assertEqual(agg["source_commit"], COMMIT)
        self.assertEqual(agg["oracle"]["celestia_core"], "v0.42.8")
        self.assertEqual(agg["target_inputs_per_op"], 1000)

    def test_below_target(self):
        agg = MODULE.aggregate(self.full(), 1001, self.OPS, "v0.42.8", COMMIT)
        self.assertFalse(agg["qualified"])
        self.assertFalse(agg["ops"]["c_vote"]["reached"])

    def test_a_mismatch_fails_its_op(self):
        receipts = self.full()
        receipts[1]["shards"][0] = shard("c_vote", 1, 2, 500, 500, "mismatch", 2, ["c_vote: x"])
        agg = MODULE.aggregate(receipts, 1000, self.OPS, "v0.42.8", COMMIT)
        self.assertFalse(agg["qualified"])
        self.assertEqual(agg["ops"]["c_vote"]["mismatches"], 2)
        self.assertEqual(agg["ops"]["c_vote"]["mismatch_signatures"], ["c_vote: x"])
        self.assertFalse(agg["ops"]["c_vote"]["reached"])
        self.assertTrue(agg["ops"]["c_block"]["reached"])

    def test_a_crash_fails_its_op_even_with_enough_inputs(self):
        receipts = self.full()
        receipts[0]["shards"].append(shard("c_vote", 2, 9, 500, 0, "crash"))
        agg = MODULE.aggregate(receipts, 1000, self.OPS, "v0.42.8", COMMIT)
        self.assertEqual(agg["ops"]["c_vote"]["crashes"], 1)
        self.assertFalse(agg["ops"]["c_vote"]["reached"])

    def test_a_timeout_fails_its_op_even_with_enough_inputs(self):
        receipts = self.full()
        receipts[0]["shards"].append(shard("c_vote", 2, 9, 500, 0, "timeout"))
        vote = MODULE.aggregate(receipts, 1000, self.OPS, "v0.42.8", COMMIT)["ops"]["c_vote"]
        self.assertEqual(vote["timeouts"], 1)
        self.assertFalse(vote["reached"])

    def test_skipped_and_missing_shards_are_counted(self):
        receipts = self.full()
        receipts[0]["shards"].append(shard("c_vote", 2, 9, 500, 0, "skipped"))
        receipts[0]["shards"].append(shard("c_vote", 3, 10, 500, 0, "missing"))
        vote = MODULE.aggregate(receipts, 1000, self.OPS, "v0.42.8", COMMIT)["ops"]["c_vote"]
        self.assertEqual(vote["incomplete_shards"], 2)
        self.assertTrue(vote["reached"])

    def test_missing_op(self):
        agg = MODULE.aggregate(self.full(), 1000, self.OPS + ["c_prop"], "v0.42.8", COMMIT)
        self.assertFalse(agg["qualified"])
        self.assertFalse(agg["ops"]["c_prop"]["reached"])
        self.assertEqual(agg["ops"]["c_prop"]["inputs"], 0)

    def test_wrong_core(self):
        agg = MODULE.aggregate(self.full(core="v0.42.3"), 1000, self.OPS, "v0.42.8", COMMIT)
        self.assertFalse(agg["qualified"])
        self.assertTrue(any("v0.42.3" in r for r in agg["reasons"]))

    def test_oracles_must_be_identical(self):
        receipts = self.full()
        receipts[1]["oracle"]["sha256"] = "cd" * 32
        agg = MODULE.aggregate(receipts, 1000, self.OPS, "v0.42.8", COMMIT)
        self.assertFalse(agg["qualified"])
        self.assertTrue(any("oracle" in r for r in agg["reasons"]))

    def test_commits_must_match(self):
        receipts = self.full()
        receipts[1]["source"]["commit"] = "f" * 40
        self.assertFalse(MODULE.aggregate(receipts, 1000, self.OPS, "v0.42.8", COMMIT)["qualified"])
        self.assertFalse(MODULE.aggregate(self.full(), 1000, self.OPS, "v0.42.8", "e" * 40)["qualified"])

    def test_dirty_source(self):
        agg = MODULE.aggregate(self.full(clean=False), 1000, self.OPS, "v0.42.8", COMMIT)
        self.assertFalse(agg["qualified"])

    def test_a_repeated_seed_is_invalid(self):
        receipts = self.full()
        receipts[1]["shards"][0]["seed"] = 1
        with self.assertRaises(ValueError):
            MODULE.aggregate(receipts, 1000, self.OPS, "v0.42.8", COMMIT)

    def test_a_repeated_shard_is_invalid(self):
        # The same receipt collected twice must not count twice.
        with self.assertRaises(ValueError):
            MODULE.aggregate(self.full() + self.full()[:1], 1000, self.OPS, "v0.42.8", COMMIT)

    def test_unknown_op_is_invalid(self):
        receipts = self.full()
        receipts[0]["shards"].append(shard("c_nope", 0, 11))
        with self.assertRaises(ValueError):
            MODULE.aggregate(receipts, 1000, self.OPS, "v0.42.8", COMMIT)

    def test_no_receipts_is_invalid(self):
        with self.assertRaises(ValueError):
            MODULE.aggregate([], 1000, self.OPS, "v0.42.8", COMMIT)

    def test_markdown_has_one_row_per_op(self):
        agg = MODULE.aggregate(self.full(), 1000, self.OPS, "v0.42.8", COMMIT)
        text = MODULE.markdown(agg)
        self.assertIn("| `c_vote` | 1000 | 1000 | 500 | 0 | 0 | 2 | yes |", text)
        self.assertIn("v0.42.8", text)
        self.assertIn(COMMIT, text)
        self.assertIn("qualified: yes", text)


class CommandLineTest(unittest.TestCase):
    def run_tool(self, *args):
        return subprocess.run([sys.executable, str(HERE / "consensus_receipt.py"), *args],
                              capture_output=True, text=True, check=False)

    def make_run_dir(self, root):
        shards = root / "shards"
        for name, m, err, code in [
            ("c_vote-0", meta(), CLEAN_DONE, "0"),
            ("c_vote-1", meta(shard=1, seed=8), "", None),
        ]:
            d = shards / name
            d.mkdir(parents=True)
            (d / "meta.json").write_text(json.dumps(m))
            (d / "err").write_text(err)
            if code is not None:
                (d / "exit").write_text(code + "\n")
            else:
                (d / "skipped").write_text("deadline\n")
        oracle = root / "fuzzoracle-v11"
        oracle.write_bytes(b"\0" * 2048)
        (root / "build-info.txt").write_text(BUILD_INFO)
        return oracle

    def test_vm_then_aggregate(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            oracle = self.make_run_dir(root)
            done = self.run_tool("vm", "--vm", "vm0", "--run-dir", str(root), "--oracle", str(oracle),
                                 "--build-info", str(root / "build-info.txt"), "--commit", COMMIT,
                                 "--clean", "--app-version", "11", "--out", str(root / "receipt.json"))
            self.assertEqual(done.returncode, 0, done.stderr)
            receipt = json.loads((root / "receipt.json").read_text())
            self.assertEqual(receipt["oracle"]["celestia_core"], "v0.42.8")
            self.assertEqual(len(receipt["oracle"]["sha256"]), 64)
            self.assertEqual(sorted(s["status"] for s in receipt["shards"]), ["ok", "skipped"])

            agg = self.run_tool("aggregate", "--target", "1000", "--ops", "c_vote",
                                "--expect-core", "v0.42.8", "--expect-commit", COMMIT,
                                "--out-json", str(root / "agg.json"), "--out-md", str(root / "agg.md"),
                                str(root / "receipt.json"))
            self.assertEqual(agg.returncode, 0, agg.stderr + agg.stdout)
            self.assertTrue(json.loads((root / "agg.json").read_text())["qualified"])
            self.assertIn("`c_vote`", (root / "agg.md").read_text())

            short = self.run_tool("aggregate", "--target", "1001", "--ops", "c_vote",
                                  "--expect-core", "v0.42.8", str(root / "receipt.json"))
            self.assertEqual(short.returncode, 1)
            self.assertIn("qualified: no", short.stdout)

    def test_aggregate_rejects_bad_input(self):
        with tempfile.TemporaryDirectory() as folder:
            bad = Path(folder) / "r.json"
            bad.write_text("{}")
            done = self.run_tool("aggregate", "--target", "1", "--ops", "c_vote",
                                 "--expect-core", "v0.42.8", str(bad))
            self.assertEqual(done.returncode, 2)


if __name__ == "__main__":
    unittest.main()
