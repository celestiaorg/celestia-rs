#!/usr/bin/env python3
"""Report the tests that failed and then passed on a nextest retry.

The `ci` nextest profile retries a failed test once. A test that passes on
the retry does not fail the job, so without a report nobody would see it.
This script reads nextest's JUnit files and:

- appends a list of the flaky tests to the job summary (`--summary`),
- prints a GitHub warning annotation for each one,
- with `--issues`, opens one `flaky-test` issue per test, or comments on
  the open one, so each flaky test gets an owner and a fix.

It always exits 0 when it could read the reports: the retries already
decided whether the job passes.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from pathlib import Path
import subprocess
import sys
import xml.etree.ElementTree as ET

LABEL = "flaky-test"


@dataclass(frozen=True)
class Flaky:
    name: str
    message: str


def find_flaky(paths: list[Path]) -> list[Flaky]:
    """Tests that passed on a retry, in file order.

    Nextest marks a failed attempt that a retry fixed as `flakyFailure`, or
    `flakyError` when the attempt errored (for example a timeout). A test
    that ends in `failure` or `error` failed every try and is not flaky.
    """
    found: dict[str, Flaky] = {}
    for path in paths:
        if not path.is_file():
            continue
        for case in ET.parse(path).getroot().iter("testcase"):
            flaky = case.find("flakyFailure")
            if flaky is None:
                flaky = case.find("flakyError")
            failed = case.find("failure") is not None or case.find("error") is not None
            if flaky is None or failed:
                continue
            name = f"{case.get('classname', '')} {case.get('name', '')}".strip()
            found.setdefault(name, Flaky(name, flaky.get("message", "")))
    return list(found.values())


def summary(found: list[Flaky], run_url: str) -> str:
    """Markdown for the job summary; empty when nothing was flaky."""
    if not found:
        return ""
    lines = [
        "### Flaky tests",
        "",
        f"These tests failed and then passed on retry in {run_url}. "
        "The job passed, but each one needs a fix:",
        "",
    ]
    lines += [f"- `{f.name}`: {f.message}" for f in found]
    return "\n".join(lines) + "\n"


def annotations(found: list[Flaky]) -> list[str]:
    """One GitHub warning annotation per flaky test."""
    return [f"::warning title=Flaky test::{f.name} passed only on retry: {f.message}" for f in found]


def issue_title(flaky: Flaky) -> str:
    return f"Flaky test: {flaky.name}"


def _gh(*args: str) -> str:
    return subprocess.run(["gh", *args], check=True, capture_output=True, text=True).stdout.strip()


def file_issues(found: list[Flaky], run_url: str) -> None:
    """Open one issue per flaky test, or comment on its open issue."""
    if not found:
        return
    _gh("label", "create", LABEL, "--color", "FBCA04",
        "--description", "A test that passed only on retry", "--force")
    for flaky in found:
        title = issue_title(flaky)
        body = f"Failed, then passed on retry, in {run_url}:\n\n```\n{flaky.message}\n```"
        number = _gh("issue", "list", "--label", LABEL, "--state", "open",
                     "--search", f'in:title "{title}"', "--json", "number,title",
                     "--jq", f'map(select(.title == "{title}")) | .[0].number // empty')
        if number:
            _gh("issue", "comment", number, "--body", body)
        else:
            _gh("issue", "create", "--title", title, "--label", LABEL, "--body",
                body + "\n\nLater flaky runs are added as comments. Close this "
                "issue with the pull request that fixes the test.")


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("junit", nargs="+", type=Path, help="nextest JUnit files")
    parser.add_argument("--summary", type=Path, help="file to append the Markdown summary to")
    parser.add_argument("--run-url", default="this run", help="link to the CI run")
    parser.add_argument("--issues", action="store_true", help="open or update flaky-test issues")
    args = parser.parse_args(argv)

    found = find_flaky(args.junit)
    for line in annotations(found):
        print(line)
    text = summary(found, args.run_url)
    if text and args.summary:
        with args.summary.open("a") as out:
            out.write(text)
    if args.issues:
        file_issues(found, args.run_url)
    print(f"{len(found)} flaky test(s)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
