"""Every registered sdk.Msg needs Go success and each error code, or a reason (F1.3)."""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "msg-review.py"
HEADER = "type\toutcome\tclass\treason\n"
SEND = "/cosmos.bank.v1beta1.MsgSend"
PARAMS = "/cosmos.bank.v1beta1.MsgUpdateParams"
OUT = f"""TYPE {SEND} delivered=4 go_ok=1 check_rejected=0
TYPE {PARAMS} delivered=1 go_ok=0 check_rejected=0
TYPE >{SEND} delivered=1 go_ok=0 check_rejected=0
CODE 4 {SEND} sdk/5 detail
CODE 1 {PARAMS} gov/13 detail
ERROR_ACCOUNTING sdk-message-index-v1
HANDLER_ERROR 2 {SEND} sdk/5
HANDLER_ERROR 1 >{SEND} sdk/4
HANDLER_ERROR 1 {PARAMS} gov/13
UNATTRIBUTED_ERROR 1 sdk/5
GOV_EXECUTED {PARAMS} 2
"""
COMPLETE = [
    (SEND, "ok", "observed", "-"),
    (SEND, "sdk/5", "observed", "-"),
    (SEND, "sdk/4", "observed", "-"),
    (SEND, "bank/5", "validated-earlier", "ValidateBasic rejects an invalid denom first"),
    (PARAMS, "ok", "observed", "-"),
    (PARAMS, "gov/13", "observed", "-"),
]
REGISTRY = f"""type\tv10\tv9\trust_handler\tsynth\trecorded_ok\trecorded_fail\tnested_ok\tnested_fail\tproposal_executed\tscenarios
{SEND}\t1\t1\t1\t0\t0\t0\t0\t0\t0\t
{PARAMS}\t1\t1\t1\t0\t0\t0\t0\t0\t0\t
/cosmos.crisis.v1beta1.MsgVerifyInvariant\t0\t0\t0\t0\t0\t0\t0\t0\t0\t
"""


class MsgReviewTests(unittest.TestCase):
    def run_review(self, rows, out=OUT, registry=REGISTRY):
        with tempfile.TemporaryDirectory() as folder:
            folder = Path(folder)
            (folder / "runs").mkdir()
            (folder / "runs" / "deliver-x.out").write_text(out)
            ledger = folder / "ledger.tsv"
            ledger.write_text(HEADER + "".join("\t".join(r) + "\n" for r in rows))
            args = [sys.executable, str(SCRIPT), str(folder / "runs"), "--ledger", str(ledger),
                    "--out", str(folder / "report.md"), "--check"]
            if registry is not None:
                (folder / "rec.tsv").write_text(registry)
                args += ["--recorded", str(folder / "rec.tsv")]
            return subprocess.run(args,
                text=True, capture_output=True)

    def test_complete_ledger_passes_and_counts_nested_and_proposal_outcomes(self):
        result = self.run_review(COMPLETE)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("2 message types", result.stdout)

    def test_proposal_handler_errors_are_observed(self):
        out = OUT + f"GOV_HANDLER_OUTCOME 1 {PARAMS} sdk/18\n"
        rows = COMPLETE + [(PARAMS, "sdk/18", "harness-gap", "harness: needs a passed proposal")]
        result = self.run_review(rows, out=out)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("sdk/18", result.stdout + result.stderr)
        rows = COMPLETE + [(PARAMS, "sdk/18", "observed", "-")]
        result = self.run_review(rows, out=out)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_observed_code_without_a_row_fails(self):
        result = self.run_review([r for r in COMPLETE if r[1] != "sdk/4"])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{SEND} sdk/4: observed but not in the ledger", result.stdout)

    def test_registered_type_without_success_row_fails(self):
        result = self.run_review([r for r in COMPLETE if r[:2] != (PARAMS, "ok")])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{PARAMS} ok: no ledger row", result.stdout)

    def test_required_outcome_not_observed_fails(self):
        out = OUT.replace("GOV_EXECUTED", "GOV_FAILED")
        result = self.run_review(COMPLETE, out)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{PARAMS} ok: required but not observed", result.stdout)

    def test_reason_class_for_an_observed_outcome_is_contradictory(self):
        rows = [r for r in COMPLETE if r[1] != "sdk/5"] + [(SEND, "sdk/5", "defensive", "never")]
        result = self.run_review(rows)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("observed, so it cannot be classified defensive", result.stdout)

    def test_ledger_rows_are_validated(self):
        for rows in ([(SEND, "ok", "maybe", "r")],
                     [(SEND, "sdk5", "observed", "-")],
                     [(SEND, "sdk/5", "defensive", "")],
                     [(SEND, "sdk/5", "harness-gap", "reachable")],
                     [(SEND, "ok", "observed", "-"), (SEND, "ok", "observed", "-")]):
            with self.subTest(rows=rows):
                result = self.run_review(rows)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("ledger line", result.stderr)

    def test_registered_type_absent_from_runs_and_ledger_fails(self):
        staking = "/cosmos.staking.v1beta1.MsgDelegate"
        registry = REGISTRY + f"{staking}\t1\t0\t1\t0\t0\t0\t0\t0\t0\t\n"
        result = self.run_review(COMPLETE, registry=registry)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{staking} ok: no ledger row", result.stdout)
        self.assertNotIn("MsgVerifyInvariant", result.stdout)

    def test_check_needs_the_registry_inventory(self):
        result = self.run_review(COMPLETE, registry=None)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--recorded", result.stderr)

    def test_missing_handler_error_counters_are_rejected(self):
        truncated = OUT.split("ERROR_ACCOUNTING sdk-message-index-v1\n")[0] + "ERROR_ACCOUNTING sdk-message-index-v1\n"
        result = self.run_review(COMPLETE, truncated)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("incomplete handler-error accounting", result.stderr)

    def test_unmeasured_outputs_are_rejected(self):
        result = self.run_review(COMPLETE, OUT.replace("ERROR_ACCOUNTING sdk-message-index-v1\n", "")
                                 .replace("HANDLER_ERROR", "X").replace("UNATTRIBUTED_ERROR", "X"))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not measured", result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
