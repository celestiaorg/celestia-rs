"""Every uncovered handler or ante arm needs a reviewed reason (F1.3)."""

import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPTS = Path(__file__).resolve().parents[1]
SCRIPT = SCRIPTS / "branch-review.py"
spec = importlib.util.spec_from_file_location("branch_review", SCRIPT)
review = importlib.util.module_from_spec(spec)
spec.loader.exec_module(review)

HANDLER = "crates/tier-3-app-modules/x/bank/src/lib.rs"
SOURCE = """pub fn send(amount: u64, limit: u64) -> Result<(), E> {
    if amount > limit {
        return Err(E::Limit);
    }
    let ok = check(amount)
        && amount != 0;
    Ok(())
}

fn other() {
    if amount > limit { x() }
}

#[cfg(test)]
mod tests {
    #[test]
    fn t() {
        if x == '}' { y() }
        if z { w() }
    }
}
"""


def region(start, end, arms=("true",)):
    return {"start": list(start), "end": list(end), "uncovered_arms": list(arms),
            "true_count": 0, "false_count": 1, "review": "pending"}


def inventory(regions, path=HANDLER):
    return {"schema_version": 1, "count": 2 * len(regions), "covered": 0,
            "files": {path: {"count": 2 * len(regions), "covered": 0, "uncovered": regions}}}


class BranchReviewTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        path = self.root / HANDLER
        path.parent.mkdir(parents=True)
        path.write_text(SOURCE)

    def tearDown(self):
        self.tmp.cleanup()

    def ledger(self, rows):
        return review.parse_ledger(
            "path\tfn\tcondition\tclass\treason\n"
            + "".join("\t".join(row) + "\n" for row in rows))

    def test_key_is_enclosing_function_and_normalized_condition(self):
        key = review.region_key(self.root, HANDLER, region((5, 14), (6, 23)))
        self.assertEqual(key, ("send", "check(amount) && amount != 0"))
        self.assertEqual(review.region_key(self.root, HANDLER, region((2, 8), (2, 22))),
                         ("send", "amount > limit"))

    def test_same_condition_in_another_function_is_a_separate_key(self):
        led = self.ledger([(HANDLER, "send", "amount > limit", "validated-earlier",
                            "ValidateBasic bounds amount")])
        out = review.apply(inventory([region((2, 8), (2, 22)), region((11, 8), (11, 22))]),
                           self.root, led)
        arms = out["files"][HANDLER]["uncovered"]
        self.assertEqual(arms[0]["review"]["class"], "validated-earlier")
        self.assertEqual(arms[1]["review"], "pending")
        self.assertEqual(out["review_summary"]["pending_regions"], 1)

    def test_inline_test_module_is_classified_without_a_ledger_row(self):
        out = review.apply(inventory([region((18, 12), (18, 20)), region((19, 12), (19, 13))]),
                           self.root, self.ledger([]))
        for arm in out["files"][HANDLER]["uncovered"]:
            self.assertEqual(arm["review"]["class"], "test-code")
        self.assertEqual(out["review_summary"]["pending_regions"], 0)

    def test_function_and_file_wildcards_have_lower_precedence(self):
        led = self.ledger([
            (HANDLER, "*", "*", "outside-scope", "file"),
            (HANDLER, "other", "*", "defensive", "function"),
            (HANDLER, "send", "amount > limit", "harness-gap", "exact; harness: add generator X")])
        out = review.apply(inventory([region((2, 8), (2, 22)), region((11, 8), (11, 22)),
                                      region((5, 14), (6, 23))]), self.root, led)
        got = [a["review"]["class"] for a in out["files"][HANDLER]["uncovered"]]
        self.assertEqual(got, ["harness-gap", "defensive", "outside-scope"])

    def test_unknown_class_empty_reason_and_duplicate_rows_are_rejected(self):
        for rows in ([(HANDLER, "send", "x", "probably-fine", "r")],
                     [(HANDLER, "send", "x", "defensive", "")],
                     [(HANDLER, "send", "x", "defensive", "a"), (HANDLER, "send", "x", "defensive", "b")]):
            with self.subTest(rows=rows), self.assertRaises(ValueError):
                self.ledger(rows)

    def test_harness_gap_must_name_the_change(self):
        with self.assertRaises(ValueError):
            self.ledger([(HANDLER, "send", "x", "harness-gap", "reachable")])

    def test_out_of_scope_files_are_left_pending_but_not_checked(self):
        other = "crates/tier-4-runtime/p2p/src/lib.rs"
        (self.root / other).parent.mkdir(parents=True)
        (self.root / other).write_text(SOURCE)
        inv = inventory([region((2, 8), (2, 22))], other)
        out = review.apply(inv, self.root, self.ledger([]))
        self.assertEqual(out["review_summary"]["pending_regions"], 0)
        self.assertEqual(out["review_summary"]["out_of_scope_regions"], 1)

    def test_check_fails_on_pending_and_reports_unused_rows(self):
        inv = self.root / "inv.json"
        inv.write_text(json.dumps(inventory([region((2, 8), (2, 22)), region((11, 8), (11, 22))])))
        led = self.root / "ledger.tsv"
        led.write_text("path\tfn\tcondition\tclass\treason\n"
                       f"{HANDLER}\tsend\tamount > limit\tdefensive\tr\n"
                       f"{HANDLER}\tgone\tx\tdefensive\tr\n")
        args = [sys.executable, str(SCRIPT), str(inv), "--source", str(self.root),
                "--ledger", str(led), "--out", str(self.root / "out.json")]
        result = subprocess.run(args + ["--check"], text=True, capture_output=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("other", result.stdout + result.stderr)
        self.assertIn("unused ledger row", result.stdout + result.stderr)
        led.write_text(led.read_text() + f"{HANDLER}\tother\tamount > limit\tdefensive\tr\n")
        result = subprocess.run(args + ["--check"], text=True, capture_output=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(json.loads((self.root / "out.json").read_text())
                         ["review_summary"]["by_class"], {"defensive": 2})


if __name__ == "__main__":
    unittest.main()
