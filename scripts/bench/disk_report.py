"""Markdown tables of the disk campaign from collected runs.

    python3 scripts/bench/disk_report.py DIR [DIR...]

Each DIR is the output of `cloud.sh collect --campaign disk`: one directory
for each VM (`bench-disk-<run>-p<N>-<arm>-<rs|go>/summary.json`, or
`<prefix>-disk-p<N>-<arm>-<rs|go>-<date>/summary.json` in a directory named
by the run) and
`pairs.txt` with one verdict for each checkpoint. A pair enters the table of
a checkpoint only if its verdict for that checkpoint is `valid`. Sizes are
allocated bytes (`du -sB1`) in MiB. The median column is the median over the
valid pairs; the ratio is the ratio of the two medians.
"""

import json
from pathlib import Path
import re
import statistics
import sys

MIB = 1024 ** 2
NAMES = {
    "application": "Application DB",
    "blockstore": "Block store",
    "state": "State DB",
    "evidence": "Evidence DB",
    "tx_index": "Transaction index",
}
FIXED = {
    "home/data/cs.wal": "Consensus WAL",
    "home/data/snapshots": "Snapshots",
    "home/bin": "Embedded binaries (`bin`)",
    "home/config": "Configuration",
}
ORDER = ["Application DB", "Block store", "State DB", "Evidence DB", "Transaction index", "Consensus WAL", "Snapshots",
         "Configuration", "Embedded binaries (`bin`)"]
CHECKPOINTS = ("a", "b", "c")


def component(path):
    """Shared name of a measured path, or None for totals and nested entries."""
    if path in FIXED:
        return FIXED[path]
    match = re.fullmatch(r"home/data/([a-z_]+)\.(db|rocksdb|redb)", path)
    if match and match.group(1) in NAMES:
        return NAMES[match.group(1)]
    match = re.fullmatch(r"home/(data/[^/]+|[^/]+)", path)
    if match and match.group(1) not in ("data", "bin", "config"):
        return f"Other: `{match.group(1)}`"
    return None


def sizes(du):
    """Component -> allocated bytes, with the home total under 'home'."""
    out = {}
    for entry in du or []:
        if entry["path"] == "home":
            out["home"] = entry["alloc_B"]
            out["home_apparent"] = entry["apparent_B"]
            continue
        name = component(entry["path"])
        if name:
            out[name] = out.get(name, 0) + entry["alloc_B"]
    return out


def load(root):
    """[(run, pair, arm, {role: summary}, verdict)] of one collect directory."""
    nodes, verdicts = {}, {}
    for path in sorted(Path(root).glob("*/summary.json")):
        match = re.fullmatch(r"(?:bench-disk-(\d+)|.+-disk)-p(\d+)-([a-z]+)-(rs|go)(?:-\d{8})?", path.parent.name)
        if not match:
            continue
        try:
            data = json.loads(path.read_text())
        except (OSError, ValueError):
            continue
        run, pair, arm, role = match.groups()
        run = run or Path(root).name  # prefixed names carry no run ID: the collect directory names the run
        nodes.setdefault((run, int(pair), arm), {})[role] = data
    pairs_file = Path(root) / "pairs.txt"
    run = next(iter(nodes))[0] if nodes else Path(root).name
    if pairs_file.exists():
        for line in pairs_file.read_text().splitlines():
            match = re.fullmatch(r"pair p(\d+) ([a-z]+): (.*)", line)
            if match:
                verdicts[(run, int(match.group(1)), match.group(2))] = match.group(3)
    keys = sorted(set(nodes) | set(verdicts))
    return [(k[0], k[1], k[2], nodes.get(k, {}), verdicts.get(k, "no verdict")) for k in keys]


def checkpoint(summary, name):
    for cp in ((summary or {}).get("disk") or {}).get("checkpoints") or []:
        if cp.get("name") == name:
            return cp
    return None


def valid_at(verdict, name):
    return f"{name}=valid" in verdict.split()


def mib(value):
    return "n/a" if value is None else f"{value / MIB:.1f}"


def ratio(rs, go):
    return "n/a" if rs is None or not go else f"{rs / go:.2f}"


def rows_for(entries, arm, name, compacted):
    """[(label, go sizes, rs sizes)] of the pairs valid at a checkpoint."""
    rows = []
    for run, pair, entry_arm, sides, verdict in entries:
        if entry_arm != arm or not valid_at(verdict, name):
            continue
        cps = [checkpoint(sides.get(role), name) for role in ("go", "rs")]
        if None in cps:
            continue
        if compacted:
            cps = [cp.get("compacted") for cp in cps]
            if any(not c or not c.get("ok") for c in cps):
                continue
        rows.append((f"`{run}` p{pair}", sizes(cps[0]["du"]), sizes(cps[1]["du"])))
    return rows


def totals(size):
    home = size.get("home")
    without = None if home is None else home - size.get("Embedded binaries (`bin`)", 0)
    return home, without


def table(rows):
    names = [n for n in ORDER if any(n in s for _, go, rs in rows for s in (go, rs))]
    names += sorted({n for _, go, rs in rows for s in (go, rs) for n in s if n.startswith("Other")})
    head = "| Component | " + " | ".join(f"Go {label} | rs {label}" for label, _, _ in rows) + " | Go median | rs median | rs / Go |"
    lines = [head, "| --- |" + " ---: |" * (2 * len(rows) + 3)]

    def line(title, get):
        go_values = [get(go) for _, go, _ in rows]
        rs_values = [get(rs) for _, _, rs in rows]
        cells = [mib(v) for pair in zip(go_values, rs_values) for v in pair]
        if None in go_values or None in rs_values:
            go_m = rs_m = None
        else:
            go_m, rs_m = statistics.median(go_values), statistics.median(rs_values)
        lines.append(f"| {title} | " + " | ".join(cells) + f" | {mib(go_m)} | {mib(rs_m)} | {ratio(rs_m, go_m)} |")

    for name in names:
        line(name, lambda s, name=name: s.get(name, 0))
    line("**Node home**", lambda s: totals(s)[0])
    line("**Node home without `bin`**", lambda s: totals(s)[1])
    line("Node home, apparent size", lambda s: s.get("home_apparent"))
    return lines


