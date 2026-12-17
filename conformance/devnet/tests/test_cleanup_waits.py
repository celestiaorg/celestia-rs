"""cleanup() in the devnet scripts waits for the nodes it stops.

statesync-rust.sh sent SIGTERM and then ran `rm -rf "$W"` at once. The Go
validator still wrote into its config directory while it stopped, so the
remove failed with "Directory not empty" after every check had passed
(nightly run 49965980443). Each script's cleanup must return only after
its child processes have exited.

Run with: python3 -m unittest discover -s conformance/devnet/tests -v
"""
from pathlib import Path
import subprocess
import tempfile
import unittest

DEVNET = Path(__file__).resolve().parents[1]
SCRIPTS = ["statesync-rust.sh", "statesync-closure.sh", "blocksync-interop.sh",
           "mempool-interop.sh", "devnet.sh"]


def cleanup_def(script):
    """The text of the script's `cleanup` function definition."""
    lines = (DEVNET / script).read_text().splitlines()
    for i, line in enumerate(lines):
        if "cleanup() {" not in line:
            continue
        start = line[line.index("cleanup() {"):]
        if start.rstrip().endswith("trap cleanup EXIT"):
            return start[:start.rindex("; trap cleanup EXIT")]
        body = [start]
        for rest in lines[i + 1:]:
            body.append(rest)
            if rest == "}":
                return "\n".join(body)
    raise AssertionError(f"{script}: no cleanup() definition")


# A child that needs 0.5 s to stop after SIGTERM and writes a file while it
# stops, like a node that flushes its config on shutdown.
HARNESS = r"""
set -u
W=$1; WORK=$1; PIDS=()
{defn}
bash -c 'trap "sleep 0.5; touch \"$0/late\"; exit 0" TERM; while :; do sleep 0.05; done' "$W" &
PIDS+=($!); CHILD=$!
sleep 0.3
cleanup
if kill -0 "$CHILD" 2>/dev/null; then echo alive; fi
[ -e "$W/late" ] || echo no-late-write
"""


class CleanupWaitsTest(unittest.TestCase):
    def test_cleanup_returns_after_the_children_stop(self):
        for script in SCRIPTS:
            with self.subTest(script=script), tempfile.TemporaryDirectory() as w:
                out = subprocess.run(["bash", "-c", HARNESS.replace("{defn}", cleanup_def(script)), "x", w],
                                     capture_output=True, text=True, timeout=30)
                self.assertEqual(out.stdout.strip(), "", f"{script}: {out.stdout} {out.stderr}")


if __name__ == "__main__":
    unittest.main()
