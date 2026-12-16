#!/usr/bin/env python3
"""Per-message outcome review of a coverage run (MILESTONES.md F1.3).

F1.3 requires that Go executed every registered `sdk.Msg` type in `deliver`
successfully and with each of its error codes. The ledger
(`crates/fuzz-diff/msg-review.tsv`) lists, per type URL, the success outcome
`ok` and every error code (`codespace/code`) its handler can return. Each row
is either `observed` (this run must show it) or carries the reason the
campaigns cannot produce it, with the classes of `branch-review.py`.

Observed, from the `deliver` outputs of `coverage.sh`:
* `ok`: Go code 0 at top level or nested in `MsgExec` (`TYPE ... go_ok`), or
  executed by a passed proposal (`GOV_EXECUTED`); with `--recorded`, also
  the recorded scenario columns of `fuzz-diff coverage`.
* an error code: `HANDLER_ERROR` of the type at top level or nested in
  `MsgExec` (`>` type), or the outcome of a message that a passed scripted
  proposal executed (`GOV_HANDLER_OUTCOME`, checked against Go's
  `failed on execution` log by the `deliver` script expectations).
* `observed-ante` rows: the code finalized for a transaction whose first
  message is the type (`CODE`); for errors an ante decorator returns for that
  message, which carry no handler index.

The registered types come from the `fuzz-diff coverage` table given with
`--recorded` (rows registered at app version 9 or 10), not from the run, so a
type that no campaign sends still needs its rows. Each delivery output must
account for every failed transaction: its `CODE` totals must equal its
`HANDLER_ERROR` plus `UNATTRIBUTED_ERROR` totals, as in `coverage-table.py`.

`--check` needs `--recorded`. It fails when a registered type has no `ok`
row, a required outcome was not observed, an observed handler error code has
no row, or a reason class is given for an outcome the run did observe.

usage: msg-review.py <coverage out-dir> --ledger msg-review.tsv --out report.md
       [--recorded rec.tsv] [--check]
"""

import argparse
import collections
import glob
from pathlib import Path
import re
import sys

COLUMNS = ["type", "outcome", "class", "reason"]
REASONS = {"validated-earlier", "state-invariant", "defensive", "go-disabled",
           "outside-scope", "mainnet-state", "instantiation", "harness-gap"}
OBSERVED = {"observed", "observed-ante"}
OUTCOME = re.compile(r"^(ok|[A-Za-z0-9_-]+/[0-9]+)$")


def parse_ledger(text):
    lines = text.splitlines()
    if not lines or lines[0].split("\t") != COLUMNS:
        raise ValueError(f"ledger header must be: {' '.join(COLUMNS)}")
    rows = {}
    for number, line in enumerate(lines[1:], 2):
        if not line.strip() or line.startswith("#"):
            continue
        parts = [p.strip() for p in line.split("\t")]
        if len(parts) != len(COLUMNS):
            raise ValueError(f"ledger line {number}: expected {len(COLUMNS)} columns")
        kind, outcome, cls, reason = parts
        if not kind.startswith("/") or not OUTCOME.match(outcome):
            raise ValueError(f"ledger line {number}: bad type or outcome")
        if cls not in REASONS | OBSERVED:
            raise ValueError(f"ledger line {number}: unknown class {cls!r}")
        if cls in REASONS and not reason.strip("-"):
            raise ValueError(f"ledger line {number}: empty reason")
        if cls == "harness-gap" and "harness:" not in reason:
            raise ValueError(f"ledger line {number}: a harness gap must name the change (harness: ...)")
        if cls == "observed-ante" and outcome == "ok":
            raise ValueError(f"ledger line {number}: observed-ante is for error codes")
        if (kind, outcome) in rows:
            raise ValueError(f"ledger line {number}: duplicate row {kind} {outcome}")
        rows[(kind, outcome)] = (cls, reason)
    return rows


