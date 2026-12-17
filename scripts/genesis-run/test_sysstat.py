"""Tests for sysstat.py: the 5-minute machine and block sync figures.

Run with: python3 -m unittest discover -s scripts/genesis-run -p 'test_*.py' -v
"""
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import sysstat  # noqa: E402

RATE = ("2026-12-17T16:00:00Z INFO celestia_blocksync::reactor: Block Sync Rate height=860000 "
        "max_peer_height=16900000 blocks_per_s=26.5 block_id_ms=0.1 window_s=3.8 "
        "window_wait_ms=2.5 window_apply_ms=30.25 window_save_ms=1.5 window_save_async_ms=0.5 "
        "window_lookahead_ms=0.7 window_verify_data_ms=0.2 pending=40 requesters=40 peers=11 serving_peers=3\n")


class SysstatTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.d = tmp.name
        self.proc = os.path.join(self.d, "proc")
        os.makedirs(os.path.join(self.proc, "net"))
        os.makedirs(os.path.join(self.proc, "123"))
        self.home = os.path.join(self.d, "home")
        # The Rust node's names: <name>.<backend> (kvdb BackendKind::db_path).
        os.makedirs(os.path.join(self.home, "data", "application.rocksdb"))
        with open(os.path.join(self.home, "data", "application.rocksdb", "000001.sst"), "wb") as f:
            f.write(b"x" * 2_000_000)
        self.log = os.path.join(self.d, "node.log")
        with open(self.log, "w") as f:
            f.write("INFO synced block height=1\n" + RATE + "INFO synced block height=860001\n")
        self.write(0)

    def write(self, t):
        """Counters at sample t: per sample, 100 jiffies of which user 50,
        system 10, iowait 20, idle 20; 2048 sectors read and 4096 written;
        1 MB received and 2 MB sent."""
        def put(name, text):
            with open(os.path.join(self.proc, name), "w") as f:
                f.write(text)
        put("stat", f"cpu  {50 * t} 0 {10 * t} {20 * t} {20 * t} 0 0 0 0 0\ncpu0 0 0 0 0 0 0 0 0 0 0\n")
        put("loadavg", "3.50 2.00 1.00 1/100 123\n")
        put("meminfo", "MemTotal: 61000000 kB\nMemAvailable: 30720000 kB\n")
        # md0 is the RAID 0 of the two NVMe disks: their sectors are md0's.
        put("diskstats", f" 259 0 nvme0n1 1 0 {1024 * t} 0 1 0 {2048 * t} 0 0 0 0\n"
                         f" 259 1 nvme1n1 1 0 {1024 * t} 0 1 0 {2048 * t} 0 0 0 0\n"
                         f"   9 0 md0 1 0 {2048 * t} 0 1 0 {4096 * t} 0 0 0 0\n"
                         f"   7 0 loop0 1 0 999999 0 1 0 999999 0 0 0 0\n")
        put("net/dev", "Inter-|\n face |\n  lo: 999 0 0 0 0 0 0 0 999 0 0 0 0 0 0 0\n"
                       f"ens4: {1000000 * t} 0 0 0 0 0 0 0 {2000000 * t} 0 0 0 0 0 0 0\n")
        put("123/status", "Name:\tcelestia-rs\nVmRSS:\t 2048000 kB\n")

    def sample(self, now):
        return sysstat.sample(os.path.join(self.d, "state.json"), now, proc=self.proc,
                              data=self.d, home=self.home, log=self.log, pid=123)

    def test_the_first_sample_has_no_rates_then_deltas_follow(self):
        first = self.sample(1000)
        self.assertEqual(first["cpu_user_pct"], "?")
        self.write(1)
        row = self.sample(1300)
        self.assertEqual(row["cpu_user_pct"], 50.0)
        self.assertEqual(row["cpu_sys_pct"], 10.0)
        self.assertEqual(row["iowait_pct"], 20.0)
        self.assertEqual(row["disk_read_mb_s"], round(2048 * 512 / 1e6 / 300, 3))
        self.assertEqual(row["disk_write_mb_s"], round(4096 * 512 / 1e6 / 300, 3))
        self.assertEqual(row["net_rx_mb_s"], round(1 / 300, 3))
        self.assertEqual(row["node_rss_mb"], 2000)
        self.assertEqual(row["mem_avail_mb"], 30000)
        self.assertEqual(row["load1"], 3.5)
        self.assertEqual(row["app_db_mb"], 2)

    def test_the_last_block_sync_rate_line_is_split_into_fields(self):
        row = self.sample(1000)
        self.assertEqual(row["height"], "860000")
        self.assertEqual(row["window_wait_ms"], "2.5")
        self.assertEqual(row["window_apply_ms"], "30.25")
        self.assertEqual(row["serving_peers"], "3")

    def test_rows_append_under_one_header(self):
        out = os.path.join(self.d, "sys.tsv")
        sysstat.append(out, self.sample(1000))
        self.write(1)
        sysstat.append(out, self.sample(1300))
        with open(out) as f:
            lines = f.read().splitlines()
        self.assertEqual(len(lines), 3)
        self.assertEqual(lines[0].split("\t"), sysstat.FIELDS)


if __name__ == "__main__":
    unittest.main()
