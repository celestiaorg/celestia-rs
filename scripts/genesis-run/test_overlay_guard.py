"""Tests for overlay-guard.sh: it stops the archive peer before the overlay's
upper dir can fill the boot disk.

Run with: python3 -m unittest discover -s scripts/genesis-run -p 'test_*.py' -v
"""
import os
import subprocess
import tempfile
import unittest

GUARD = os.path.join(os.path.dirname(os.path.abspath(__file__)), "overlay-guard.sh")
FAKE = r"""#!/bin/bash
echo "$(basename "$0") $*" >>"$FAKE/calls"
[[ $* == *" - "* ]] && cat >>"$FAKE/stdin"
exit 0
"""


class GuardTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.fake = tmp.name
        self.upper = os.path.join(self.fake, "upper")
        os.makedirs(self.upper)
        for name in ("systemctl", "gcloud"):
            path = os.path.join(self.fake, name)
            with open(path, "w") as f:
                f.write(FAKE)
            os.chmod(path, 0o755)

    def run_guard(self, limit_kib):
        env = dict(os.environ, PATH=f"{self.fake}:/usr/bin:/bin", FAKE=self.fake)
        p = subprocess.run(["bash", GUARD, self.upper, str(limit_kib), "gs://b/run", "--once"],
                           capture_output=True, text=True, env=env)
        calls = []
        if os.path.exists(os.path.join(self.fake, "calls")):
            with open(os.path.join(self.fake, "calls")) as f:
                calls = f.read().splitlines()
        return p, calls

    def test_a_small_upper_dir_is_left_alone(self):
        p, calls = self.run_guard(1024)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(calls, [])

    def test_an_upper_dir_over_the_limit_stops_the_peer_and_raises_an_alert(self):
        with open(os.path.join(self.upper, "big"), "wb") as f:
            f.write(b"x" * 64 * 1024)
        p, calls = self.run_guard(16)
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("systemctl stop genesis-archive.service", calls)
        self.assertTrue(any(c.startswith("gcloud storage cp - gs://b/run/ALERT-overlay") for c in calls), calls)
        with open(os.path.join(self.fake, "stdin")) as f:
            self.assertIn("over 16 KiB", f.read())


if __name__ == "__main__":
    unittest.main()