def observe(out_dir, recorded=None):
    types, ok = set(), collections.Counter()
    handler, first = collections.Counter(), collections.Counter()
    outputs = measured = 0
    for path in sorted(glob.glob(f"{out_dir}/*.out")):
        text = Path(path).read_text(errors="replace")
        if not re.search(r"^(TYPE|CODE) ", text, re.M):
            continue
        outputs += 1
        marked = "\nERROR_ACCOUNTING sdk-message-index-v1\n" in "\n" + text
        measured += marked
        tx_errors = sum(int(line.split()[1]) for line in text.splitlines()
                        if line.startswith("CODE "))
        indexed = sum(int(line.split()[1]) for line in text.splitlines()
                      if line.startswith(("HANDLER_ERROR ", "UNATTRIBUTED_ERROR ")))
        if marked and tx_errors != indexed:
            raise ValueError(f"incomplete handler-error accounting: {path}: {tx_errors} "
                             f"transaction errors != {indexed} indexed/unattributed errors")
        for line in text.splitlines():
            parts = line.split()
            if line.startswith("TYPE "):
                kind = parts[1]
                kv = dict(p.split("=", 1) for p in parts[2:] if "=" in p)
                base = kind.lstrip(">")
                if not kind.startswith(">") and kind != "<undecodable>":
                    types.add(kind)
                ok[base] += int(kv.get("go_ok", 0))
            elif line.startswith("HANDLER_ERROR "):
                handler[(parts[2].lstrip(">"), parts[3])] += int(parts[1])
            elif line.startswith("GOV_EXECUTED "):
                ok[parts[1]] += int(parts[2])
            elif line.startswith("GOV_HANDLER_OUTCOME ") and len(parts) == 4:
                if parts[3] == "ok":
                    ok[parts[2]] += int(parts[1])
                else:
                    handler[(parts[2], parts[3])] += int(parts[1])
            elif line.startswith("CODE ") and len(parts) >= 4:
                first[(parts[2], parts[3])] += int(parts[1])
    if outputs and measured != outputs:
        raise ValueError(f"handler errors not measured in {outputs - measured}/{outputs} delivery outputs")
    registry = set()
    if recorded:
        lines = Path(recorded).read_text().splitlines()
        header = lines[0].split("\t")
        for line in lines[1:]:
            row = dict(zip(header, line.split("\t")))
            for col in ("recorded_ok", "nested_ok", "proposal_executed"):
                ok[row.get("type", "")] += int(row.get(col) or 0)
            if "1" in (row.get("v10"), row.get("v9")):
                registry.add(row["type"])
    return types, ok, handler, first, registry


def review(ledger, types, ok, handler, first, registry):
    problems, table = [], []
    registered = types | registry | {kind for kind, _ in ledger}
    for kind in sorted(registered):
        if (kind, "ok") not in ledger:
            problems.append(f"{kind} ok: no ledger row")
    for (kind, code), n in sorted(handler.items()):
        if (kind, code) not in ledger:
            problems.append(f"{kind} {code}: observed but not in the ledger ({n} handler errors)")
    for (kind, outcome), (cls, reason) in sorted(ledger.items()):
        if outcome == "ok":
            seen = ok[kind]
        elif cls == "observed-ante":
            seen = handler[(kind, outcome)] + first[(kind, outcome)]
        else:
            seen = handler[(kind, outcome)]
        if cls in OBSERVED and not seen:
            problems.append(f"{kind} {outcome}: required but not observed")
        if cls in REASONS and seen:
            problems.append(f"{kind} {outcome}: observed, so it cannot be classified {cls}")
        table.append((kind, outcome, cls, seen, reason))
    return registered, problems, table


def main():
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("out_dir")
    parser.add_argument("--ledger", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--recorded", type=Path)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    if args.check and not args.recorded:
        print("--check needs --recorded (the `fuzz-diff coverage` table) for the registered types",
              file=sys.stderr)
        sys.exit(2)
    try:
        ledger = parse_ledger(args.ledger.read_text())
        observed = observe(args.out_dir, args.recorded)
    except ValueError as error:
        print(error, file=sys.stderr)
        sys.exit(2)
    registered, problems, table = review(ledger, *observed)
    classes = collections.Counter(cls for _, _, cls, _, _ in table)
    lines = ["| message | outcome | class | observed | reason |", "|---|---|---|---:|---|"]
    lines += [f"| `{k}` | {o} | {c} | {n} | {r if r != '-' else ''} |" for k, o, c, n, r in table]
    args.out.write_text("\n".join(lines) + "\n")
    print(f"{len(registered)} message types; {len(table)} reviewed outcomes; "
          f"by class {dict(sorted(classes.items()))}; {len(problems)} problems")
    for problem in problems:
        print(f"problem: {problem}")
    if args.check and problems:
        sys.exit(1)


if __name__ == "__main__":
    main()
