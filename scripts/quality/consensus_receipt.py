#!/usr/bin/env python3
"""Receipts of the F1.7 consensus volume run (scripts/fuzz/consensus-cloud.sh).

`vm` writes one VM's receipt: the source commit, the Go oracle's identity
(size, SHA-256 and protobuf-go seed from oracle_provenance.py, the Go
toolchain and the celestia-core release from `go version -m`) and, for each
shard (one `fuzz-diff --ops <op>` process), its seed, input target, inputs,
Go accepts, mismatches and status:

  ok        exit 0 and a `done:` line, no mismatch
  mismatch  exit 1 and at least one mismatch signature
  timeout   killed at the deadline (exit 124 or 137): an input hung
  crash     any other exit (panic, oracle stopped, signal)
  skipped   not started: the run's deadline had passed
  missing   started but left no exit status (the VM stopped)

`aggregate` sums the shards of every VM receipt per op and says whether each
op reached the input target with zero mismatches, crashes and timeouts, on one
source commit, one oracle binary and the expected celestia-core release.
It exits 0 when every op qualifies, 1 when not, 2 for invalid receipts.
"""

import argparse
import json
from pathlib import Path
import re
import sys

from oracle_provenance import provenance

DONE = re.compile(r"^done: (\d+) inputs in ([0-9.]+)s; per op \(inputs, Go accepts\): \{(.*)\}$",
                  re.MULTILINE)
PER_OP = re.compile(r'"([^"]+)": \((\d+), (\d+)\)')
SIGNATURE = re.compile(r"^ *(\d+)  (\S+: .*)$")
STATUSES = ("ok", "mismatch", "timeout", "crash", "skipped", "missing")
KILLED = (124, 137)


def parse_run(stderr):
    """The final `done:` line of a fuzz-diff run and its mismatch signatures."""
    matches = list(DONE.finditer(stderr))
    if not matches:
        return None
    done = matches[-1]
    ops = {op: {"inputs": int(n), "go_accepts": int(ok)} for op, n, ok in PER_OP.findall(done[3])}
    signatures = {}
    for line in stderr[done.end():].splitlines():
        match = SIGNATURE.match(line)
        if match:
            signatures[match[2]] = signatures.get(match[2], 0) + int(match[1])
    return {"inputs": int(done[1]), "seconds": float(done[2]), "ops": ops, "signatures": signatures}


def build_identity(build_info):
    """Go toolchain and celestia-core release of an oracle (`go version -m`)."""
    go = re.search(r"^\S.*: (go[0-9][^\s]*)\s*$", build_info, re.MULTILINE)
    core = re.search(r"^\s*dep\s+github\.com/cometbft/cometbft\s+\S+\s*\n"
                     r"\s*=>\s+github\.com/celestiaorg/celestia-core\s+(v\S+)", build_info,
                     re.MULTILINE)
    return {"go": go[1] if go else None, "celestia_core": core[1] if core else None}


def shard_receipt(meta, stderr, exit_code, skipped=False):
    """One shard: `meta` holds op, shard, seed, iters and app_version."""
    receipt = {
        "op": meta["op"],
        "shard": int(meta["shard"]),
        "seed": int(meta["seed"]),
        "iters": int(meta["iters"]),
        "inputs": 0,
        "go_accepts": 0,
        "mismatches": 0,
        "mismatch_signatures": [],
        "exit_code": exit_code,
        "seconds": None,
    }
    if exit_code is None:
        receipt["status"] = "skipped" if skipped else "missing"
        return receipt
    run = parse_run(stderr)
    if run is not None:
        if set(run["ops"]) - {meta["op"]}:
            raise ValueError(f"shard {meta['op']}-{meta['shard']} reports other ops: {sorted(run['ops'])}")
        own = run["ops"].get(meta["op"], {"inputs": 0, "go_accepts": 0})
        receipt.update(inputs=own["inputs"], go_accepts=own["go_accepts"], seconds=run["seconds"],
                       mismatches=sum(run["signatures"].values()),
                       mismatch_signatures=sorted(run["signatures"]))
    if exit_code in KILLED:
        receipt["status"] = "timeout"
    elif run is not None and exit_code == 0 and not run["signatures"]:
        receipt["status"] = "ok"
    elif run is not None and exit_code == 1 and run["signatures"]:
        receipt["status"] = "mismatch"
    else:
        receipt["status"] = "crash"
    return receipt


