#!/usr/bin/env python3
"""Check the Rust sources for style rules that Clippy does not enforce.

Rules (docs/style.md):

- compound-assertion: `assert!` and `debug_assert!` take one condition.
  Write `assert!(a); assert!(b);`, not `assert!(a && b);`, so that a
  failure says which condition was false. A condition with a top-level
  `||` cannot be split and is allowed.
- long-comment: a comment line stays within 100 columns, the width
  `rustfmt` keeps code to. A comment that holds a word too long to fit
  on any line, such as a URL, is allowed, and so are Markdown table rows
  and lines in a code block. Generated files are skipped.
- ignored-result: `let _ = expr;` or `_ = expr;` drops a value, often a
  `Result`. A comment on the line before or at the end of the line says
  why the value does not matter ("Handle all errors").
- long-function: a function body, from `fn` to its closing brace, has at
  most 70 lines (FUNCTION_LINES_MAX). A function with
  `#[expect(clippy::too_many_lines, reason = "...")]` keeps the shape of
  its Go source and is allowed.
- test-comment: a test starts with a comment that says what it proves,
  before its attributes or as the first line of its body.
- todo-comment: a TODO, FIXME, XXX or HACK comment names its issue: a
  URL, `#123` or a Linear ID such as `PROTOCO-123`.

Ratcheted rules (RATCHETED) allow each file the number of findings in
`scripts/quality/style-baseline.json`, so old code passes while new code
follows the rule. A file over its count reports all of its findings.
The baseline only goes down: after a fix, run
`style_check.py --update-baseline` to lower it. Updating never raises a
count. A baseline looser than the tree prints a note but passes, so
two pull requests that each pass cannot fail together once merged.

Usage: style_check.py [--update-baseline] [ROOT]. Exits 1 and prints
`path:line: rule` for each finding.
"""

from collections import Counter
from dataclasses import dataclass
from pathlib import Path
import json
import re
import sys

# Handwritten Rust lives here; generated code and vendored crates do not.
SOURCE_DIRS = ("crates", "xtask", "fuzz")
SKIPPED_PARTS = {"gen", "target", "vendor", "celestia-proto", "celestia-core-proto"}

ASSERTION = re.compile(r"(?<![A-Za-z0-9_])(?:debug_)?assert!\s*\(")
COMMENT_LINE = re.compile(r"^([ \t]*//[/!]?\s*)(.*)$")
MAX_COLUMNS = 100
IGNORED_RESULT = re.compile(r"^[ \t]*(?:let[ \t]+)?_[ \t]*=(?![=>])", re.MULTILINE)
BASELINE = Path("scripts/quality/style-baseline.json")
# Rules with existing findings in the tree; see the module docs.
RATCHETED = ("ignored-result", "long-function", "test-comment")
FUNCTION_LINES_MAX = 70
FUNCTION = re.compile(r"(?<![A-Za-z0-9_])fn[ \t]+[A-Za-z_][A-Za-z0-9_]*")
TEST_ATTRIBUTE = re.compile(r"^[ \t]*#\[(?:[a-z_]+::)?test\b", re.MULTILINE)
TODO = re.compile(r"(?<![A-Za-z0-9_])(?:TODO|FIXME|XXX|HACK)(?![A-Za-z0-9_])")
ISSUE = re.compile(r"https?://|#[0-9]+|(?<![A-Za-z0-9])[A-Z][A-Z0-9]+-[0-9]+")


@dataclass(frozen=True)
class Finding:
    path: str
    line: int
    rule: str


def blank(source, comments=True):
    """Return source with comments, strings and char literals made spaces.

    With comments=False, comments stay. Newlines stay, so offsets and
    line numbers do not change.
    """
    out = list(source)
    i = 0
    n = len(source)

    def clear(start, end):
        for k in range(start, end):
            if out[k] != "\n":
                out[k] = " "

    while i < n:
        c = source[i]
        if source.startswith("//", i):
            end = source.find("\n", i)
            end = n if end < 0 else end
            if comments:
                clear(i, end)
            i = end
        elif source.startswith("/*", i):
            depth = 1
            j = i + 2
            while j < n and depth:
                if source.startswith("/*", j):
                    depth += 1
                    j += 2
                elif source.startswith("*/", j):
                    depth -= 1
                    j += 2
                else:
                    j += 1
            if comments:
                clear(i, j)
            i = j
        elif raw := re.match(r'b?r(#*)"', source[i:i + 260]):
            if i and (source[i - 1].isalnum() or source[i - 1] == "_"):
                i += 1
                continue
            closing = '"' + raw.group(1)
            end = source.find(closing, i + raw.end())
            end = n if end < 0 else end + len(closing)
            clear(i, end)
            i = end
        elif c == '"':
            j = i + 1
            while j < n and source[j] != '"':
                j += 2 if source[j] == "\\" else 1
            clear(i, j + 1)
            i = j + 1
        elif c == "'":
            char = re.match(r"'(?:\\(?:u\{[0-9a-fA-F]+\}|x[0-9a-fA-F]{2}|.)|[^\\'\n])'",
                            source[i:i + 16])
            if char:
                clear(i, i + char.end())
                i += char.end()
            else:
                i += 1  # A lifetime or a label.
        else:
            i += 1
    return "".join(out)