def medians(roots):
    """{arm: {checkpoint: {pairs, home: {go, rs}, home_without_bin: {go, rs}}}} in bytes."""
    entries = [e for root in roots for e in load(root)]
    out = {}
    for arm in sorted({e[2] for e in entries}):
        for name, compacted in [(n, False) for n in CHECKPOINTS] + [("c", True)]:
            rows = rows_for(entries, arm, name, compacted)
            if not rows:
                continue
            go_t = [totals(go) for _, go, _ in rows]
            rs_t = [totals(rs) for _, _, rs in rows]
            out.setdefault(arm, {})[name + ("_compacted" if compacted else "")] = {
                "pairs": len(rows),
                "home": {"go": statistics.median(t[0] for t in go_t), "rs": statistics.median(t[0] for t in rs_t)},
                "home_without_bin": {"go": statistics.median(t[1] for t in go_t), "rs": statistics.median(t[1] for t in rs_t)},
            }
    return out


def span(first, last):
    return "n/a" if first is None or last is None else f"{first} to {last}"


def render(roots):
    entries = [e for root in roots for e in load(root)]
    lines = ["## Attempts", "", "| Run | Pair | Arm | Verdict by checkpoint |", "| --- | --- | --- | --- |"]
    for run, pair, arm, sides, verdict in entries:
        failed = "; ".join(f"{role}: {s.get('outcome')} {s.get('reason') or ''}".strip() + f", last height {s.get('last_height') or 'n/a'}"
                           for role, s in sorted(sides.items()) if s.get("outcome") != "ok")
        lines.append(f"| `{run}` | p{pair} | {arm} | {verdict}{' (' + failed + ')' if failed else ''} |")
    lines.append("")

    go_nodes = [s["go"] for *_, s, _ in entries if "go" in s and s["go"].get("disk")]
    if go_nodes:
        inside = [n["disk"].get("bin_inside_home") for n in go_nodes]
        where = "inside the node home on every Go node" if all(inside) else (
            "outside the node home on every Go node" if not any(inside) else "inside the node home on some Go nodes only")
        lines += [f"The multiplexer `bin` directory is {where}.", ""]

    lines += ["## Retained ranges", "",
              "| Checkpoint | Pair | Height | Go blocks | Go app versions | rs blocks | rs app versions |",
              "| --- | --- | ---: | --- | --- | --- | --- |"]
    for run, pair, arm, sides, verdict in entries:
        for name in CHECKPOINTS:
            cps = {role: checkpoint(sides.get(role), name) for role in ("go", "rs")}
            if not any(cps.values()):
                continue
            cells = []
            for role in ("go", "rs"):
                cp = cps[role] or {}
                versions = cp.get("app_versions") or {}
                cells += [span(cp.get("earliest_block"), cp.get("height")), span(versions.get("earliest"), versions.get("latest"))]
            height = next(cp["height"] for cp in cps.values() if cp)
            label = f"`{run}` p{pair}" + ("" if arm == "custom" else f" {arm}")
            lines.append(f"| {name} | {label} | {height} | " + " | ".join(cells) + " |")
    lines.append("")

    lines += ["## Sizes by component (MiB, allocated)", ""]
    for arm in sorted({e[2] for e in entries}):
        for name, compacted in [(n, False) for n in CHECKPOINTS] + [("c", True)]:
            rows = rows_for(entries, arm, name, compacted)
            if not rows:
                continue
            lines += [f"### Checkpoint {name}{' after compaction' if compacted else ''}, `{arm}`", ""] + table(rows) + [""]

    fast = []
    for run, pair, arm, sides, _ in entries:
        if arm != "nofastnode" or "go" not in sides:
            continue
        base = next((s.get("go") for r, p, a, s, _ in entries if (r, p, a) == (run, pair, "custom")), None)
        for name in CHECKPOINTS:
            with_cp, without_cp = checkpoint(base, name), checkpoint(sides["go"], name)
            if not with_cp or not without_cp or with_cp.get("height") != without_cp.get("height"):
                continue
            for label, pick in ((name, lambda cp: cp), (name + " after compaction", lambda cp: cp.get("compacted"))):
                first, second = pick(with_cp), pick(without_cp)
                if not first or not second:
                    continue
                a, b = sizes(first["du"]).get("Application DB"), sizes(second["du"]).get("Application DB")
                if a and b is not None:
                    fast.append(f"| {label} | `{run}` p{pair} | {mib(a)} | {mib(b)} | {mib(a - b)} | {100 * (a - b) / a:.0f}% |")
    if fast:
        lines += ["### Go fast-node index", "",
                  "Application DB of the Go node with the fast-node index (arm `custom`) and without it (arm `nofastnode`), "
                  "same run, pair and height.", "",
                  "| Checkpoint | Pair | With index | Without index | Difference | Share of the application DB |",
                  "| --- | --- | ---: | ---: | ---: | ---: |"] + fast + [""]
    return "\n".join(lines) + "\n"


def main(argv):
    if len(argv) < 2:
        sys.exit(__doc__)
    sys.stdout.write(render([Path(a) for a in argv[1:]]))


if __name__ == "__main__":
    main(sys.argv)