def vm_receipt(name, run_dir, oracle, build_info, commit, clean, app_version):
    oracle_record = provenance([f"fuzzoracle-v{app_version}={oracle}"])["binaries"]
    (label, record), = oracle_record.items()
    shards = []
    for folder in sorted(Path(run_dir, "shards").iterdir()):
        meta = json.loads((folder / "meta.json").read_text())
        err = folder / "err"
        exit_file = folder / "exit"
        exit_code = int(exit_file.read_text().strip()) if exit_file.exists() else None
        shards.append(shard_receipt(meta, err.read_text(errors="replace") if err.exists() else "",
                                    exit_code, skipped=(folder / "skipped").exists()))
    return {
        "schema_version": 1,
        "vm": name,
        "app_version": app_version,
        "source": {"commit": commit, "clean": clean},
        "oracle": {"label": label, "sha256": record["sha256"], "size": record["size"],
                   "protobuf_go_detrand": record["protobuf_go_detrand"],
                   **build_identity(build_info)},
        "shards": shards,
    }


def aggregate(receipts, target, ops, expect_core, expect_commit=None):
    if not receipts:
        raise ValueError("no receipts")
    reasons = []
    for receipt in receipts:
        if receipt.get("schema_version") != 1:
            raise ValueError(f"unknown receipt schema in {receipt.get('vm')!r}")
    commits = sorted({r["source"]["commit"] for r in receipts})
    if len(commits) != 1:
        reasons.append(f"VMs ran different source commits: {commits}")
    elif expect_commit and commits[0] != expect_commit:
        reasons.append(f"source commit {commits[0]} is not the expected {expect_commit}")
    if not all(r["source"]["clean"] for r in receipts):
        reasons.append("a VM ran a source tree with uncommitted changes")
    oracles = sorted({r["oracle"]["sha256"] for r in receipts})
    if len(oracles) != 1:
        reasons.append(f"VMs ran different oracle binaries: {oracles}")
    cores = sorted({str(r["oracle"]["celestia_core"]) for r in receipts})
    if cores != [expect_core]:
        reasons.append(f"oracle celestia-core {cores}, expected {expect_core}")
    versions = sorted({r["app_version"] for r in receipts})
    if len(versions) != 1:
        reasons.append(f"VMs ran different app versions: {versions}")

    per_op = {op: {"target": target, "inputs": 0, "go_accepts": 0, "mismatches": 0,
                   "mismatch_signatures": set(), "crashes": 0, "timeouts": 0, "shards": 0,
                   "incomplete_shards": 0, "seeds": []} for op in ops}
    seen = set()
    for receipt in receipts:
        for s in receipt["shards"]:
            if s["op"] not in per_op:
                raise ValueError(f"{receipt['vm']}: op {s['op']} is not in the op list")
            if s["status"] not in STATUSES:
                raise ValueError(f"{receipt['vm']}: unknown shard status {s['status']!r}")
            for key in (("shard", s["op"], s["shard"]), ("seed", s["op"], s["seed"])):
                if key in seen:
                    raise ValueError(f"{receipt['vm']}: {key[0]} {key[2]} of {key[1]} appears twice")
                seen.add(key)
            op = per_op[s["op"]]
            op["inputs"] += s["inputs"]
            op["go_accepts"] += s["go_accepts"]
            op["mismatches"] += s["mismatches"]
            op["mismatch_signatures"].update(s["mismatch_signatures"])
            op["crashes"] += s["status"] == "crash"
            op["timeouts"] += s["status"] == "timeout"
            op["incomplete_shards"] += s["status"] in ("skipped", "missing") or (
                s["status"] == "ok" and s["inputs"] < s["iters"])
            op["shards"] += 1
            op["seeds"].append(s["seed"])
    for op in per_op.values():
        op["seeds"].sort()
        op["mismatch_signatures"] = sorted(op["mismatch_signatures"])
        op["reached"] = (op["inputs"] >= target and op["mismatches"] == 0
                         and op["crashes"] == 0 and op["timeouts"] == 0)
    first = receipts[0]
    return {
        "schema_version": 1,
        "criterion": "MILESTONES.md F1.7: each consensus op clean for its input target",
        "target_inputs_per_op": target,
        "source_commit": commits[0] if len(commits) == 1 else None,
        "app_version": first["app_version"],
        "oracle": {k: first["oracle"].get(k) for k in
                   ("label", "sha256", "size", "go", "celestia_core", "protobuf_go_detrand")},
        "vms": sorted(r["vm"] for r in receipts),
        "ops": per_op,
        "reasons": reasons,
        "qualified": not reasons and all(op["reached"] for op in per_op.values()),
    }


