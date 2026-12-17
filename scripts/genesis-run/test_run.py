"""Tests for run.sh in plan mode: it prints, labels and refuses; it creates nothing.

Run with: python3 -m unittest discover -s scripts/genesis-run -p 'test_*.py' -v
"""
import os
import subprocess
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


if __name__ == "__main__":
    unittest.main()
