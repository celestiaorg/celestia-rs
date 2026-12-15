"""Joined follower ledgers must cover a range with no gap and no unlinked join."""

from copy import deepcopy
import gzip
import json
from pathlib import Path
import tempfile
import unittest

import follow_receipt_join as join
from test_follow_receipt_audit import BINARY, CANDIDATE, ledger


def linked(first):
    """A ledger whose anchor is the state that ledger(first - 2) left."""
    rows = ledger(first)
    previous = ledger(first-2)[-2]["data"]
    rows[1]["data"]["anchor_block_hash"] = previous["local_block_hash"]
    rows[1]["data"]["anchor_app_hash"] = previous["local_app_hash"]
    return rows


class FollowerReceiptJoin(unittest.TestCase):
    def run_join(self, ledgers, first=1, last=4, pins=None):
        with tempfile.TemporaryDirectory() as directory:
            paths = []
            for index, rows in enumerate(ledgers):
                path = Path(directory)/f"ledger-{index}.jsonl.gz"
                data = "".join(json.dumps(row)+"\n" for row in rows).encode()
                path.write_bytes(gzip.compress(data, mtime=0))
                paths.append(path)
            return join.join(paths, "test", CANDIDATE, BINARY, first, last, pins or {})

    def test_linked_ledgers_cover_the_range(self):
        result = self.run_join([linked(3), ledger(1)])
        self.assertTrue(result["complete"])
        self.assertEqual(result["covered_ranges"], [[1, 4]])
        self.assertEqual(result["missing_ranges"], [])
        self.assertEqual(result["covered_heights"], 4)
        self.assertEqual(result["transactions"], 4)
        self.assertEqual([item["covered_range"] for item in result["ledgers"]], [[1, 2], [3, 4]])
        self.assertEqual(result["joins"], [{"height": 2, "anchor_block_hash": "02"*32,
                                            "anchor_app_hash": "cd"*32}])

    def test_gap_is_reported_and_not_complete(self):
        result = self.run_join([ledger(1)], last=4)
        self.assertFalse(result["complete"])
        self.assertEqual(result["missing_ranges"], [[3, 4]])

    def test_unlinked_join_fails(self):
        for key in ("anchor_block_hash", "anchor_app_hash"):
            rows = linked(3)
            rows[1]["data"][key] = "ef"*32
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, "does not continue"):
                self.run_join([ledger(1), rows])

    def test_overlapping_ledgers_fail(self):
        with self.assertRaisesRegex(ValueError, "overlap"):
            self.run_join([ledger(1), ledger(2)])

    def test_first_anchor_must_match_a_pin(self):
        result = self.run_join([ledger(3)], first=3, last=4, pins={2: "aa"*32})
        self.assertTrue(result["complete"])
        with self.assertRaisesRegex(ValueError, "pinned"):
            self.run_join([ledger(3)], first=3, last=4, pins={2: "bb"*32})
        with self.assertRaisesRegex(ValueError, "pinned"):
            self.run_join([ledger(3)], first=3, last=4)

    def test_interrupted_ledger_counts_only_verified_heights(self):
        rows = ledger(1)
        rows[-1]["data"]["status"] = "interrupted"
        result = self.run_join([rows], last=2)
        self.assertTrue(result["complete"])
        self.assertEqual(result["ledgers"][0]["terminal"], "interrupted")
        rows = ledger(1)[:-1]
        result = self.run_join([rows], last=2)
        self.assertEqual(result["ledgers"][0]["terminal"], None)
        self.assertEqual(result["covered_ranges"], [[1, 2]])

    def test_unverified_tail_is_covered_by_the_resumed_anchor(self):
        # The interrupted run executed height 3 but stopped before header 4
        # authenticated it; the resumed run verified it as its anchor.
        interrupted = ledger(1)
        interrupted[-1]["data"].update(status="interrupted", executed_blocks=3,
                                       last_executed_height=3, executed_transactions=3)
        resumed = ledger(4)
        resumed[1]["data"]["anchor_block_hash"] = "03"*32
        result = self.run_join([interrupted, resumed], last=5)
        self.assertTrue(result["complete"])
        self.assertEqual(result["covered_ranges"], [[1, 5]])
        self.assertEqual(result["resume_verified_heights"], [3])
        self.assertEqual(result["joins"][0]["height"], 3)
        resumed[1]["data"]["anchor_block_hash"] = "ef"*32
        with self.assertRaisesRegex(ValueError, "does not continue"):
            self.run_join([interrupted, resumed], last=5)
        # Without an unverified tail, a one-height gap stays a gap.
        resumed[1]["data"]["anchor_block_hash"] = "03"*32
        with self.assertRaisesRegex(ValueError, "not pinned"):
            self.run_join([ledger(1), resumed], last=5)

    def test_start_only_ledger_is_empty(self):
        result = self.run_join([ledger(1)[:1], ledger(1)], last=2)
        self.assertTrue(result["complete"])
        self.assertEqual(sorted(item["covered_range"] is None for item in result["ledgers"]), [False, True])

    def test_failed_run_and_empty_ledger(self):
        rows = ledger(1)
        rows[-1]["data"]["status"] = "failed"
        with self.assertRaisesRegex(ValueError, "failed"):
            self.run_join([rows], last=2)
        empty = ledger(1)[:2]
        result = self.run_join([empty, ledger(1)], last=2)
        self.assertEqual(result["ledgers"][0]["covered_range"], None)
        self.assertTrue(result["complete"])

    def test_mismatching_height_and_results_fail(self):
        rows = ledger(1)
        rows[2]["data"]["reference_app_hash"] = "e"*64
        with self.assertRaisesRegex(ValueError, "app hash differs"):
            self.run_join([rows], last=2)
        rows = ledger(1)
        rows[2]["data"]["tx_results"][0]["code"] = 99
        with self.assertRaisesRegex(ValueError, "result commitment"):
            self.run_join([rows], last=2)

    def test_identity_is_bound(self):
        rows = ledger(1)
        rows[0]["data"]["binary_sha256"] = "a"*64
        with self.assertRaisesRegex(ValueError, "identity"):
            self.run_join([rows], last=2)

    def test_truncated_line_fails(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)/"ledger.jsonl"
            path.write_text("".join(json.dumps(row)+"\n" for row in ledger(1))[:-5])
            with self.assertRaisesRegex(ValueError, "truncated"):
                join.join([path], "test", CANDIDATE, BINARY, 1, 2, {})


if __name__ == "__main__":
    unittest.main()