def markdown(agg):
    oracle = agg["oracle"]
    lines = [
        f"## F1.7 consensus volume: {len(agg['ops'])} ops, target {agg['target_inputs_per_op']} inputs each",
        "",
        f"- source commit: `{agg['source_commit']}`",
        f"- app version {agg['app_version']}, oracle `{oracle['label']}` sha256 `{oracle['sha256']}`, "
        f"celestia-core {oracle['celestia_core']}, {oracle['go']}",
        f"- VMs: {', '.join(agg['vms'])}",
        f"- qualified: {'yes' if agg['qualified'] else 'no'}",
    ]
    lines += [f"- not qualified: {reason}" for reason in agg["reasons"]]
    lines += [
        "",
        "| Op | Target | Inputs | Go accepts | Mismatches | Crashes or timeouts | Shards | Reached |",
        "|---|---:|---:|---:|---:|---:|---:|---|",
    ]
    for name, op in sorted(agg["ops"].items()):
        lines.append(f"| `{name}` | {op['target']} | {op['inputs']} | {op['go_accepts']} | "
                     f"{op['mismatches']} | {op['crashes'] + op['timeouts']} | {op['shards']} | "
                     f"{'yes' if op['reached'] else 'no'} |")
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    one = sub.add_parser("vm", help="write one VM's receipt")
    one.add_argument("--vm", required=True)
    one.add_argument("--run-dir", type=Path, required=True)
    one.add_argument("--oracle", type=Path, required=True)
    one.add_argument("--build-info", type=Path, required=True, help="`go version -m` of the oracle")
    one.add_argument("--commit", required=True)
    one.add_argument("--clean", action="store_true", help="the source tree had no changes")
    one.add_argument("--app-version", type=int, required=True)
    one.add_argument("--out", type=Path, required=True)
    agg = sub.add_parser("aggregate", help="sum VM receipts per op")
    agg.add_argument("--target", type=int, required=True, help="inputs each op must reach")
    agg.add_argument("--ops", required=True, help="comma-separated op list")
    agg.add_argument("--expect-core", required=True, help="celestia-core release, e.g. v0.42.8")
    agg.add_argument("--expect-commit")
    agg.add_argument("--out-json", type=Path)
    agg.add_argument("--out-md", type=Path)
    agg.add_argument("receipts", type=Path, nargs="+")
    args = parser.parse_args()
    try:
        if args.command == "vm":
            receipt = vm_receipt(args.vm, args.run_dir, args.oracle, args.build_info.read_text(),
                                 args.commit, args.clean, args.app_version)
            args.out.write_text(json.dumps(receipt, indent=2, sort_keys=True) + "\n")
            return 0
        if args.target < 1:
            raise ValueError("--target must be positive")
        receipts = [json.loads(path.read_text()) for path in args.receipts]
        result = aggregate(receipts, args.target, args.ops.split(","), args.expect_core,
                           args.expect_commit)
    except (OSError, ValueError, KeyError, TypeError) as error:
        parser.exit(2, f"consensus receipt: {error!r}\n")
    text = markdown(result)
    if args.out_json:
        args.out_json.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
    if args.out_md:
        args.out_md.write_text(text)
    print(text, end="")
    return 0 if result["qualified"] else 1


if __name__ == "__main__":
    sys.exit(main())
