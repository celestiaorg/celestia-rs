"""wait_converged: a node left in the commit step (#1027 soak item).

celestia-core v0.42.3 can leave a node in the commit step without the
committed block's parts (conformance/devnet/latency-stall.sh). In the
default profile the soak records that as known for Go nodes and reconnects
them; a Rust node left behind still fails the run.
"""

import types
import unittest
from unittest.mock import patch

import soak


class Clock:
    def __init__(self):
        self.t = 1000.0

    def now(self):
        return self.t

    def sleep(self, s):
        self.t += s


class ConvergeTests(unittest.TestCase):
    def setUp(self):
        self.clock = Clock()
        self.run = soak.Soak.__new__(soak.Soak)
        self.run.n = 3
        self.run.t0 = self.clock.t
        self.run.stop = types.SimpleNamespace(is_set=lambda: False)
        self.run.control = {"cut": [], "delay_ms": {}}
        self.run.write_control = lambda: None
        self.run.metrics = {}
        self.events = []
        self.run.event = lambda ev, **kw: self.events.append((ev, kw))
        self.failures = []
        self.run.fail = self.failures.append
        self.reconnected = []

    def network(self, stuck_kind, long=False):
        """Nodes 0 and 1 advance from 110; node 2 (`stuck_kind`) stays at
        100, in the commit step for 101, until it is reconnected."""
        self.run.a = types.SimpleNamespace(long=long)
        stuck = {"h": 100}

        def heights():
            top = 110 + int((self.clock.t - 1000) // 6)
            return {0: top, 1: top, 2: stuck["h"]}

        def write_control():
            if any(2 in c for c in self.run.control["cut"]):
                self.reconnected.append(2)
                stuck["h"] = heights()[0]

        self.run.write_control = write_control
        self.run.in_sync = lambda slack=3: (
            (lambda hs: (max(hs.values()) - min(hs.values()) <= slack, hs))(heights()))
        self.run.nodes = [
            types.SimpleNamespace(i=0, kind="rs", url="http://n0"),
            types.SimpleNamespace(i=1, kind="go", url="http://n1"),
            types.SimpleNamespace(i=2, kind=stuck_kind, url="http://n2"),
        ]

    def converge(self):
        rs = {"result": {"round_state": {"height/round/step": "101/0/8"}}}
        with patch.object(soak, "now", self.clock.now), \
                patch.object(soak.time, "sleep", self.clock.sleep), \
                patch.object(soak, "get_json", return_value=rs):
            return self.run.wait_converged("delay", timeout=420)

    def test_go_node_left_in_the_commit_step_is_known_and_does_not_fail(self):
        self.network("go")
        self.assertIsNotNone(self.converge())
        self.assertEqual(self.failures, [])
        self.assertEqual(self.reconnected, [2])
        [rec] = self.run.metrics["commit_stalls"]
        self.assertEqual((rec["node"], rec["kind"], rec["known"]), (2, "go", True))

    def test_rust_node_left_in_the_commit_step_still_fails(self):
        self.network("rs")
        self.assertIsNone(self.converge())
        self.assertEqual(self.reconnected, [])
        self.assertEqual(len(self.failures), 1)
        self.assertIn("did not converge", self.failures[0])

    def test_long_profile_still_reconnects_a_rust_node(self):
        self.network("rs", long=True)
        self.assertIsNotNone(self.converge())
        self.assertEqual(self.failures, [])
        [rec] = self.run.metrics["commit_stalls"]
        self.assertEqual((rec["node"], rec["kind"], rec["known"]), (2, "rs", False))


if __name__ == "__main__":
    unittest.main()
