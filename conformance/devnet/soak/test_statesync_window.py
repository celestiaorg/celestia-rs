"""State-sync chaos starts only once a snapshot can be restored (#1027 soak).

A state-syncing node rejects a snapshot at height S for good when the light
client cannot yet verify S+2 (celestia-core v0.43.2 statesync/syncer.go
283-289; the Rust syncer does the same). If the soak started the event just
before a snapshot height, the node waited a full snapshot interval for the
next one and could miss the time limit. The event now waits for a window
just after a snapshot height, so the snapshot and S+2 already exist.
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


class TrustHeightTests(unittest.TestCase):
    def test_just_after_a_snapshot_the_trust_height_is_the_snapshot(self):
        self.assertEqual(soak.statesync_trust_height(305), 300)
        self.assertEqual(soak.statesync_trust_height(300 + soak.SNAPSHOT_WINDOW), 300)

    def test_until_snapshot_plus_two_is_verifiable_there_is_no_trust_height(self):
        for h in (299, 300, 301, 302):
            self.assertIsNone(soak.statesync_trust_height(h), h)

    def test_late_in_an_interval_there_is_no_trust_height(self):
        self.assertIsNone(soak.statesync_trust_height(257))
        self.assertIsNone(soak.statesync_trust_height(301 + soak.SNAPSHOT_WINDOW))

    def test_before_the_first_snapshot_there_is_no_trust_height(self):
        self.assertIsNone(soak.statesync_trust_height(5))


class WaitTests(unittest.TestCase):
    def setUp(self):
        self.clock = Clock()
        self.run = soak.Soak.__new__(soak.Soak)
        self.run.chaos_stop = types.SimpleNamespace(is_set=lambda: False)

    def wait(self, height, until):
        with patch.object(soak, "now", self.clock.now), \
                patch.object(soak.time, "sleep", self.clock.sleep):
            return self.run.wait_snapshot_window(height, until)

    def test_waits_for_the_next_snapshot_window(self):
        # 257 at t=1000, one block per 3 s: 303 comes at t=1138.
        th = self.wait(lambda: 257 + int((self.clock.t - 1000) // 3), until=2000)
        self.assertEqual(th, 300)
        self.assertGreaterEqual(self.clock.t, 1138)
        self.assertLess(self.clock.t, 1150)

    def test_gives_up_at_the_limit(self):
        self.assertIsNone(self.wait(lambda: 257, until=1100))
        self.assertLessEqual(self.clock.t, 1105)

    def test_an_unknown_height_does_not_count(self):
        self.assertIsNone(self.wait(lambda: None, until=1050))


if __name__ == "__main__":
    unittest.main()
