#!/usr/bin/env python3
"""Tests for flaky_tests.py: finding and reporting tests that passed on retry."""

from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).parent))
import flaky_tests as ft  # noqa: E402

JUNIT = Path(__file__).parent / "testdata" / "nextest-junit-flaky.xml"


class FindTests(unittest.TestCase):
    # A test with a flakyFailure passed on retry and is flaky; a test that
    # failed every try (failure + rerunFailure) is not flaky, it failed.
    def test_only_tests_that_passed_on_retry_are_flaky(self):
        found = ft.find_flaky([JUNIT])
        self.assertEqual([f.name for f in found], ["demo tests::flaky_once"])

    # The first failure message is kept, so the report says how it failed.
    def test_the_failure_message_is_kept(self):
        found = ft.find_flaky([JUNIT])
        self.assertIn("panicked at src/lib.rs:6:60", found[0].message)

    # A missing report (the test step did not run) is not an error.
    def test_a_missing_file_gives_no_flaky_tests(self):
        self.assertEqual(ft.find_flaky([Path("/nonexistent/junit.xml")]), [])

    # Two runs that both report the same flaky test list it once.
    def test_duplicates_across_files_are_merged(self):
        self.assertEqual(len(ft.find_flaky([JUNIT, JUNIT])), 1)

    # Nextest records a retried attempt that errored (for example a timeout)
    # as flakyError: that test also passed on retry and is flaky. One that
    # errored on every try ends in error and is not flaky.
    def test_a_flaky_error_is_flaky_and_a_final_error_is_not(self):
        xml = """<testsuites><testsuite name="demo">
<testcase classname="demo" name="tests::timed_out_once">
<flakyError message="test timed out" type="test timeout"/></testcase>
<testcase classname="demo" name="tests::timed_out_always">
<error message="test timed out" type="test timeout"/>
<rerunError message="test timed out" type="test timeout"/></testcase>
</testsuite></testsuites>"""
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "junit.xml"
            path.write_text(xml)
            found = ft.find_flaky([path])
        self.assertEqual([(f.name, f.message) for f in found], [("demo tests::timed_out_once", "test timed out")])


class ReportTests(unittest.TestCase):
    # The job summary names every flaky test and says the job still passed.
    def test_summary_lists_each_flaky_test(self):
        found = ft.find_flaky([JUNIT])
        text = ft.summary(found, "https://example.com/run/1")
        self.assertIn("`demo tests::flaky_once`", text)
        self.assertIn("https://example.com/run/1", text)

    # No flaky tests, no summary: a clean run adds nothing to the page.
    def test_no_flaky_tests_give_no_summary(self):
        self.assertEqual(ft.summary([], "https://example.com/run/1"), "")

    # Each flaky test becomes a GitHub warning annotation.
    def test_annotations_are_warnings(self):
        found = ft.find_flaky([JUNIT])
        lines = ft.annotations(found)
        self.assertEqual(len(lines), 1)
        self.assertTrue(lines[0].startswith("::warning title=Flaky test::"))

    # The issue title is stable per test, so later runs find the same issue.
    def test_issue_title_is_stable(self):
        found = ft.find_flaky([JUNIT])
        self.assertEqual(ft.issue_title(found[0]), "Flaky test: demo tests::flaky_once")

    # main() writes the summary file and exits 0 even with flaky tests:
    # retries already decided the job result.
    def test_main_writes_the_summary_and_succeeds(self):
        with tempfile.TemporaryDirectory() as d:
            out = Path(d) / "summary.md"
            code = ft.main(["--summary", str(out), "--run-url", "u", str(JUNIT)])
            self.assertEqual(code, 0)
            self.assertIn("flaky_once", out.read_text())


if __name__ == "__main__":
    unittest.main()