def first_argument_operators(text, start):
    """Scan the first macro argument from `start` (after the open paren).

    Returns (has_top_level_and, has_top_level_or).
    """
    depth = 0
    has_and = False
    has_or = False
    i = start
    n = len(text)
    while i < n:
        c = text[i]
        if c in "([{":
            depth += 1
        elif c in ")]}":
            if depth == 0:
                break
            depth -= 1
        elif depth == 0:
            if c == ",":
                break
            if text.startswith("&&", i):
                has_and = True
                i += 2
                continue
            if text.startswith("||", i):
                has_or = True
                i += 2
                continue
        i += 1
    return has_and, has_or


def long_comments(path, source):
    """Find comment lines past MAX_COLUMNS that could be wrapped."""
    if "@generated" in source[:200]:
        return []
    found = []
    in_code_block = False
    for number, line in enumerate(source.splitlines(), 1):
        comment = COMMENT_LINE.match(line)
        if not comment:
            in_code_block = False
            continue
        text = comment.group(2)
        if text.startswith("```"):
            in_code_block = not in_code_block
            continue
        if len(line) <= MAX_COLUMNS or in_code_block or text.startswith("|"):
            continue
        longest_word = max(len(word) for word in text.split())
        if len(comment.group(1)) + longest_word > MAX_COLUMNS:
            continue  # The word cannot fit on any line, so wrapping does not help.
        found.append(Finding(path, number, "long-comment"))
    return found


def ignored_results(path, source, text):
    """Find `let _ =` and `_ =` statements without a comment saying why."""
    # Strings blanked, comments kept: a `//` here starts a real comment.
    lines = blank(source, comments=False).splitlines()
    found = []
    for match in IGNORED_RESULT.finditer(text):
        index = text.count("\n", 0, match.start())
        line = lines[index]
        previous = lines[index - 1].strip() if index else ""
        if "//" in line or previous.startswith("//"):
            continue
        found.append(Finding(path, index + 1, "ignored-result"))
    return found


def attributes_above(lines, index):
    """The attribute and comment lines directly above line `index`."""
    found = []
    i = index - 1
    while i >= 0:
        stripped = lines[i].strip()
        if stripped.startswith(("#[", "#![", "//")):
            found.append(stripped)
            i -= 1
        elif stripped.endswith("]") and not stripped.endswith("];"):
            # The last line of a multi-line attribute: take it whole.
            while i >= 0 and not lines[i].strip().startswith("#["):
                found.append(lines[i].strip())
                i -= 1
        else:
            break
    return found


def body_span(text, start):
    """Offsets of a function body's braces, or None for a declaration."""
    depth = 0
    i = start
    n = len(text)
    while i < n:
        c = text[i]
        if c in "([":
            depth += 1
        elif c in ")]":
            depth -= 1
        elif depth == 0 and c == ";":
            return None
        elif depth == 0 and c == "{":
            break
        i += 1
    if i >= n:
        return None
    open_brace = i
    depth = 0
    while i < n:
        if text[i] == "{":
            depth += 1
        elif text[i] == "}":
            depth -= 1
            if depth == 0:
                return open_brace, i
        i += 1
    return None


def long_functions(path, source, text):
    """Find functions longer than FUNCTION_LINES_MAX without an exemption."""
    lines = source.splitlines()
    found = []
    for match in FUNCTION.finditer(text):
        span = body_span(text, match.end())
        if span is None:
            continue
        first = text.count("\n", 0, match.start())
        last = text.count("\n", 0, span[1])
        if last - first + 1 <= FUNCTION_LINES_MAX:
            continue
        if any("too_many_lines" in a for a in attributes_above(lines, first)):
            continue
        found.append(Finding(path, first + 1, "long-function"))
    return found


