"""Tests for diag.sh: a bucket request runs only whitelisted read-only
commands, once per request version.

Run with: python3 -m unittest discover -s scripts/genesis-run -p 'test_*.py' -v
"""
import glob
import os
import subprocess
import tempfile
import unittest

DIAG = os.path.join(os.path.dirname(os.path.abspath(__file__)), "diag.sh")
# The bucket is $FAKE/bucket; describe prints the request's version from
# $FAKE/generation.
FAKE_GCLOUD = r"""#!/bin/bash
echo "gcloud $*" >>"$FAKE/calls"
args=("$@"); n=${#args[@]}
case "$*" in
  "storage objects describe"*) [[ -f $FAKE/bucket/diag/node/request ]] && cat "$FAKE/generation" || exit 1 ;;
  "storage cat"*) cat "$FAKE/bucket/${args[n-1]#gs://b/run/}" ;;
  "storage cp"*) mkdir -p "$(dirname "$FAKE/bucket/${args[n-1]#gs://b/run/}")"
                 cp "${args[n-2]}" "$FAKE/bucket/${args[n-1]#gs://b/run/}" ;;
esac
"""
FAKE_CURL = """#!/bin/bash
echo "curl $*" >>"$FAKE/calls"
echo '{"result":{"sync_info":{"latest_block_height":"860000"}}}'
"""
FAKE_RM = """#!/bin/bash
echo "rm $*" >>"$FAKE/calls"
"""


class DiagTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.fake = tmp.name
        for name, body in (("gcloud", FAKE_GCLOUD), ("curl", FAKE_CURL), ("rm", FAKE_RM)):
            path = os.path.join(self.fake, name)
            with open(path, "w") as f:
                f.write(body)
            os.chmod(path, 0o755)
        self.run_dir = os.path.join(self.fake, "run")
        os.makedirs(os.path.join(self.run_dir, "logs"))
        with open(os.path.join(self.run_dir, "logs", "node.log"), "w") as f:
            f.write("INFO synced block height=1\nINFO Block Sync Rate height=100 window_wait_ms=1\n")

    def request(self, text, generation):
        os.makedirs(os.path.join(self.fake, "bucket", "diag", "node"), exist_ok=True)
        with open(os.path.join(self.fake, "bucket", "diag", "node", "request"), "w") as f:
            f.write(text)
        with open(os.path.join(self.fake, "generation"), "w") as f:
            f.write(f"{generation}\n")

    def diag(self):
        env = dict(os.environ, PATH=f"{self.fake}:/usr/bin:/bin", FAKE=self.fake)
        return subprocess.run(["bash", DIAG, "node", "gs://b/run", self.run_dir, "--once"],
                              capture_output=True, text=True, env=env)

    def outputs(self):
        return sorted(glob.glob(os.path.join(self.fake, "bucket", "diag", "node", "out-*.txt")))

    def calls(self):
        with open(os.path.join(self.fake, "calls")) as f:
            return f.read()

    def test_whitelisted_commands_run_and_others_are_refused(self):
        self.request("status\nrates\nrm -rf /\n$(reboot)\n", 7)
        p = self.diag()
        self.assertEqual(p.returncode, 0, p.stderr)
        outs = self.outputs()
        self.assertEqual([os.path.basename(x) for x in outs], ["out-7.txt"])
        with open(outs[0]) as f:
            text = f.read()
        self.assertIn('"latest_block_height":"860000"', text)
        self.assertIn("Block Sync Rate height=100", text)
        self.assertEqual(text.count("refused"), 2)
        self.assertNotIn("rm ", self.calls())

    def test_a_request_runs_once_per_version(self):
        self.request("status\n", 7)
        self.diag()
        self.diag()
        self.assertEqual(self.calls().count("curl "), 1)
        self.request("status\n", 8)
        self.diag()
        self.assertEqual([os.path.basename(x) for x in self.outputs()], ["out-7.txt", "out-8.txt"])

    def test_no_request_does_nothing(self):
        p = self.diag()
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.outputs(), [])


if __name__ == "__main__":
    unittest.main()
