"""The soak keeps the log line of each signing refusal, not only a count."""

import contextlib
import io
import json
import os
import tempfile
import threading
import types
import unittest

import soak

REFUSED_VOTE = (
    "\x1b[2m2026-12-26T23:43:51.448622Z\x1b[0m \x1b[31mERROR\x1b[0m consensus::state: "
    "failed signing vote height=39 round=0 err=error signing vote: conflicting data\n"
)
OTHER_ERROR = "2026-12-26T23:43:52.000000Z ERROR consensus::state: unrelated height=40\n"


class SignRefusals(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        run = soak.Soak.__new__(soak.Soak)
        run.a = types.SimpleNamespace(strict_sign=False)
        run.dir = self.directory.name
        run.t0 = soak.now()
        run.max_height = 41
        run.metrics = {"sign_refusals": {}}
        run.failures = []
        run.log_hits = {}
        run.events = io.StringIO()
        run.ev_lock = threading.Lock()
        os.mkdir(f"{run.dir}/n3")
        run.nodes = [types.SimpleNamespace(i=3, kind="rs", home=f"{run.dir}/n3", log_off=0)]
        self.run_ = run

    def scan(self, text):
        with open(f"{self.run_.dir}/n3/node.log", "a") as log:
            log.write(text)
        with contextlib.redirect_stdout(io.StringIO()):
            self.run_.scan_logs()

    def events(self):
        events = [json.loads(line) for line in self.run_.events.getvalue().splitlines()]
        return [event for event in events if event["ev"] == "sign-refusal"]

    def test_a_refusal_reaches_events_log_with_its_line(self):
        self.scan(REFUSED_VOTE + OTHER_ERROR)
        self.assertEqual(self.run_.metrics["sign_refusals"], {"n3 vote: conflicting data": 1})
        [event] = self.events()
        self.assertEqual((event["node"], event["node_kind"]), (3, "rs"))
        self.assertEqual(event["refusal"], "vote: conflicting data")
        self.assertEqual(event["line"], soak.ANSI.sub("", REFUSED_VOTE).strip())
        # A second scan does not read the same line again.
        self.scan(OTHER_ERROR)
        self.assertEqual(len(self.events()), 1)

    def test_the_report_keeps_a_bounded_number_of_lines(self):
        extra = 5
        self.scan(REFUSED_VOTE * (soak.SIGN_REFUSAL_LINES_MAX + extra))
        lines = self.run_.metrics["sign_refusal_lines"]
        self.assertEqual(len(lines), soak.SIGN_REFUSAL_LINES_MAX)
        self.assertEqual(len(self.events()), soak.SIGN_REFUSAL_LINES_MAX + extra)

    def test_the_report_lists_the_lines(self):
        self.scan(REFUSED_VOTE)
        run = self.run_
        run.blocks = {"txs": 0, "max_bytes": 0, "over_8mb": 0}
        run.proposed, run.nodes, run.stalls, run.segment = {}, [], [], 1
        for name in ("bank", "pfb", "staking", "gov", "authz", "feegrant", "hyperlane", "utf8",
                     "precommit_stop", "wal", "disk", "rss"):
            run.metrics[name] = {}
        run.metrics["chaos"], run.metrics["valset"] = [], []
        run.write_report(final=True)
        with open(f"{run.dir}/report.md") as report:
            text = report.read()
        section = text.split("## Signing refusals", 1)[1].split("\n## ", 1)[0]
        self.assertIn("2026-12-26T23:43:51.448622Z", section)
        self.assertIn("height=39", section)


if __name__ == "__main__":
    unittest.main()
