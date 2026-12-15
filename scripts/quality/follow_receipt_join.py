#!/usr/bin/env python3
"""Join follower ledgers of one chain into an inclusive height coverage report.

A long replay runs as many `follow --receipts` invocations: bounded chunks,
resumes after an interruption and parallel segments restored from checkpoints.
Each ledger is checked as `follow_receipt_audit.py` checks one, except that a
ledger may end without a complete terminal record: its height records count,
because the follower writes one only after header H+1 authenticated it.
A failed run is rejected. An interrupted run may end with one executed but
unauthenticated height; the run that resumes from it compares that height's
app and results hashes with the next header before it records
`anchor_verified`, so the height counts and is listed in
`resume_verified_heights` (its transaction results are not retained).

Ledgers must not overlap. Where one ledger starts right after another ends,
its baseline (the block hash and app hash it resumed or restored from) and
its anchor's next header must equal the earlier ledger's last height. A
ledger that follows no other ledger must start at genesis or from an anchor
whose block hash is pinned (`--pin HEIGHT=HASH`, an independently checked
header hash). This is a self-consistency audit; see follow-receipts.md.
"""

import argparse
import gzip
import hashlib
import json
from pathlib import Path
import sys

from follow_receipt_audit import (HEIGHT, SCOPE, START, fields, hex_hash, integer,
                                  results_hash, unique_object)
from receipt_coverage import gaps, ranges


def scan(path, chain, candidate, binary):
    """Check one ledger; return its verified heights, anchor and terminal status."""
    start = baseline = None
    anchored, terminal, unverified = False, None, None
    rows, transactions = [], 0
    previous_header = None
    digest = hashlib.sha256()
    opener = gzip.open if Path(path).suffix == ".gz" else open
    with opener(path, "rb") as source:
        for number, raw in enumerate(source, 1):
            digest.update(raw)
            try:
                if not raw.endswith(b"\n") or terminal:
                    raise ValueError("truncated or trailing record")
                row = json.loads(raw, object_pairs_hook=unique_object)
                fields(row, {"schema_version", "event", "time_utc", "data"})
                integer(row["schema_version"], 1, 1, "schema version")
                event, data = row["event"], row["data"]
                if start is None:
                    if event != "run_start":
                        raise ValueError("ledger must start with run_start")
                    fields(data, START)
                    if (data["candidate_commit"] != candidate or data["binary_sha256"] != binary
                            or data["chain_id"] != chain or data["process_proposal_checked"] is not True
                            or data["scope"] != SCOPE):
                        raise ValueError("run identity or verification scope differs")
                    server_count = integer(data["reference_server_count"], 1, 2**64-1, "server count")
                    start = data
                elif baseline is None:
                    if event != "baseline":
                        raise ValueError("missing baseline")
                    fields(data, {"anchor_height", "anchor_block_hash", "anchor_app_hash", "first_execution_height"})
                    anchor = integer(data["anchor_height"], 0, 2**63-2, "anchor height")
                    integer(data["first_execution_height"], anchor+1, anchor+1, "baseline first height")
                    hex_hash(data["anchor_app_hash"])
                    if anchor:
                        hex_hash(data["anchor_block_hash"])
                    elif data["anchor_block_hash"] != "":
                        raise ValueError("genesis anchor has a block hash")
                    baseline, next_height = data, anchor+1
                elif event == "anchor_verified":
                    fields(data, {"height", "reference_header_height", "reference_header_hash"})
                    if not baseline["anchor_height"] or anchored or rows:
                        raise ValueError("unexpected anchor verification")
                    integer(data["height"], next_height-1, next_height-1, "verified anchor")
                    integer(data["reference_header_height"], next_height, next_height, "anchor header height")
                    previous_header = hex_hash(data["reference_header_hash"])
                    anchored = True
                elif event == "height":
                    fields(data, HEIGHT)
                    if baseline["anchor_height"] and not anchored:
                        raise ValueError("missing anchor")
                    if data["executed_height"] > start["requested_stop_height"]:
                        raise ValueError("height beyond the requested stop")
                    integer(data["executed_height"], next_height, next_height, "executed height")
                    integer(data["reference_header_height"], next_height+1, next_height+1, "reference header height")
                    integer(data["reference_server_index"], 0, server_count-1, "reference server index")
                    for key in ("local_block_hash", "local_app_hash", "reference_app_hash", "local_results_hash",
                                "reference_results_hash", "reference_header_hash"):
                        hex_hash(data[key])
                    if previous_header is not None and data["local_block_hash"] != previous_header:
                        raise ValueError("header chain differs")
                    previous_header = data["reference_header_hash"]
                    if data["local_app_hash"] != data["reference_app_hash"]:
                        raise ValueError("app hash differs")
                    count = integer(data["tx_count"], 0, 2**64-1, "transaction count")
                    if (not isinstance(data["tx_results"], list) or count != len(data["tx_results"])
                            or results_hash(data["tx_results"]) != data["local_results_hash"]
                            or data["local_results_hash"] != data["reference_results_hash"]):
                        raise ValueError("transaction-result commitment differs")
                    transactions += count
                    rows.append({key: data[key] for key in ("executed_height", "local_block_hash",
                                                            "local_app_hash", "reference_header_hash")})
                    next_height += 1
                elif event == "run_end":
                    if data.get("status") == "failed" or data.get("execution_error") is not False:
                        raise ValueError("run failed")
                    if data.get("status") not in ("complete", "interrupted"):
                        raise ValueError("unknown run_end status")
                    verified = rows[-1]["executed_height"] if rows else baseline["anchor_height"]
                    executed = data.get("last_executed_height")
                    # An interrupted run may have executed one block whose
                    # next header it never authenticated.
                    tail = 1 if data["status"] == "interrupted" and executed == verified+1 else 0
                    if (rows and data.get("last_verified_height") != verified
                            or executed != verified+tail or data.get("executed_blocks") != len(rows)+tail
                            or data.get("executed_transactions", -1) < transactions
                            or not tail and data.get("executed_transactions") != transactions):
                        raise ValueError("run_end counts differ")
                    terminal, unverified = data["status"], executed if tail else None
                else:
                    raise ValueError("unexpected event")
            except (ValueError, TypeError, KeyError) as error:
                raise ValueError(f"{path}:{number}: {error}") from error
    if start is None:
        raise ValueError(f"{path}: missing run_start")
    if baseline is None:
        # A run that stopped before it established its anchor.
        baseline = {"anchor_height": 0, "anchor_block_hash": "", "anchor_app_hash": ""}
    return {"unverified": unverified, "path": path, "sha256": digest.hexdigest(), "baseline": baseline,
            "rows": rows,
            "first_header": rows[0]["local_block_hash"] if rows else None,
            "transactions": transactions, "terminal": terminal, "anchored": anchored}


