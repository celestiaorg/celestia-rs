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

Usage: style_check.py [ROOT]. Exits 1 and prints `path:line: rule` for
each finding.
"""

from dataclasses import dataclass
from pathlib import Path
import re
import sys

# Handwritten Rust lives here; generated code and vendored crates do not.
SOURCE_DIRS = ("crates", "xtask", "fuzz")
SKIPPED_PARTS = {"gen", "target", "vendor", "celestia-proto", "celestia-core-proto"}

ASSERTION = re.compile(r"(?<![A-Za-z0-9_])(?:debug_)?assert!\s*\(")
COMMENT_LINE = re.compile(r"^([ \t]*//[/!]?\s*)(.*)$")
MAX_COLUMNS = 100


@dataclass(frozen=True)
class Finding:
    path: str
    line: int
    rule: str


def blank(source):
    """Return source with comments, strings and char literals made spaces.

    Newlines stay, so offsets and line numbers do not change.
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


def check_source(path, source):
    text = blank(source)
    found = long_comments(path, source)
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


def check_tree(root):
    found = []
    for path in rust_files(root):
        relative = path.relative_to(root).as_posix()
        found.extend(check_source(relative, path.read_text(encoding="utf-8")))
    return found


def main(argv):
    root = Path(argv[1]) if len(argv) > 1 else Path(__file__).resolve().parents[2]
    found = check_tree(root)
    for finding in found:
        print(f"{finding.path}:{finding.line}: {finding.rule} (see docs/style.md)")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