def uncommented_tests(path, source, text):
    """Find tests without a comment above them or on their first line."""
    lines = source.splitlines()
    found = []
    for match in TEST_ATTRIBUTE.finditer(text):
        index = text.count("\n", 0, match.start())
        above = attributes_above(lines, index)
        if any(a.startswith("//") for a in above):
            continue
        function = FUNCTION.search(text, match.end())
        span = body_span(text, function.end()) if function else None
        if span is not None:
            body_line = text.count("\n", 0, span[0]) + 1
            if body_line < len(lines) and lines[body_line].strip().startswith("//"):
                continue
        found.append(Finding(path, index + 1, "test-comment"))
    return found


def comment_spans(kept):
    """(start, end) offsets of each comment in `kept` (strings blanked)."""
    spans = []
    i = 0
    n = len(kept)
    while i < n:
        if kept.startswith("//", i):
            end = kept.find("\n", i)
            end = n if end < 0 else end
            spans.append((i, end))
            i = end
        elif kept.startswith("/*", i):
            depth = 1
            j = i + 2
            while j < n and depth:
                if kept.startswith("/*", j):
                    depth += 1
                    j += 2
                elif kept.startswith("*/", j):
                    depth -= 1
                    j += 2
                else:
                    j += 1
            spans.append((i, j))
            i = j
        else:
            i += 1
    return spans


def todo_comments(path, source):
    """Find TODO-style comments that name no issue anywhere in the comment."""
    found = []
    kept = blank(source, comments=False)
    for start, end in comment_spans(kept):
        comment = kept[start:end]
        if ISSUE.search(comment):
            continue
        for match in TODO.finditer(comment):
            line = kept.count("\n", 0, start + match.start()) + 1
            found.append(Finding(path, line, "todo-comment"))
    return found


def check_source(path, source):
    text = blank(source)
    found = long_comments(path, source)
    found.extend(ignored_results(path, source, text))
    found.extend(long_functions(path, source, text))
    found.extend(uncommented_tests(path, source, text))
    found.extend(todo_comments(path, source))
    for match in ASSERTION.finditer(text):
        has_and, has_or = first_argument_operators(text, match.end())
        if has_and and not has_or:
            line = text.count("\n", 0, match.start()) + 1
            found.append(Finding(path, line, "compound-assertion"))
    return found


def rust_files(root):
    for directory in SOURCE_DIRS:
        base = root / directory
        if not base.is_dir():
            continue
        for path in sorted(base.rglob("*.rs")):
            if SKIPPED_PARTS.isdisjoint(path.relative_to(root).parts):
                yield path


def all_findings(root):
    found = []
    for path in rust_files(root):
        relative = path.relative_to(root).as_posix()
        found.extend(check_source(relative, path.read_text(encoding="utf-8")))
    return found


def counts(found):
    """Findings of each ratcheted rule, per file."""
    result = {rule: Counter() for rule in RATCHETED}
    for finding in found:
        if finding.rule in result:
            result[finding.rule][finding.path] += 1
    return result


def check_tree(root, baseline=None):
    """Findings, less those of ratcheted rules within the baseline."""
    baseline = load_baseline(root) if baseline is None else baseline
    found = all_findings(root)
    over = counts(found)
    return [
        f for f in found
        if f.rule not in RATCHETED
        or over[f.rule][f.path] > baseline.get(f.rule, {}).get(f.path, 0)
    ]


def load_baseline(root):
    path = root / BASELINE
    if not path.is_file():
        return {}
    return json.loads(path.read_text(encoding="utf-8"))


def updated_baseline(root, old):
    """The baseline lowered to the tree's counts; no count goes up."""
    current = counts(all_findings(root))
    result = {}
    for rule in RATCHETED:
        allowed = old.get(rule, {})
        kept = {
            path: min(count, allowed[path])
            for path, count in sorted(current[rule].items())
            if path in allowed
        }
        if kept:
            result[rule] = kept
    return result


def main(argv):
    arguments = argv[1:]
    update = "--update-baseline" in arguments
    arguments = [a for a in arguments if a != "--update-baseline"]
    root = Path(arguments[0]) if arguments else Path(__file__).resolve().parents[2]
    baseline = load_baseline(root)
    if update:
        lowered = updated_baseline(root, baseline)
        text = json.dumps(lowered, indent=2, sort_keys=True) + "\n"
        (root / BASELINE).write_text(text, encoding="utf-8")
        return 0
    found = check_tree(root, baseline)
    for finding in found:
        print(f"{finding.path}:{finding.line}: {finding.rule} (see docs/style.md)")
    if updated_baseline(root, baseline) != baseline:
        # A note, not a failure: two pull requests that each pass can
        # leave the baseline loose once both merge.
        print(f"note: {BASELINE} allows more than the tree needs: run "
              "scripts/quality/style_check.py --update-baseline")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
