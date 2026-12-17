"""Unit tests for report.py: each pass criterion fails on its own.

Run with: python3 -m unittest discover -s scripts/genesis-run -p 'test_*.py' -v
"""
import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import report  # noqa: E402
from watcher import is_spot  # noqa: E402

TOP = 2500  # a small chain
UPGRADE = 1200  # stands in for the mainnet upgrade heights


class ReportTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.run = self.tmp.name
        os.makedirs(os.path.join(self.run, "logs"))
        self.write_passing_run()

    def write(self, name, lines):
        with open(os.path.join(self.run, name), "w") as f:
            f.write("".join(line + "\n" for line in lines))

    def write_passing_run(self):
        ok = [f"{h}\tarchive\tB\tB\tA\tA\tok\tt" for h in range(1, TOP + 1)]
        ok += [f"{h}\tspot-public\tB\tB\tA\tA\tok\tt" for h in range(1, TOP + 1) if is_spot(h)]
        self.write("checks-00.tsv", ok)
        self.write("exec.tsv", [f"{TOP - 1}\tA\tA\tok\tt"])
        with open(os.path.join(self.run, "state.json"), "w") as f:
            json.dump({"next": TOP + 1, "open": [], "spot_open": []}, f)
        # catching up, then 24 h at the tip with 5-minute samples
        rows = [f"{t}\t{t // 3}\ttrue\t10\t{TOP}" for t in range(0, 3000, 300)]
        start = 3000
        rows += [f"{start + i * 300}\t{TOP - 288 + i}\tfalse\t10\t{TOP - 288 + i + 1}" for i in range(289)]
        self.write("heights.tsv", rows)
        self.write("starts.tsv", ["0\tabc123\tfirst start"])
        self.write("logs/node.log", ["INFO block sync finished height=1 blocks_synced=1 reason=CaughtUp",
                                     "INFO Time to switch to consensus reactor! height=2"])

    def judge(self):
        return report.judge(self.run, upgrades=[UPGRADE])

    def test_a_complete_run_passes(self):
        res = self.judge()
        self.assertTrue(res["pass"], res)

    def test_an_unchecked_height_fails_coverage(self):
        rows = report.read_tsv(os.path.join(self.run, "checks-00.tsv"))
        self.write("checks-00.tsv", ["\t".join(r) for r in rows if not (r[0] == "500" and r[1] == "archive")])
        res = self.judge()
        self.assertFalse(res["coverage"]["pass"])
        self.assertEqual(res["coverage"]["first_unchecked"], [500])
        self.assertFalse(res["pass"])

    def test_an_open_gap_fails_coverage(self):
        with open(os.path.join(self.run, "state.json"), "w") as f:
            json.dump({"next": TOP + 1, "open": [], "spot_open": [1000]}, f)
        self.assertFalse(self.judge()["coverage"]["pass"])

    def test_a_mismatch_fails(self):
        with open(os.path.join(self.run, "checks-00.tsv"), "a") as f:
            f.write("7\tpublic\tB\tC\tA\tA\tMISMATCH\tt\n")
        self.assertFalse(self.judge()["no-mismatch"]["pass"])

    def test_no_switch_line_fails(self):
        self.write("logs/node.log", ["INFO block sync finished height=1"])
        self.assertFalse(self.judge()["switch"]["pass"])

    def test_block_sync_that_stopped_instead_of_catching_up_fails(self):
        self.write("logs/node.log", ["INFO block sync finished height=1 blocks_synced=1 reason=Stopped",
                                     "INFO Time to switch to consensus reactor! height=2"])
        self.assertFalse(self.judge()["switch"]["pass"])

    def test_an_open_capture_gap_fails_coverage(self):
        with open(os.path.join(self.run, "state.json"), "w") as f:
            json.dump({"next": TOP + 1, "open": [], "spot_open": [], "capture_open": [9]}, f)
        self.assertFalse(self.judge()["coverage"]["pass"])

    def test_switch_lines_kept_in_switch_log_count_without_the_node_log(self):
        # The bucket copy has no logs/ (too large); sample.sh keeps the
        # switch lines in switch.log.
        os.remove(os.path.join(self.run, "logs", "node.log"))
        self.write("switch.log", ["INFO block sync finished height=1 blocks_synced=1 reason=CaughtUp",
                                  "INFO Time to switch to consensus reactor! height=2"])
        self.assertTrue(self.judge()["switch"]["pass"])

    def test_a_height_that_goes_down_fails(self):
        rows = report.read_tsv(os.path.join(self.run, "heights.tsv"))
        rows[5][1] = "1"
        self.write("heights.tsv", ["\t".join(r) for r in rows])
        self.assertFalse(self.judge()["no-rollback"]["pass"])

    def test_two_builds_fail(self):
        self.write("starts.tsv", ["0\tabc123\tfirst start", "10\tdef456\trestart after a VM stop"])
        self.assertFalse(self.judge()["one-build"]["pass"])

    def test_a_lag_above_three_fails_the_follow(self):
        rows = report.read_tsv(os.path.join(self.run, "heights.tsv"))
        rows[-5][4] = str(int(rows[-5][1]) + 4)
        self.write("heights.tsv", ["\t".join(r) for r in rows])
        self.assertFalse(self.judge()["follow-24h"]["pass"])

    def test_less_than_24_hours_fails_the_follow(self):
        rows = report.read_tsv(os.path.join(self.run, "heights.tsv"))
        self.write("heights.tsv", ["\t".join(r) for r in rows[:-20]])
        self.assertFalse(self.judge()["follow-24h"]["pass"])

    def test_an_upgrade_not_crossed_fails(self):
        self.assertFalse(report.judge(self.run, upgrades=[UPGRADE, TOP + 5])["upgrades"]["pass"])

    def test_a_long_sample_gap_fails_the_follow(self):
        rows = report.read_tsv(os.path.join(self.run, "heights.tsv"))
        del rows[100:103]
        self.write("heights.tsv", ["\t".join(r) for r in rows])
        self.assertFalse(self.judge()["follow-24h"]["pass"])


if __name__ == "__main__":
    unittest.main()
