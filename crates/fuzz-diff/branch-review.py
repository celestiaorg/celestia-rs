#!/usr/bin/env python3
"""Apply the reviewed F1.3 reasons to an uncovered-arm inventory.

`branch-report.py` writes every uncovered LLVM branch region as
`review: pending`. This script gives each region of a message handler or ante
decorator (`crates/tier-3-app-modules/x/`) the reason recorded for it in the
review ledger (`branch-review.tsv`), and with `--check` fails while any such
region has none.

A ledger row is keyed by source, not by line number, so it carries forward to
the next profile: `path`, the enclosing `fn`, and the region's source text
with whitespace collapsed (`condition`). `*` as condition matches every region
of that function; `*` as function and condition matches the whole file. The
most specific row wins. Regions inside an inline `#[cfg(test)] mod` are test
code and need no row.

usage: branch-review.py <branches.json> --source <checkout of the profiled
       revision> --ledger crates/fuzz-diff/branch-review.tsv --out <json> [--check]
"""

import argparse
import collections
import json
from pathlib import Path
import re
import sys

SCOPE = "crates/tier-3-app-modules/x/"
COLUMNS = ["path", "fn", "condition", "class", "reason"]
# Why an uncovered arm is not executed by the differential campaigns.
CLASSES = {
    # An earlier check excludes it: the decoder, ValidateBasic, an ante
    # decorator, or a previous check of the same handler.
    "validated-earlier",
    # The state the chain maintains can never satisfy the condition.
    "state-invariant",
    # Internal-consistency guard (corrupt store, overflow of bounded values,
    # decoding state this module wrote) that Go also treats as impossible.
    "defensive",
    # celestia-app does not route or enable it (no route, disabled module,
    # controller-only IBC, parameter fixed by the app).
    "go-disabled",
    # Code that is not a message handler or ante decorator: genesis, export,
    # queries, block hooks, helpers used only by those.
    "outside-scope",
    # Needs chain state or history the generated devnet cannot create
    # (mainnet-only accounts, historical app versions); checked by replay.
    "mainnet-state",
    # LLVM artifact: an uninstantiated or duplicate generic instantiation,
    # or a short-circuit arm the language makes constant.
    "instantiation",
    # Reachable and not yet executed: the reason names the harness change
    # ("harness: ...") that reaches it.
    "harness-gap",
    # Inside an inline test module (assigned automatically).
    "test-code",
}
FN = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?"
                r"(?:extern\s+\"[^\"]*\"\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)")
