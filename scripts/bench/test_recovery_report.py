"""The recovery report turns a collected recovery run into per-phase tables."""

import json
from pathlib import Path
import tempfile
import unittest

import recovery_report

GIB = 1024 ** 3


def summary(role, sync_tip_s, discovery_s, restore_s, sync_mem_gib, catchup_tip_s, blocks, catchup_rss_gib, cpu_s):
    return {
        "role": role, "campaign": "recovery", "outcome": "ok",
        "host": {"machine_type": "n2-highcpu-32", "cpu_model": "Intel Xeon", "vcpus": "32",
                 "mem_KiB": "32000000", "disk_layout": "nvme-raid0:4", "gfni": True, "sha_ni": True},
        "recovery": {
            "schedule": {"start_at": 1795002700, "halt_height": 16207400, "restart_at": 1795010800, "check_height": 16208000},
            "sync": {"start_epoch": 1795002700, "tip_s": sync_tip_s, "tip_h": 16206000, "snapshot": 16205000,
                     "discovery_s": discovery_s, "restore_s": restore_s, "mem_peak_B": int(sync_mem_gib * GIB),
                     "rss_peak_KiB": int(sync_mem_gib * GIB / 2048), "cpu_usec": int(cpu_s * 1e6)},
            "at_tip": {"final_app_height": 16207400, "halted_epoch": 1795007000},
            "catchup": {"start_epoch": 1795010800, "tip_s": catchup_tip_s, "tip_h": 16207400 + blocks, "from_height": 16207400,
                        "blocks": blocks, "blocks_per_s": round(blocks / catchup_tip_s, 2),
                        "mem_peak_B": int(2 * catchup_rss_gib * GIB), "rss_peak_KiB": int(catchup_rss_gib * GIB / 1024),
                        "cpu_usec": int(cpu_s * 1e6 / 2),
                        "check": {"height": 16208000, "match": True}},
        },
    }


ALL_VALID = "sync=valid at_tip=valid downtime=valid catchup=valid"


class RecoveryReportTest(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        pairs = {1: ((300, 60, 90, 2, 120, 1200, 1, 600), (1500, 120, 900, 8, 600, 1200, 4, 1800)),
                 2: ((360, 120, 120, 3, 240, 1260, 2, 660), (1200, 60, 960, 9, 300, 1260, 6, 2400)),
                 3: ((330, 60, 90, 2, 100, 1250, 1, 600), (1400, 60, 900, 8, 500, 1250, 5, 1800))}
        for p, (rs, go) in pairs.items():
            self.write(f"bench-recovery-7-p{p}-rs", summary("rs", *rs))
            self.write(f"bench-recovery-7-p{p}-go", summary("go", *go))
        (self.root/"pairs.txt").write_text(
            f"pair p1: {ALL_VALID}\n"
            f"pair p2: {ALL_VALID}\n"
            "pair p3: sync=discard:different_snapshots at_tip=valid downtime=valid catchup=valid\n")

    def write(self, vm, data):
        (self.root/vm).mkdir()
        (self.root/vm/"summary.json").write_text(json.dumps(data))

    def test_sync_table_has_valid_sync_pairs_and_the_median(self):
        out = recovery_report.render(self.root)
        self.assertIn("| Time to verified tip (min) | p1 | 25.0 | 5.0 | 0.20 |", out)
        self.assertIn("| Snapshot discovery (min) | p2 | 1.0 | 2.0 | 2.00 |", out)
        self.assertIn("| Snapshot restore (min) | p1 | 15.0 | 1.5 | 0.10 |", out)
        self.assertIn("| Peak cgroup memory (GiB) | p2 | 9.00 | 3.00 | 0.33 |", out)
        # Pair 3 restored different snapshots: not in the sync medians.
        self.assertIn("| Time to verified tip (min) | median | 22.5 | 5.5 | 0.24 |", out)

    def test_catchup_table_keeps_pairs_whose_sync_was_discarded(self):
        out = recovery_report.render(self.root)
        catchup = out.split("## Catch-up")[1]
        self.assertIn("| Time to verified tip (min) | p3 | 8.3 | 1.7 | 0.20 |", catchup)
        self.assertIn("| Catch-up speed (blocks/s) | p1 | 2.0 | 10.0 | 5.00 |", catchup)
        self.assertIn("| Peak process RSS (GiB) | p2 | 6.00 | 2.00 | 0.33 |", catchup)
        self.assertIn("| CPU time (min) | p1 | 15.0 | 5.0 | 0.33 |", catchup)
        # Medians over pairs 1, 2 and 3.
        self.assertIn("| Time to verified tip (min) | median | 8.3 | 2.0 | 0.24 |", catchup)

    def test_verdicts_and_host_are_listed(self):
        out = recovery_report.render(self.root)
        self.assertIn("p3: sync=discard:different_snapshots", out)
        self.assertIn("n2-highcpu-32", out)
        self.assertIn("halt height 16207400", out)
        self.assertIn("downtime 63 min", out)

    def test_no_valid_phase(self):
        (self.root/"pairs.txt").write_text("pair p1: sync=discard:missing at_tip=discard:not_at_tip_before_halt:go "
                                           "downtime=discard:previous_phase catchup=discard:previous_phase\n")
        out = recovery_report.render(self.root)
        self.assertIn("No pair with a valid sync phase.", out)
        self.assertIn("No pair with a valid catchup phase.", out)


if __name__ == "__main__":
    unittest.main()
