#!/usr/bin/env python3
"""Judges a genesis run from its run directory (pass or fail per criterion).

Inputs in RUN_DIR (written by watcher.py and sample.sh):
  checks-NN.tsv, exec.tsv, state.json, ALERT   (watcher.py)
  heights.tsv   epoch, node height, catching_up, peers, public tip ("?" if
                the public RPC did not answer)
  starts.tsv    epoch, build commit, reason (one line per node start)
  logs/*.log    the node logs

Pass needs every criterion:
  coverage       every height 1..T has an ok comparison, and every spot
                 height up to T an ok public comparison (T: the node's last
                 sampled height); no open gap
  no-mismatch    no MISMATCH in checks.tsv or exec.tsv, no ALERT file
  switch         the log shows block sync ending and the consensus switch
  no-rollback    the sampled height never goes down, and no start was for a
                 rollback (a rollback is a separate command: it shows as a
                 lower height after a start)
  one-build      every start used the same commit
  follow-24h     after the switch, 24 h of samples at most 10 min apart,
                 at least 90% with a known public tip, each known one with
                 a lag of at most 3 blocks
  upgrades       the node passed every mainnet upgrade height
"""
import argparse
import glob
import json
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from watcher import UPGRADES, is_spot  # noqa: E402

# The celestia-rs strings (blocksync reactor.rs and node.rs), not Go's. Block
# sync must end because it caught up; "reason=Stopped" is a stop height.
SWITCH_LINES = ("Time to switch to consensus reactor!", "block sync finished")
CAUGHT_UP = re.compile(r"block sync finished.*reason=CaughtUp")
MAX_LAG = 3
FOLLOW_S = 24 * 3600
MAX_SAMPLE_GAP_S = 600


def read_tsv(path):
    if not os.path.exists(path):
        return []
    with open(path) as f:
        return [line.rstrip("\n").split("\t") for line in f if line.strip()]


def judge(run, extra_spots=(), upgrades=UPGRADES):
    res = {}
    heights = [(int(float(r[0])), int(r[1]), r[2] == "true", r[4]) for r in read_tsv(os.path.join(run, "heights.tsv"))]
    top = max((h for _, h, _, _ in heights), default=0)
    # One byte per height, so 16 million heights fit in memory.
    ok, spot_ok, bad = bytearray(top + 2), bytearray(top + 2), []
    for path in sorted(glob.glob(os.path.join(run, "checks-*.tsv"))):
        with open(path) as f:
            for line in f:
                r = line.rstrip("\n").split("\t")
                h = int(r[0])
                if r[6] != "ok":
                    bad.append(r[0])
                elif h <= top:
                    (spot_ok if r[1] == "spot-public" else ok)[h] = 1
    state = {}
    if os.path.exists(os.path.join(run, "state.json")):
        with open(os.path.join(run, "state.json")) as f:
            state = json.load(f)
    open_gaps = sorted(set(state.get("open", [])) | set(state.get("spot_open", []))
                       | set(state.get("capture_open", [])))
    missing = [h for h in range(1, top + 1) if not ok[h]]
    spots = set(extra_spots)
    missing_spot = [h for h in range(1, top + 1) if is_spot(h, spots) and not spot_ok[h]]
    res["coverage"] = {
        "pass": top > 0 and not missing and not missing_spot and not open_gaps,
        "top": top, "unchecked": len(missing), "first_unchecked": missing[:5],
        "spot_unchecked": missing_spot[:5], "open_gaps": open_gaps[:5],
    }

    bad_exec = [r[0] for r in read_tsv(os.path.join(run, "exec.tsv")) if r[3] != "ok"]
    alert = os.path.exists(os.path.join(run, "ALERT"))
    res["no-mismatch"] = {"pass": not bad and not bad_exec and not alert,
                          "mismatches": bad[:5], "exec_mismatches": bad_exec[:5], "alert": alert}

    logs = ""
    # logs/ stays on the VM; switch.log (from sample.sh) is in the bucket too.
    for path in sorted(glob.glob(os.path.join(run, "logs", "*.log"))) + glob.glob(os.path.join(run, "switch.log")):
        with open(path, errors="replace") as f:
            logs += f.read()
    res["switch"] = {"pass": all(s in logs for s in SWITCH_LINES) and bool(CAUGHT_UP.search(logs)),
                     "found": [s for s in SWITCH_LINES if s in logs],
                     "caught_up": bool(CAUGHT_UP.search(logs))}

    starts = read_tsv(os.path.join(run, "starts.tsv"))
    went_down = [(a[1], b[1]) for a, b in zip(heights, heights[1:]) if b[1] < a[1]]
    rollback = any("rollback" in r[2].lower() for r in starts if len(r) > 2)
    res["no-rollback"] = {"pass": not went_down and not rollback,
                          "height_decreases": went_down[:5], "rollback_start": rollback}

    builds = sorted({r[1] for r in starts})
    res["one-build"] = {"pass": len(builds) == 1, "builds": builds, "starts": len(starts)}

    follow = [x for x in heights if not x[2]]
    span = (follow[-1][0] - follow[0][0]) if follow else 0
    gaps = [b[0] - a[0] for a, b in zip(follow, follow[1:])]
    known = [(t, h, int(tip)) for t, h, _, tip in follow if tip.isdigit()]
    lags = [tip - h for _, h, tip in known]
    res["follow-24h"] = {
        "pass": span >= FOLLOW_S and (max(gaps) if gaps else FOLLOW_S) <= MAX_SAMPLE_GAP_S
        and len(known) >= 0.9 * len(follow) and all(lag <= MAX_LAG for lag in lags),
        "hours": round(span / 3600, 2), "samples": len(follow), "known_tip": len(known),
        "max_lag": max(lags, default=None), "max_sample_gap_s": max(gaps, default=None),
    }

    res["upgrades"] = {"pass": all(top > u for u in upgrades),
                       "not_crossed": [u for u in upgrades if top <= u]}
    res["pass"] = all(v["pass"] for v in res.values() if isinstance(v, dict))
    return res


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("run")
    ap.add_argument("--spot", type=int, action="append", default=[])
    args = ap.parse_args(argv)
    res = judge(args.run, args.spot)
    print(json.dumps(res, indent=2))
    return 0 if res["pass"] else 1


if __name__ == "__main__":
    sys.exit(main())
