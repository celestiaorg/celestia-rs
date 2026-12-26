#!/usr/bin/env python3
"""Tests for verify-release-ci.sh with a stand-in for gh."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("verify-release-ci.sh")
SHA = "0123456789" * 4
# Prints one line of $T/runs per call, and the last one again after that.
GH = """#!/bin/sh
echo "$*" >>"$T/calls"
head -n 1 "$T/runs"
[ "$(wc -l <"$T/runs")" -le 1 ] || sed -i.bak 1d "$T/runs"
"""


class VerifyReleaseCiTests(unittest.TestCase):
    def verify(self, *runs, sha=SHA, wait=None):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            (d / "runs").write_text("".join(r + "\n" for r in runs))
            (d / "calls").touch()
            for name, body in (("gh", GH), ("sleep", "#!/bin/sh\n")):
                (d / name).write_text(body)
                (d / name).chmod(0o755)
            args = ["bash", str(SCRIPT), sha] + ([] if wait is None else [str(wait)])
            env = dict(os.environ, PATH=f"{d}:{os.environ['PATH']}", T=str(d),
                       GITHUB_REPOSITORY="o/r")
            r = subprocess.run(args, env=env, capture_output=True, text=True, timeout=30)
            calls = (d / "calls").read_text().splitlines()
        return r.returncode, calls

    def test_success_of_this_commit_passes(self):
        code, calls = self.verify(f"{SHA} completed success")
        self.assertEqual((code, len(calls)), (0, 1))
        self.assertIn(f"branch=main&event=push&head_sha={SHA}", calls[0])

    def test_failure_or_another_commit_is_refused_at_once(self):
        for run in (f"{SHA} completed failure", f"{SHA} completed cancelled",
                    f"{'f' * 40} completed success"):
            code, calls = self.verify(run, wait=90)
            self.assertNotEqual(code, 0, run)
            self.assertEqual(len(calls), 1, run)

    def test_pending_run_is_refused_without_a_wait(self):
        for run in (f"{SHA} in_progress ", ""):
            self.assertNotEqual(self.verify(run)[0], 0, run)

    def test_wait_lets_a_pending_or_missing_run_finish(self):
        code, calls = self.verify("", f"{SHA} queued ", f"{SHA} in_progress ",
                                  f"{SHA} completed success", wait=90)
        self.assertEqual((code, len(calls)), (0, 4))

    def test_wait_is_bounded(self):
        code, calls = self.verify(f"{SHA} in_progress ", wait=3)
        self.assertNotEqual(code, 0)
        self.assertEqual(len(calls), 4)

    def test_invalid_commit_is_refused_before_a_request(self):
        code, calls = self.verify(f"{SHA} completed success", sha="main")
        self.assertNotEqual(code, 0)
        self.assertEqual(calls, [])


if __name__ == "__main__":
    unittest.main()