def join(paths, chain, candidate, binary, first, last, pins):
    integer(first, 1, 2**63-1, "first height")
    integer(last, first, 2**63-1, "last height")
    scanned = [scan(path, chain, candidate, binary) for path in paths]
    used = sorted((item for item in scanned if item["rows"]),
                  key=lambda item: item["rows"][0]["executed_height"])
    joins, resumed, previous, before = [], [], None, None
    for item in used:
        anchor = item["baseline"]
        height = anchor["anchor_height"]
        if previous is not None and height < previous["executed_height"]:
            raise ValueError(f"{item['path']}: ledgers overlap at {height+1}")
        if (previous is not None and height == previous["executed_height"]+1
                and before["unverified"] == height):
            # The earlier run executed `height` without authenticating it;
            # this run compared its app and results hashes with header
            # height+1 (anchor_verified) before it executed further.
            if anchor["anchor_block_hash"] != previous["reference_header_hash"] or not item["anchored"]:
                raise ValueError(f"{item['path']}: does not continue the state at {height}")
            joins.append({"height": height, "anchor_block_hash": anchor["anchor_block_hash"],
                          "anchor_app_hash": anchor["anchor_app_hash"]})
            resumed.append(height)
        elif previous is not None and height == previous["executed_height"]:
            if (anchor["anchor_block_hash"] != previous["local_block_hash"]
                    or anchor["anchor_app_hash"] != previous["local_app_hash"]
                    or item["first_header"] != previous["reference_header_hash"]):
                raise ValueError(f"{item['path']}: does not continue the state at {height}")
            joins.append({"height": height, "anchor_block_hash": anchor["anchor_block_hash"],
                          "anchor_app_hash": anchor["anchor_app_hash"]})
        elif height and pins.get(height, "").lower() != anchor["anchor_block_hash"]:
            raise ValueError(f"{item['path']}: anchor {height} is not pinned")
        previous, before = item["rows"][-1], item
    heights = sorted([row["executed_height"] for item in used for row in item["rows"]] + resumed)
    heights = [height for height in heights if first <= height <= last]
    covered = ranges(heights)
    missing = gaps(covered, first, last)
    return {
        "schema_version": 1, "scope": "offline joined follower ledger self-consistency",
        "chain_id": chain, "candidate_commit": candidate, "binary_sha256": binary,
        "requested_range": [first, last], "covered_ranges": covered, "missing_ranges": missing,
        "covered_heights": len(heights),
        "transactions": sum(item["transactions"] for item in used),
        "joins": joins, "resume_verified_heights": resumed,
        "ledgers": [{"file": Path(item["path"]).name, "uncompressed_sha256": item["sha256"],
                     "anchor_height": item["baseline"]["anchor_height"],
                     "covered_range": [item["rows"][0]["executed_height"], item["rows"][-1]["executed_height"]]
                     if item["rows"] else None,
                     "transactions": item["transactions"], "terminal": item["terminal"]}
                    for item in sorted(scanned, key=lambda item: (item["baseline"]["anchor_height"],
                                                                  len(item["rows"])))],
        "complete": not missing,
        "qualification_established": False, "network_signature_proof_verified": False,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("ledgers", nargs="+")
    for name in ("chain", "candidate", "binary-sha256"):
        parser.add_argument("--"+name, required=True)
    for name in ("first", "last"):
        parser.add_argument("--"+name, type=int, required=True)
    parser.add_argument("--pin", action="append", default=[], metavar="HEIGHT=HASH")
    args = parser.parse_args()
    try:
        pins = {int(height): value.lower() for height, value in (pin.split("=", 1) for pin in args.pin)}
        result = join(args.ledgers, args.chain, args.candidate, args.binary_sha256, args.first, args.last, pins)
    except (OSError, EOFError, ValueError, TypeError) as error:
        parser.exit(2, str(error)+"\n")
    print(json.dumps(result, indent=1, sort_keys=True))
    sys.exit(0 if result["complete"] else 1)


if __name__ == "__main__":
    main()
