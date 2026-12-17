"""Unit tests for watcher.py: fail-closed per-height checks.

Run with: python3 -m unittest discover -s scripts/genesis-run -p 'test_*.py' -v
"""
import base64
import glob
import json
import os
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import watcher  # noqa: E402


def block_hash(h, fork=""):
    return f"{fork}B{h:08d}".ljust(64, "0")


def app_hash(h, fork=""):
    return f"{fork}A{h:08d}".ljust(64, "0")


import time  # noqa: E402


class FakeRpc:
    """A CometBFT RPC with heights 1..top. `down` makes it fail every
    request; `missing` heights are not served; `fork` changes the hashes
    from `fork_from` on."""

    def __init__(self, top):
        self.top, self.down, self.missing = top, False, set()
        self.fork, self.fork_from, self.requests = "", None, 0
        self.delay = 0.0
        rpc = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                rpc.requests += 1
                time.sleep(rpc.delay)
                if rpc.down:
                    self.send_response(503)
                    self.end_headers()
                    return
                url = urlparse(self.path)
                q = {k: int(v[0]) for k, v in parse_qs(url.query).items()}
                if url.path == "/status":
                    res = {"sync_info": {"latest_block_height": str(rpc.top)}}
                elif url.path == "/blockchain":
                    lo, hi = q["minHeight"], min(q["maxHeight"], rpc.top)
                    res = {"block_metas": [rpc.meta(h) for h in range(hi, lo - 1, -1) if h not in rpc.missing]}
                elif url.path == "/abci_info":
                    # The state after top-1 is the app hash in header top.
                    res = {"response": {"last_block_height": str(rpc.top - 1),
                                        "last_block_app_hash": base64.b64encode(bytes.fromhex(app_hash(rpc.top))).decode()}}
                else:
                    self.send_response(404)
                    self.end_headers()
                    return
                body = json.dumps({"jsonrpc": "2.0", "id": -1, "result": res}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(body)

        class Server(ThreadingHTTPServer):
            request_queue_size = 64  # the default 5 drops concurrent connects

        self.server = Server(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"

    def meta(self, h):
        fork = self.fork if self.fork_from is not None and h >= self.fork_from else ""
        return {"block_id": {"hash": block_hash(h, fork)},
                "header": {"height": str(h), "app_hash": app_hash(h, fork), "last_results_hash": "LR"}}

    def close(self):
        self.server.shutdown()
        self.server.server_close()


def rows(out, name):
    """The rows of a file; "checks.tsv" reads every checks-NN.tsv chunk."""
    paths = sorted(glob.glob(os.path.join(out, "checks-*.tsv"))) if name == "checks.tsv" \
        else [os.path.join(out, name)]
    out_rows = []
    for path in paths:
        if os.path.exists(path):
            with open(path) as f:
                out_rows += [line.rstrip("\n").split("\t") for line in f]
    return out_rows


class WatcherTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.out = self.tmp.name
        self.node, self.archive, self.public = FakeRpc(50), FakeRpc(30), FakeRpc(60)
        for r in (self.node, self.archive, self.public):
            self.addCleanup(r.close)

    def watcher(self, **kw):
        w = watcher.Watcher(self.node.url, self.public.url, self.out,
                            archive=self.archive.url, archive_top=30, **kw)
        self.addCleanup(w.close)
        return w

    def checked(self, source=None):
        return sorted({int(r[0]) for r in rows(self.out, "checks.tsv")
                       if r[6] == "ok" and (source is None or r[1] == source)})

    def test_every_height_is_compared_with_the_archive_then_the_public_rpc(self):
        self.watcher().step()
        self.assertEqual(self.checked("archive"), list(range(1, 31)))
        self.assertEqual(self.checked("public"), list(range(31, 51)))
        self.assertEqual(self.checked("spot-public"), [1])
        self.assertEqual(rows(self.out, "gaps.tsv"), [])
        self.assertFalse(os.path.exists(os.path.join(self.out, "ALERT")))
        self.assertEqual([r[3] for r in rows(self.out, "exec.tsv")], ["ok"])

    def test_an_unreachable_reference_leaves_open_gaps_that_are_retried(self):
        self.public.down = True
        w = self.watcher()
        w.step()
        self.assertEqual(self.checked(), list(range(1, 31)), "no height counts without a comparison")
        self.assertEqual(sorted(w.state["open"]), list(range(31, 51)))
        self.assertEqual(w.state["spot_open"], [1])
        gap_heights = sorted({int(r[0]) for r in rows(self.out, "gaps.tsv")})
        self.assertEqual(gap_heights, list(range(1, 2)) + list(range(31, 51)))

        self.public.down = False
        w.step()
        self.assertEqual(self.checked("public"), list(range(31, 51)))
        self.assertEqual(self.checked("spot-public"), [1])
        self.assertEqual(w.state["open"], [])
        self.assertEqual(w.state["spot_open"], [])

    def test_a_height_the_reference_does_not_serve_stays_open(self):
        self.archive.missing = {7}
        w = self.watcher()
        w.step()
        self.assertNotIn(7, self.checked())
        self.assertEqual(w.state["open"], [7])
        w.step()
        self.assertEqual(w.state["open"], [7], "still no comparison")
        self.archive.missing = set()
        w.step()
        self.assertIn(7, self.checked("archive"))
        self.assertEqual(w.state["open"], [])

    def test_a_height_the_node_no_longer_has_stays_open(self):
        self.node.missing = {12}
        w = self.watcher()
        w.step()
        self.assertEqual(w.state["open"], [12])
        self.assertIn("node", {r[1] for r in rows(self.out, "gaps.tsv") if r[0] == "12"})

    def test_an_unreachable_node_advances_nothing(self):
        self.node.down = True
        w = self.watcher()
        self.assertEqual(w.step(), 0)
        self.assertEqual(rows(self.out, "checks.tsv"), [])
        self.assertEqual(w.state["next"], 1)

    def test_a_different_header_is_a_mismatch_and_raises_an_alert(self):
        self.archive.fork, self.archive.fork_from = "X", 20
        self.watcher().step()
        bad = [int(r[0]) for r in rows(self.out, "checks.tsv") if r[6] == "MISMATCH"]
        self.assertEqual(bad, list(range(20, 31)))
        with open(os.path.join(self.out, "ALERT")) as f:
            self.assertIn("height 20 archive", f.read())

    def test_spot_heights_are_compared_with_the_public_rpc_too(self):
        self.node.top = self.archive.top = 30
        self.public.top = 2000
        self.node.top = 1001
        self.archive.top = 1001
        w = watcher.Watcher(self.node.url, self.public.url, self.out,
                            archive=self.archive.url, archive_top=1001, extra_spots=[17])
        self.addCleanup(w.close)
        while w.step():
            pass
        self.assertEqual(self.checked("spot-public"), [1, 17, 1000])
        self.assertEqual(self.checked("archive"), list(range(1, 1002)))

    def test_state_survives_a_restart(self):
        self.watcher().step()
        self.node.top = 55
        self.public.top = 60
        w2 = self.watcher()
        self.assertEqual(w2.state["next"], 51)
        w2.step()
        self.assertEqual(self.checked(), list(range(1, 56)))
        self.assertEqual(len(rows(self.out, "checks.tsv")), 55 + 1, "no height checked twice (plus spot 1)")

    def test_heights_are_captured_from_the_node_while_the_references_are_down(self):
        # Capture reads only the node, so pruning cannot take a height the
        # references have not answered for yet.
        self.public.down = self.archive.down = True
        w = self.watcher()
        w.step()
        self.assertEqual(w.state["captured"], 51)
        self.assertEqual(self.checked(), [])
        self.node.down = True
        self.public.down = self.archive.down = False
        w.state["open"] = []
        w.state["spot_open"] = []
        w.state["next"] = 1
        # The node is gone, but the captured heights still compare.
        w.compare(list(range(1, 51)), "open")
        self.assertEqual(self.checked(), list(range(1, 51)))

    def test_capture_lag_above_half_the_retain_window_raises_an_alert_once(self):
        w = self.watcher(retain=40)
        w.step(max_windows=1)  # captures 20 of 50: lag 30 > 20
        with open(os.path.join(self.out, "ALERT")) as f:
            text = f.read()
        self.assertIn("capture lag 30", text)
        w.step(max_windows=1)
        with open(os.path.join(self.out, "ALERT")) as f:
            self.assertEqual(f.read(), text, "one alert, not one per step")

    def test_no_lag_alert_when_capture_keeps_up(self):
        self.watcher(retain=40).step()
        self.assertFalse(os.path.exists(os.path.join(self.out, "ALERT")))

    def test_concurrent_windows_are_written_in_height_order(self):
        self.node.top = self.archive.top = self.public.top = 500
        w = watcher.Watcher(self.node.url, self.public.url, self.out,
                            archive=self.archive.url, archive_top=250, concurrency=8)
        self.addCleanup(w.close)
        while w.step():
            pass
        heights = [int(r[0]) for r in rows(self.out, "checks.tsv") if r[1] != "spot-public"]
        self.assertEqual(heights, list(range(1, 501)))

    def test_captured_heights_are_compared_after_a_restart_with_the_node_down(self):
        self.public.down = self.archive.down = True
        w = self.watcher()
        w.step()
        w.close()
        self.node.down = True
        self.public.down = self.archive.down = False
        w2 = self.watcher()
        while w2.step():
            pass
        self.assertEqual(self.checked(), list(range(1, 51)))
        self.assertEqual(w2.state["open"], [])
        self.assertEqual(w2.state["spot_open"], [])


if __name__ == "__main__":
    unittest.main()
