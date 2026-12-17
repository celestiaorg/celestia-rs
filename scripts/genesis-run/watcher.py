#!/usr/bin/env python3
"""Per-height checker for a celestia-rs sync from genesis (fails closed).

For every height the node has stored, the watcher compares the node's block
ID, app hash and last results hash with a reference source. The block ID
hash covers the whole header, so an equal block ID means an equal header.
The node itself checks, before it executes block H+1, that the app hash in
header H+1 equals the state it computed for H, and it stops at the first
difference. So a height that the node passed and that matches the reference
is a height whose computed app hash matched the network.

Two stages, so a slow reference can never lose a height to pruning:

1. capture: read each height from the node's own RPC (local, fast) into
   node.db before the node prunes it (min-retain-blocks). An ALERT is
   written when capture falls behind by more than half of --retain.
2. compare: compare the captured heights with the reference, several
   windows at a time. The reference is the archive peer's RPC for the
   heights it stores and the public RPC above them. The public RPC is also
   checked at "spot" heights (every 1,000th height, the upgrade heights and
   the evidence heights), so the archive is not the only witness.

Fail closed: a height counts as checked only when a comparison was made.
If a source does not answer, or does not have the height, the height is
written to gaps.tsv and kept open; open gaps are tried again before new
heights. A height that never gets a comparison stays open, and the run
does not pass (report.py).

Files in --out:
  node.db     the captured heights (SQLite)
  checks-NN.tsv  height, source, node block hash, reference block hash,
              node app hash, reference app hash, result (ok or MISMATCH),
              utc; one file per million heights (NN = height // 1,000,000),
              so an upload only sends the file that changed
  gaps.tsv    height, source, reason, utc (every failed attempt, append only)
  exec.tsv    samples of the node's latest executed state: height, node app
              hash (abci_info), reference app hash (header height+1), result
  state.json  next heights to capture and compare, open gaps
  summary.json  progress, open gaps, mismatches and lags
  ALERT       a mismatch, or capture lag above half of --retain
"""
import argparse
import base64
import json
import os
import sqlite3
import sys
import time
import urllib.request
from concurrent.futures import ThreadPoolExecutor

BATCH = 20  # /blockchain returns at most 20 block metas
# Mainnet upgrade heights (first height of the new version) and blocks with
# double-sign evidence; each is checked against the public RPC with its
# neighbours.
UPGRADES = [2371495, 2993220, 6680340, 6748822, 8662013, 10960600,
            11771699, 15116658, 16375761]
EVIDENCE = [8218923, 9217879]
_NAMED = {x for h in UPGRADES + EVIDENCE for x in (h - 1, h, h + 1)}


class Unreachable(Exception):
    """A source did not answer, or answered without the data."""


def utc():
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


def is_spot(h, extra=frozenset()):
    """Whether height h is also checked against the public RPC."""
    return h == 1 or h % 1000 == 0 or h in _NAMED or h in extra


def get(url, timeout=15):
    try:
        with urllib.request.urlopen(url, timeout=timeout) as resp:
            body = json.load(resp)
    except Exception as err:  # any network, HTTP or decode error
        raise Unreachable(f"{url}: {err}") from err
    if not isinstance(body, dict) or "result" not in body:
        raise Unreachable(f"{url}: no result")
    return body["result"]


def metas(base, lo, hi):
    """{height: (block hash, app hash, last results hash)} for lo..hi."""
    res = get(f"{base}/blockchain?minHeight={lo}&maxHeight={hi}")
    out = {}
    for meta in res.get("block_metas") or []:
        header = meta["header"]
        out[int(header["height"])] = (
            meta["block_id"]["hash"].upper(),
            header["app_hash"].upper(),
            header["last_results_hash"].upper(),
        )
    return out


def fetch(base, lo, hi):
    """metas(), with the error as a value (for the thread pool)."""
    try:
        return metas(base, lo, hi)
    except Unreachable as err:
        return err


def windows(heights):
    """Splits sorted heights into runs that fit one /blockchain call."""
    out = []
    for h in heights:
        if out and h < out[-1][0] + BATCH:
            out[-1].append(h)
        else:
            out.append([h])
    return out


