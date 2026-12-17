"""Tests for run.sh in plan mode: it prints, labels and refuses; it creates nothing.

Run with: python3 -m unittest discover -s scripts/genesis-run -p 'test_*.py' -v
"""
import os
import subprocess
import tempfile
import unittest

RUN = os.path.join(os.path.dirname(os.path.abspath(__file__)), "run.sh")
COMMIT = "0123456789abcdef0123456789abcdef01234567"
BASE = ["plan", "--run-id", "t1", "--commit", COMMIT, "--archive-disk", "archive-disk",
        "--node-usd-hour", "0.9", "--peer-usd-hour", "0.4"]


def plan(*extra):
    # No gcloud on PATH: plan mode must not call it.
    env = dict(os.environ, PATH="/usr/bin:/bin")
    return subprocess.run(["bash", RUN, *BASE, *extra], capture_output=True, text=True, env=env)


class RunTest(unittest.TestCase):
    def test_plan_prints_labelled_vms_that_stop_and_never_delete(self):
        p = plan()
        self.assertEqual(p.returncode, 0, p.stderr)
        creates = [line for line in p.stdout.splitlines() if "instances create" in line]
        self.assertEqual(len(creates), 2)
        for line in creates:
            self.assertIn("owner=claude-genesis", line.replace("\\", ""))
            self.assertIn("--instance-termination-action STOP", line)
        self.assertIn("mode=ro", creates[0])
        self.assertIn("auto-delete=no", creates[0])
        self.assertNotIn("delete", p.stdout.replace("auto-delete=no", ""))
        self.assertIn("$31.20/day", p.stdout)

    def test_a_price_over_the_daily_cap_is_refused(self):
        p = plan("--node-usd-hour", "20")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("refusing", p.stderr)
        self.assertNotIn("instances create", p.stdout)

    def test_a_price_over_the_total_cap_is_refused(self):
        p = plan("--days", "14", "--max-usd", "100")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("exceeds --max-usd", p.stderr)

    def test_inputs_are_checked(self):
        self.assertNotEqual(plan("--commit", "abc").returncode, 0)
        self.assertNotEqual(plan("--run-id", "Bad_Id").returncode, 0)
        self.assertNotEqual(plan("--days", "30").returncode, 0)

    def test_the_vms_run_ten_days_by_default(self):
        # A sync from genesis took about 100 h in December, then 24 h at the
        # tip; 7 days left too little margin for a slower build or setting.
        p = plan("--max-usd", "1000")
        self.assertEqual(p.returncode, 0, p.stderr)
        creates = [line for line in p.stdout.splitlines() if "instances create" in line]
        for line in creates:
            self.assertIn("--max-run-duration 10d", line)

    def test_the_node_discards_local_ssds_at_termination(self):
        node = [line for line in plan().stdout.splitlines() if "instances create genesis-node" in line]
        self.assertEqual(len(node), 1)
        self.assertIn("--discard-local-ssds-at-termination-timestamp=true", node[0])

    def test_plan_waits_for_the_peer_before_the_node(self):
        lines = plan().stdout.splitlines()
        peer = next(i for i, x in enumerate(lines) if "instances create genesis-peer" in x)
        wait = next(i for i, x in enumerate(lines) if "wait for" in x and "peer.txt" in x)
        node = next(i for i, x in enumerate(lines) if "instances create genesis-node" in x)
        self.assertLess(peer, wait)
        self.assertLess(wait, node)


FAKE_GCLOUD = r"""#!/bin/bash
# Logs each call; serves the disk labels and the bucket objects of a test.
echo "$*" >>"$FAKE/calls"
case "$*" in
  *"disks describe"*"labels.owner"*) echo claude-genesis ;;
  *"disks describe"*"users"*) ;;
  *"instances create genesis-peer"*) [[ ${FAKE_PEER:-} == up ]] && touch "$FAKE/peer.txt"
     [[ ${FAKE_PEER:-} == alert ]] && touch "$FAKE/ALERT-startup-peer"; exit 0 ;;
  *"instances create"*) ;;
  *"storage cat"*"peer.txt"*) [[ -f $FAKE/peer.txt ]] && echo "id@10.0.0.2:26656" || exit 1 ;;
  *"storage ls"*"ALERT-startup-peer"*) [[ -f $FAKE/ALERT-startup-peer ]] || exit 1 ;;
  *"storage ls"*) exit 1 ;;
  *) ;;
esac
"""


class ProvisionTest(unittest.TestCase):
    """run.sh provision against a fake gcloud."""

    def provision(self, peer, *extra):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        fake = tmp.name
        with open(os.path.join(fake, "gcloud"), "w") as f:
            f.write(FAKE_GCLOUD)
        os.chmod(os.path.join(fake, "gcloud"), 0o755)
        env = dict(os.environ, PATH=f"{fake}:/usr/bin:/bin", FAKE=fake, FAKE_PEER=peer, GENESIS_POLL_S="0")
        args = ["provision", *BASE[1:], "--peer-wait-min", "0", *extra]
        p = subprocess.run(["bash", RUN, *args], capture_output=True, text=True, env=env)
        with open(os.path.join(fake, "calls")) as f:
            calls = f.read().splitlines()
        return p, calls

    @staticmethod
    def index(calls, text):
        return next((i for i, c in enumerate(calls) if text in c), None)

    def test_the_node_is_created_only_after_the_peer_published_its_address(self):
        p, calls = self.provision("up")
        self.assertEqual(p.returncode, 0, p.stderr)
        peer = self.index(calls, "instances create genesis-peer")
        seen = self.index(calls, "peer.txt")
        node = self.index(calls, "instances create genesis-node")
        self.assertIsNotNone(node)
        self.assertLess(peer, seen)
        self.assertLess(seen, node)

    def test_no_node_when_the_peer_never_publishes(self):
        p, calls = self.provision("silent")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("peer.txt", p.stderr)
        self.assertIn("node VM was not created", p.stderr)
        self.assertIsNone(self.index(calls, "instances create genesis-node"))

    def test_no_node_when_the_peer_reports_a_startup_failure(self):
        p, calls = self.provision("alert", "--peer-wait-min", "5")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("ALERT-startup-peer", p.stderr)
        self.assertIsNone(self.index(calls, "instances create genesis-node"))


if __name__ == "__main__":
    unittest.main()
