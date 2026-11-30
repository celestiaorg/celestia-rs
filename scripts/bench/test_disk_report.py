import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).parent))
import disk_report  # noqa: E402

MIB = 1024 ** 2


def du(entries):
    return [{"path": path, "alloc_B": size * MIB, "apparent_B": size * MIB - 1} for path, size in entries.items()]


def summary(role, arm, app, block, extra=None, c_height=300, verified=True):
    ext = "db" if role == "go" else "rocksdb"
    entries = {
        "home": app + block + 10 + (extra or {}).get("home/bin", 0),
        "home/config": 1,
        "home/data": app + block + 9,
        f"home/data/application.{ext}": app,
        f"home/data/blockstore.{ext}": block,
        f"home/data/state.{ext}": 5,
        "home/data/cs.wal": 4,
    }
    entries.update(extra or {})
    compacted = {"ok": True, "seconds": 9, "du": du({**entries, f"home/data/application.{ext}": app - 2, "home": entries["home"] - 2})}
    cps = [
        {"name": "a", "height": 100, "verified": True, "earliest_block": 101, "du": du(entries), "compacted": None,
         "app_versions": {"earliest": 100, "latest": 103}},
        {"name": "b", "height": 200, "verified": True, "earliest_block": 101, "du": du(entries), "compacted": None},
        {"name": "c", "height": c_height, "verified": verified, "earliest_block": 150, "du": du(entries), "compacted": compacted,
         "app_versions": {"earliest": 200, "latest": 303}},
    ]
    return {"role": role, "campaign": "disk", "outcome": "ok", "snapshot": "100", "bin_sha": role * 3,
            "disk": {"arm": arm, "node_start_epoch": 10, "bin_inside_home": role == "go", "checkpoints": cps}}


def write_run(root, run, pairs):
    """pairs: {pair: {arm: {role: summary}}}"""
    lines = []
    for pair, arms in pairs.items():
        for arm, sides in arms.items():
            for role, data in sides.items():
                d = root / f"bench-disk-{run}-p{pair}-{arm}-{role}"
                d.mkdir(parents=True)
                (d / "summary.json").write_text(json.dumps(data))
            lines.append(f"pair p{pair} {arm}: " + ("go only" if arm == "nofastnode" else "a=valid b=valid c=valid"))
    (root / "pairs.txt").write_text("\n".join(lines) + "\n")


class DiskReportTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name) / "7"
        go_bin = {"home/bin": 50, "home/bin/v10.0.0": 50}
        write_run(self.root, 7, {
            1: {"custom": {"go": summary("go", "custom", 100, 40, go_bin), "rs": summary("rs", "custom", 60, 20)},
                "nofastnode": {"go": summary("go", "nofastnode", 70, 40, go_bin)}},
            2: {"custom": {"go": summary("go", "custom", 120, 40, go_bin), "rs": summary("rs", "custom", 60, 30)}},
            3: {"custom": {"go": summary("go", "custom", 300, 40, go_bin, c_height=301), "rs": summary("rs", "custom", 60, 20)}},
        })
        lines = (self.root / "pairs.txt").read_text().replace(
            "pair p3 custom: a=valid b=valid c=valid", "pair p3 custom: a=valid b=valid c=discard:different_heights:rs=300,go=301")
        (self.root / "pairs.txt").write_text(lines)

    def tearDown(self):
        self.tmp.cleanup()

    def test_component_names_are_shared(self):
        self.assertEqual(disk_report.component("home/data/application.db"), "Application DB")
        self.assertEqual(disk_report.component("home/data/application.rocksdb"), "Application DB")
        self.assertEqual(disk_report.component("home/data/blockstore.rocksdb"), "Block store")
        self.assertEqual(disk_report.component("home/data/cs.wal"), "Consensus WAL")
        self.assertEqual(disk_report.component("home/bin"), "Embedded binaries (`bin`)")
        self.assertEqual(disk_report.component("home/data/tx-inbox"), "Other: `data/tx-inbox`")
        self.assertIsNone(disk_report.component("home/bin/v10.0.0"))
        self.assertIsNone(disk_report.component("home/data"))

    def test_table_has_each_valid_pair_and_the_median(self):
        text = disk_report.render([self.root])
        section = text.split("### Checkpoint c, `custom`")[1].split("###")[0]
        # p3 is not valid at c: only p1 and p2 enter the table.
        self.assertIn("| Component | Go `7` p1 | rs `7` p1 | Go `7` p2 | rs `7` p2 | Go median | rs median | rs / Go |", section)
        self.assertIn("| Application DB | 100.0 | 60.0 | 120.0 | 60.0 | 110.0 | 60.0 | 0.55 |", section)
        self.assertIn("| Embedded binaries (`bin`) | 50.0 | 0.0 | 50.0 | 0.0 | 50.0 | 0.0 | 0.00 |", section)
        self.assertIn("| **Node home** | 200.0 | 90.0 | 220.0 | 100.0 | 210.0 | 95.0 | 0.45 |", section)
        self.assertIn("| **Node home without `bin`** | 150.0 | 90.0 | 170.0 | 100.0 | 160.0 | 95.0 | 0.59 |", section)

    def test_checkpoint_a_keeps_all_three_pairs(self):
        section = disk_report.render([self.root]).split("### Checkpoint a, `custom`")[1].split("###")[0]
        self.assertIn("Go `7` p3", section)

    def test_compacted_table(self):
        text = disk_report.render([self.root])
        section = text.split("### Checkpoint c after compaction, `custom`")[1].split("###")[0]
        self.assertIn("| Application DB | 98.0 | 58.0 | 118.0 | 58.0 | 108.0 | 58.0 | 0.54 |", section)

    def test_fast_node_table(self):
        text = disk_report.render([self.root])
        section = text.split("### Go fast-node index")[1].split("###")[0]
        self.assertIn("| c | `7` p1 | 100.0 | 70.0 | 30.0 | 30% |", section)

    def test_verdicts_and_ranges_are_listed(self):
        text = disk_report.render([self.root])
        self.assertIn("| `7` | p3 | custom | a=valid b=valid c=discard:different_heights:rs=300,go=301 |", text)
        self.assertIn("| c | `7` p1 | 300 | 150 to 300 | 200 to 303 | 150 to 300 | 200 to 303 |", text)

    def test_bin_location_is_stated(self):
        self.assertIn("inside the node home on every Go node", disk_report.render([self.root]))

    def test_medians_json(self):
        data = disk_report.medians([self.root])
        self.assertEqual(data["custom"]["c"]["pairs"], 2)
        self.assertEqual(data["custom"]["c"]["home"], {"go": 210 * MIB, "rs": 95 * MIB})
        self.assertEqual(data["custom"]["c"]["home_without_bin"], {"go": 160 * MIB, "rs": 95 * MIB})


if __name__ == "__main__":
    unittest.main()
