"""A port collision must restart each validator with its own arguments."""

from pathlib import Path
import subprocess
import tempfile
import unittest

LIB = Path(__file__).resolve().parents[1] / "lib-mixed.sh"

# The first start of each mock exits with the error ensure_up recognizes.
# Retried nodes block on the FIFO until the library's EXIT trap stops them.
HARNESS = r"""
set -euo pipefail
source "$1"
W=$2
OFF=0
unset RS_EXTRA
mkfifo "$W/wait"
exec 3<>"$W/wait"

mock_node() {
  local home=$1
  shift
  if [ ! -f "$home/first" ]; then
    printf '%s\n' "$@" > "$home/first"
    echo 'address already in use' >&2
    return 1
  fi
  printf '%s\n' "$@" > "$home/retry.tmp"
  mv "$home/retry.tmp" "$home/retry"
  read -r -u 3
}
RS=mock_rust
mock_rust() { mock_node "$3" "$@"; }
celestia-appd() { mock_node "$4" "$@"; }
sleep() { :; }

RS_EXTRA='--bridge-signer val2 --bridge-rpc-listen 127.0.0.1:39000' start_node "$W" 0
start_node "$W" 1
RS_EXTRA=--rust-only start_node "$W" 2
RS_EXTRA=--no-block-sync start_node "$W" 3
for pid in "${PIDS[@]}"; do
  if wait "$pid"; then exit 1; fi
done
ensure_up "$W" 0 1 2 3
for attempt in {1..200}; do
  [ -s "$W/n0/retry" ] && [ -s "$W/n1/retry" ] &&
    [ -s "$W/n2/retry" ] && [ -s "$W/n3/retry" ] && exit 0
  command sleep 0.01
done
exit 1
"""


class MixedRetryTest(unittest.TestCase):
    def test_retry_preserves_launch_arguments(self):
        with tempfile.TemporaryDirectory() as work:
            homes = [Path(work) / f"n{i}" for i in range(4)]
            for home, kind in zip(homes, ("rs", "rs", "go", "rs")):
                home.mkdir()
                (home / "kind").write_text(kind)
                (home / "peers").touch()
            result = subprocess.run(["bash", "-c", HARNESS, "test", LIB, work],
                                    capture_output=True, text=True, timeout=10)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            for home in homes:
                with self.subTest(node=home.name):
                    self.assertEqual((home / "retry").read_bytes(), (home / "first").read_bytes())
            self.assertIn("--bridge-signer", (homes[0] / "retry").read_text())
            self.assertNotIn("--bridge-", (homes[1] / "retry").read_text())
            self.assertNotIn("--rust-only", (homes[2] / "retry").read_text())
            self.assertIn("--no-block-sync", (homes[3] / "retry").read_text())
