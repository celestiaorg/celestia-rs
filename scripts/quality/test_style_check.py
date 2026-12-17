"""The style check finds compound assertions (docs/style.md, "Assertions")."""

import importlib.util
from pathlib import Path
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location(
    "style_check", Path(__file__).with_name("style_check.py"))
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


def findings(source):
    return [f.rule for f in MODULE.check_source("x.rs", source)]


class CompoundAssertionTest(unittest.TestCase):
    def test_top_level_and_is_a_finding(self):
        self.assertEqual(findings("fn t() { assert!(a && b); }\n"),
                         ["compound-assertion"])

    def test_debug_assert_and_multi_line_are_findings(self):
        source = "fn t() {\n    debug_assert!(\n        a\n            && b,\n        \"m\"\n    );\n}\n"
        self.assertEqual(findings(source), ["compound-assertion"])

    def test_and_inside_parentheses_or_closures_is_not_a_finding(self):
        self.assertEqual(findings("assert!(v.iter().all(|x| x.a && x.b));\n"), [])
        self.assertEqual(findings("assert!(f(a && b));\n"), [])

    def test_or_is_not_a_finding(self):
        self.assertEqual(findings("assert!(a || b && c);\n"), [])

    def test_and_in_message_or_string_is_not_a_finding(self):
        self.assertEqual(findings('assert!(a, "x && y");\n'), [])
        self.assertEqual(findings('assert!(s == "a && b");\n'), [])

    def test_comment_is_not_a_finding(self):
        self.assertEqual(findings("// assert!(a && b);\n"), [])

    def test_split_assertions_are_not_findings(self):
        self.assertEqual(findings("assert!(a);\nassert!(b);\n"), [])

    def test_finding_reports_the_line(self):
        found = MODULE.check_source("x.rs", "\n\n    assert!(a && b);\n")
        self.assertEqual([(f.path, f.line) for f in found], [("x.rs", 3)])


class TreeTest(unittest.TestCase):
    def test_generated_code_is_skipped(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            (root / "crates/a/src/gen").mkdir(parents=True)
            (root / "crates/a/src/lib.rs").write_text("assert!(a && b);\n")
            (root / "crates/a/src/gen/x.rs").write_text("assert!(a && b);\n")
            found = MODULE.check_tree(root)
            self.assertEqual([f.path for f in found], ["crates/a/src/lib.rs"])

    def test_current_tree_has_no_findings(self):
        root = Path(__file__).resolve().parents[2]
        found = MODULE.check_tree(root)
        self.assertEqual([f"{f.path}:{f.line} {f.rule}" for f in found], [])


if __name__ == "__main__":
    unittest.main()