TEST_MOD = re.compile(r"^\s*#\[cfg\(test\)\]\s*$")
MOD = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{")


def parse_ledger(text):
    lines = text.splitlines()
    if not lines or lines[0].split("\t") != COLUMNS:
        raise ValueError(f"ledger header must be: {' '.join(COLUMNS)}")
    rows = {}
    for number, line in enumerate(lines[1:], 2):
        if not line.strip() or line.startswith("#"):
            continue
        parts = line.split("\t")
        if len(parts) != len(COLUMNS):
            raise ValueError(f"ledger line {number}: expected {len(COLUMNS)} columns")
        path, fn, condition, cls, reason = (p.strip() for p in parts)
        if cls not in CLASSES or cls == "test-code":
            raise ValueError(f"ledger line {number}: unknown class {cls!r}")
        if not reason:
            raise ValueError(f"ledger line {number}: empty reason")
        if cls == "harness-gap" and "harness:" not in reason:
            raise ValueError(f"ledger line {number}: a harness gap must name the change (harness: ...)")
        if fn == "*" and condition != "*":
            raise ValueError(f"ledger line {number}: a file row needs condition *")
        key = (path, fn, condition)
        if key in rows:
            raise ValueError(f"ledger line {number}: duplicate row {key}")
        rows[key] = {"class": cls, "reason": reason, "line": number}
    return rows


class Source:
    """Enclosing functions and inline test modules of one file."""

    def __init__(self, text):
        self.lines = text.splitlines()
        self.fns = [(i + 1, m.group(1)) for i, line in enumerate(self.lines)
                    for m in [FN.match(line)] if m]
        self.tests = []
        for i, line in enumerate(self.lines):
            if TEST_MOD.match(line):
                for j in range(i + 1, min(i + 4, len(self.lines))):
                    if MOD.match(self.lines[j]):
                        self.tests.append((j + 1, self.block_end(j)))
                        break

    def block_end(self, start):
        """Line of the brace closing the first block opened on line `start`."""
        depth = 0
        for number in range(start, len(self.lines)):
            line = re.sub(r"'(?:\\.|[^\\'])'", "''", self.lines[number])
            line = re.sub(r'"(?:\\.|[^\\"])*"', '""', line).split("//")[0]
            for char in line:
                depth += {"{": 1, "}": -1}.get(char, 0)
                if depth == 0 and char == "}":
                    return number + 1
        return len(self.lines)

    def function(self, line):
        name = None
        for number, fn in self.fns:
            if number > line:
                break
            name = fn
        return name or "<module>"

    def in_test(self, line):
        return any(start <= line <= end for start, end in self.tests)

    def text(self, start, end):
        (l1, c1), (l2, c2) = start, end
        if l1 == l2:
            parts = [self.lines[l1 - 1][c1 - 1:c2 - 1]]
        else:
            parts = ([self.lines[l1 - 1][c1 - 1:]] + self.lines[l1:l2 - 1]
                     + [self.lines[l2 - 1][:c2 - 1]])
        return " ".join(" ".join(parts).split())


def region_key(root, path, region, cache=None):
    cache = {} if cache is None else cache
    if path not in cache:
        cache[path] = Source((Path(root) / path).read_text())
    src = cache[path]
    return src.function(region["start"][0]), src.text(region["start"], region["end"])


def apply(inventory, root, ledger):
    cache, used = {}, set()
    summary = collections.Counter()
    by_class = collections.Counter()
    pending = []
    for path, entry in sorted(inventory["files"].items()):
        for region in entry["uncovered"]:
            if not path.startswith(SCOPE):
                summary["out_of_scope_regions"] += 1
                continue
            fn, condition = region_key(root, path, region, cache)
            region["fn"], region["condition"] = fn, condition
            if cache[path].in_test(region["start"][0]):
                region["review"] = {"class": "test-code", "reason": "inline #[cfg(test)] module"}
            else:
                for key in ((path, fn, condition), (path, fn, "*"), (path, "*", "*")):
                    if key in ledger:
                        used.add(key)
                        row = ledger[key]
                        region["review"] = {"class": row["class"], "reason": row["reason"]}
                        break
                else:
                    region["review"] = "pending"
                    pending.append((path, region["start"][0], fn, condition))
                    summary["pending_regions"] += 1
                    continue
            summary["reviewed_regions"] += 1
            by_class[region["review"]["class"]] += 1
    out = dict(inventory)
    out["review_summary"] = {
        "scope": SCOPE,
        "pending_regions": summary["pending_regions"],
        "reviewed_regions": summary["reviewed_regions"],
        "out_of_scope_regions": summary["out_of_scope_regions"],
        "by_class": dict(sorted(by_class.items())),
        "unused_ledger_rows": sorted("\t".join(k) for k in ledger if k not in used),
        "pending": [f"{p}:{line} {fn}: {cond}" for p, line, fn, cond in pending],
    }
    out["qualification"] = ("pending: uncovered handler/ante regions lack a reviewed reason"
                            if pending else "every uncovered handler/ante region has a reviewed reason")
    return out


def main():
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("inventory", type=Path)
    parser.add_argument("--source", type=Path, required=True)
    parser.add_argument("--ledger", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    ledger = parse_ledger(args.ledger.read_text())
    out = apply(json.loads(args.inventory.read_text()), args.source, ledger)
    args.out.write_text(json.dumps(out, indent=2, sort_keys=True) + "\n")
    s = out["review_summary"]
    print(f"reviewed {s['reviewed_regions']} uncovered handler/ante regions; "
          f"{s['pending_regions']} pending; by class {s['by_class']}")
    for row in s["unused_ledger_rows"]:
        print(f"unused ledger row (no uncovered region matches): {row}")
    for row in s["pending"]:
        print(f"pending: {row}")
    if args.check and s["pending"]:
        sys.exit(1)


if __name__ == "__main__":
    main()
