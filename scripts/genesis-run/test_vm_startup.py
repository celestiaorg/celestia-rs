"""Tests for vm-startup.sh: a failed startup leaves its log and an ALERT in
the run's bucket, because there may be no ssh access to the VM.

Run with: python3 -m unittest discover -s scripts/genesis-run -p 'test_*.py' -v
"""
import os
import subprocess
import tempfile
import unittest

STARTUP = os.path.join(os.path.dirname(os.path.abspath(__file__)), "vm-startup.sh")
# Metadata: role peer, a bad commit (the startup fails before any fetch).
FAKE_CURL = r"""#!/bin/bash
case "$*" in
  *genesis-role*) echo peer ;;
  *genesis-bucket*) echo gs://b/run ;;
  *genesis-commit*) echo not-a-commit ;;
  *) exit 22 ;;
esac
"""
# Copies each upload into $FAKE/bucket/<name>.
FAKE_GCLOUD = r"""#!/bin/bash
args=("$@"); n=${#args[@]}; src=${args[n-2]}; dst=${args[n-1]}
mkdir -p "$FAKE/bucket"
if [[ $src == - ]]; then cat >"$FAKE/bucket/${dst##*/}"; else cp "$src" "$FAKE/bucket/${dst##*/}"; fi
"""


class StartupTest(unittest.TestCase):
    def test_a_failed_startup_uploads_its_log_and_an_alert(self):
        with tempfile.TemporaryDirectory() as fake:
            for name, body in (("curl", FAKE_CURL), ("gcloud", FAKE_GCLOUD)):
                with open(os.path.join(fake, name), "w") as f:
                    f.write(body)
                os.chmod(os.path.join(fake, name), 0o755)
            env = dict(os.environ, PATH=f"{fake}:/usr/bin:/bin", FAKE=fake, GENESIS_LOG_DIR=fake)
            p = subprocess.run(["bash", STARTUP], capture_output=True, text=True, env=env)
            self.assertNotEqual(p.returncode, 0)
            self.assertIn("genesis-commit must be a full commit", p.stdout)
            bucket = os.path.join(fake, "bucket")
            with open(os.path.join(bucket, "startup-peer.log")) as f:
                self.assertIn("genesis-commit must be a full commit", f.read())
            with open(os.path.join(bucket, "ALERT-startup-peer")) as f:
                self.assertIn("peer startup failed", f.read())


if __name__ == "__main__":
    unittest.main()