class Watcher:
    def __init__(self, node, public, out, archive=None, archive_top=0, extra_spots=(),
                 retain=30000, concurrency=8):
        self.node, self.public, self.archive = node, public, archive
        self.archive_top = archive_top if archive else 0
        self.out = out
        self.extra_spots = set(extra_spots)
        self.retain, self.concurrency = retain, concurrency
        self.pool = ThreadPoolExecutor(max_workers=concurrency)
        os.makedirs(out, exist_ok=True)
        self.db = sqlite3.connect(os.path.join(out, "node.db"))
        self.db.execute("CREATE TABLE IF NOT EXISTS node (h INTEGER PRIMARY KEY, block TEXT, app TEXT, lrh TEXT)")
        self.state_path = os.path.join(out, "state.json")
        self.state = {"captured": 1, "next": 1, "open": [], "spot_open": [], "capture_open": [],
                      "mismatches": 0, "lag_alert": False}
        if os.path.exists(self.state_path):
            with open(self.state_path) as f:
                self.state.update(json.load(f))

    def close(self):
        self.pool.shutdown()
        self.db.close()

    # -- files -------------------------------------------------------------
    def _append(self, name, row):
        with open(os.path.join(self.out, name), "a") as f:
            f.write("\t".join(str(x) for x in row) + "\n")

    def _alert(self, text):
        with open(os.path.join(self.out, "ALERT"), "a") as f:
            f.write(f"{utc()} {text}\n")

    def _save(self):
        self.db.commit()
        tmp = self.state_path + ".tmp"
        with open(tmp, "w") as f:
            json.dump(self.state, f)
        os.replace(tmp, self.state_path)

    def _open(self, key, h, source, reason):
        self._append("gaps.tsv", (h, source, reason, utc()))
        if h not in self.state[key]:
            self.state[key].append(h)

    def _close(self, key, h):
        if h in self.state[key]:
            self.state[key].remove(h)

    # -- stage 1: capture ----------------------------------------------------
    def _store(self, wins, results):
        for win, res in zip(wins, results):
            for h in win:
                if isinstance(res, Exception):
                    self._open("capture_open", h, "node", str(res)[:200])
                elif h not in res:
                    self._open("capture_open", h, "node", "height not served (pruned or not stored)")
                else:
                    self.db.execute("INSERT OR REPLACE INTO node VALUES (?,?,?,?)", (h, *res[h]))
                    self._close("capture_open", h)

    def capture(self, top, max_windows):
        retry = windows(sorted(self.state["capture_open"])[: BATCH * 5])
        if retry:
            self._store(retry, list(self.pool.map(lambda w: fetch(self.node, w[0], w[-1]), retry)))
        done = 0
        while self.state["captured"] <= top and max_windows > 0:
            lo = self.state["captured"]
            wins = []
            while len(wins) < self.concurrency and lo <= top and max_windows > 0:
                hi = min(lo + BATCH - 1, top)
                wins.append(list(range(lo, hi + 1)))
                lo, max_windows = hi + 1, max_windows - 1
            self._store(wins, list(self.pool.map(lambda w: fetch(self.node, w[0], w[-1]), wins)))
            self.state["captured"] = lo
            done += sum(len(w) for w in wins)
            self._save()
        return done

    # -- stage 2: compare ----------------------------------------------------
    def ref_source(self, h):
        if self.archive and h <= self.archive_top:
            return "archive", self.archive
        return "public", self.public

    def _node_rows(self, lo, hi):
        rows = self.db.execute("SELECT h, block, app, lrh FROM node WHERE h BETWEEN ? AND ?", (lo, hi))
        return {h: (b, a, r) for h, b, a, r in rows}

    def compare(self, heights, key, force_public=False):
        """Compares the given captured heights with their reference, several
        windows at a time; records a gap where no comparison is possible."""
        jobs = []
        for win in windows(sorted(heights)):
            by_source = {}
            for h in win:
                src = ("public", self.public) if force_public else self.ref_source(h)
                by_source.setdefault(src, []).append(h)
            jobs += [(name, base, hs) for (name, base), hs in by_source.items()]
        results = list(self.pool.map(lambda j: fetch(j[1], j[2][0], j[2][-1]), jobs))
        for (name, _, hs), ref in zip(jobs, results):
            node = self._node_rows(hs[0], hs[-1])
            for h in hs:
                if isinstance(ref, Exception):
                    self._open(key, h, name, str(ref)[:200])
                elif h not in node:
                    self._open(key, h, "node", "not captured")
                elif h not in ref:
                    self._open(key, h, name, "height not served")
                else:
                    self._result(h, "spot-public" if force_public else name, node[h], ref[h])
                    self._close(key, h)

    def _result(self, h, source, node, ref):
        result = "ok" if node == ref else "MISMATCH"
        self._append(f"checks-{h // 1_000_000:02d}.tsv",
                     (h, source, node[0], ref[0], node[1], ref[1], result, utc()))
        if result != "ok":
            self.state["mismatches"] += 1
            self._alert(f"height {h} {source}: node {node} reference {ref}")

    def sample_exec(self):
        try:
            info = get(f"{self.node}/abci_info")["response"]
            h = int(info["last_block_height"])
            # CometBFT JSON encodes these bytes in base64.
            node_app = base64.b64decode(info.get("last_block_app_hash") or "").hex().upper()
        except (Unreachable, KeyError, ValueError):
            return
        _, base = self.ref_source(h + 1)
        ref = fetch(base, h + 1, h + 1)
        if isinstance(ref, Exception) or h + 1 not in ref:
            return
        result = "ok" if ref[h + 1][1] == node_app else "MISMATCH"
        self._append("exec.tsv", (h, node_app, ref[h + 1][1], result, utc()))
        if result != "ok":
            self._alert(f"executed height {h}: node app hash {node_app} header {h + 1} {ref[h + 1][1]}")

    def step(self, max_windows=400):
        """One pass: captures new heights, retries open gaps, then compares
        new captured heights. Returns the number of heights captured or
        compared for the first time."""
        try:
            top = int(get(f"{self.node}/status")["sync_info"]["latest_block_height"])
        except (Unreachable, KeyError, ValueError):
            top = None  # captured heights are still compared
        done = self.capture(top, max_windows) if top is not None else 0
        lag = top - self.state["captured"] + 1 if top is not None else None
        if lag is not None and lag > self.retain // 2 and not self.state["lag_alert"]:
            self.state["lag_alert"] = True
            self._alert(f"capture lag {lag} heights exceeds half of the retain window {self.retain}")
        for key, public in (("open", False), ("spot_open", True)):
            todo = sorted(self.state[key])[: BATCH * self.concurrency]
            if todo:
                self.compare(todo, key, public)
        budget = max_windows
        while self.state["next"] < self.state["captured"] and budget > 0:
            lo = self.state["next"]
            hi = min(lo + BATCH * self.concurrency, self.state["captured"]) - 1
            heights = list(range(lo, hi + 1))
            self.compare(heights, "open")
            spots = [h for h in heights if is_spot(h, self.extra_spots)]
            if spots:
                self.compare(spots, "spot_open", force_public=True)
            self.state["next"] = hi + 1
            done += len(heights)
            budget -= self.concurrency
            self._save()
        self.sample_exec()
        self._save()
        summary = {"utc": utc(), "top": top, "captured": self.state["captured"] - 1,
                   "compared": self.state["next"] - 1, "capture_lag": lag,
                   "open": len(self.state["open"]), "spot_open": len(self.state["spot_open"]),
                   "capture_open": len(self.state["capture_open"]),
                   "mismatches": self.state["mismatches"]}
        with open(os.path.join(self.out, "summary.json"), "w") as f:
            json.dump(summary, f)
        return done


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--node", default="http://127.0.0.1:26657")
    ap.add_argument("--archive", help="archive peer RPC, e.g. http://<ip>:26657")
    ap.add_argument("--public", required=True, help="public RPC with full history")
    ap.add_argument("--out", required=True)
    ap.add_argument("--retain", type=int, default=30000, help="the node's min-retain-blocks")
    ap.add_argument("--concurrency", type=int, default=8)
    ap.add_argument("--interval", type=float, default=5.0)
    ap.add_argument("--spot", type=int, action="append", default=[])
    ap.add_argument("--once", action="store_true")
    args = ap.parse_args(argv)
    archive_top = 0
    if args.archive:
        try:
            archive_top = int(get(f"{args.archive}/status")["sync_info"]["latest_block_height"])
        except (Unreachable, KeyError, ValueError) as err:
            print(f"archive unreachable, using the public RPC only: {err}", file=sys.stderr)
    w = Watcher(args.node, args.public, args.out, args.archive, archive_top, args.spot,
                args.retain, args.concurrency)
    while True:
        n = w.step()
        if args.once:
            return 0
        if n == 0:
            time.sleep(args.interval)


if __name__ == "__main__":
    sys.exit(main())
