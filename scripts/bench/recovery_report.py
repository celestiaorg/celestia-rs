"""Markdown tables of the recovery campaign from a collected run.

    python3 scripts/bench/recovery_report.py DIR

DIR is the output of the workflow's `collect` (the artifact
`operator-bench-recovery-<run>`): one directory per VM
(`bench-recovery-<run>-p<N>-<rs|go>/summary.json`) and `pairs.txt` with
one line per pair, `pair p<N>: sync=... at_tip=... downtime=... catchup=...`.
The state-sync table has the pairs whose sync phase is valid, the catch-up
table those whose catchup phase is valid. The median row is the ratio of
the two medians, not the median of the ratios.
"""

from pathlib import Path
import re
import statistics
import sys

from report import GIB, fmt, kib, load, num, ratio

PHASE_RE = re.compile(r"(sync|at_tip|downtime|catchup)=(\S+)")


def phase(summary, name):
    return (summary.get("recovery") or {}).get(name) or {}


# label, value from a phase (None if missing), divisor, decimals
SYNC = (
    ("Time to verified tip (min)", lambda p: num(p.get("tip_s")), 60, 1),
    ("Snapshot discovery (min)", lambda p: num(p.get("discovery_s")), 60, 1),
    ("Snapshot restore (min)", lambda p: num(p.get("restore_s")), 60, 1),
    ("Peak cgroup memory (GiB)", lambda p: num(p.get("mem_peak_B")), GIB, 2),
    ("Peak process RSS (GiB)", lambda p: kib(num(p.get("rss_peak_KiB"))), GIB, 2),
    ("CPU time (min)", lambda p: num(p.get("cpu_usec")), 60e6, 1),
)
CATCHUP = (
    ("Time to verified tip (min)", lambda p: num(p.get("tip_s")), 60, 1),
    ("Catch-up speed (blocks/s)", lambda p: num(p.get("blocks_per_s")), 1, 1),
    ("Peak cgroup memory (GiB)", lambda p: num(p.get("mem_peak_B")), GIB, 2),
    ("Peak process RSS (GiB)", lambda p: kib(num(p.get("rss_peak_KiB"))), GIB, 2),
    ("CPU time (min)", lambda p: num(p.get("cpu_usec")), 60e6, 1),
)


def table(pairs, valid, name, metrics):
    lines = ["| Metric | Pair | Go | celestia-rs | celestia-rs / Go |", "| --- | --- | ---: | ---: | ---: |"]
    for label, get, divisor, decimals in metrics:
        go_values, rs_values = [], []
        for p in valid:
            go, rs = get(phase(pairs[p]["go"], name)), get(phase(pairs[p]["rs"], name))
            lines.append(f"| {label} | p{p} | {fmt(go, divisor, decimals)} | {fmt(rs, divisor, decimals)} | {ratio(rs, go)} |")
            if go is not None and rs is not None:
                go_values.append(go)
                rs_values.append(rs)
        if go_values:
            go_m, rs_m = statistics.median(go_values), statistics.median(rs_values)
            lines.append(f"| {label} | median | {fmt(go_m, divisor, decimals)} | {fmt(rs_m, divisor, decimals)} | {ratio(rs_m, go_m)} |")
    return lines


def render(root):
    root = Path(root)
    pairs, verdicts = load(root)
    phases = {p: dict(PHASE_RE.findall(v)) for p, v in verdicts.items()}
    complete = [p for p in sorted(pairs) if {"rs", "go"} <= pairs[p].keys()]
    lines = [f"# Recovery comparison: {root.name}", ""]
    any_summary = next((s for side in pairs.values() for s in side.values()), {})
    host = any_summary.get("host") or {}
    if host:
        flags = ", ".join(f for f in ("gfni", "sha_ni", "avx512f", "vaes") if host.get(f)) or "none of gfni/sha_ni"
        lines.append(f"Machine `{host.get('machine_type', '?')}`, {host.get('vcpus', '?')} vCPUs, "
                     f"{fmt(num(host.get('mem_KiB')) and num(host.get('mem_KiB')) * 1024, GIB, 1)} GiB RAM, "
                     f"CPU {host.get('cpu_model', '?')} ({flags}), data disk `{host.get('disk_layout', '?')}`.")
    schedule = (any_summary.get("recovery") or {}).get("schedule") or {}
    if schedule:
        halted = num(phase(any_summary, "at_tip").get("halted_epoch"))
        down = "n/a" if halted is None else f"{(schedule['restart_at'] - halted) / 60:.0f} min"
        lines.append(f"Schedule: halt height {schedule.get('halt_height')}, app hash check at {schedule.get('check_height')}, "
                     f"downtime {down} ({any_summary.get('role')} of the first pair).")
    lines.append("")
    for p in sorted(set(pairs) | set(verdicts)):
        lines.append(f"- p{p}: {verdicts.get(p, 'no verdict')}")
    for name, title, metrics in (("sync", "Cold state sync (same-second start)", SYNC),
                                 ("catchup", "Catch-up after downtime (same-second restart)", CATCHUP)):
        valid = [p for p in complete if phases.get(p, {}).get(name) == "valid"]
        lines += ["", f"## {title}", ""]
        if not valid:
            lines.append(f"No pair with a valid {name} phase.")
            continue
        lines += table(pairs, valid, name, metrics)
        if name == "catchup":
            lines.append("")
            for p in valid:
                r, g = phase(pairs[p]["rs"], name), phase(pairs[p]["go"], name)
                lines.append(f"p{p}: caught up {r.get('blocks')} blocks (celestia-rs) and {g.get('blocks')} (Go) from height "
                             f"{r.get('from_height')}; app hash at {(r.get('check') or {}).get('height')} matched the reference on both.")
    lines.append("")
    lines.append("Times run from the common start (or restart) second to the first poll that meets the tip rule "
                 "(5 s polls). Memory and CPU are those of the phase's own systemd unit; RSS is sampled at each poll.")
    return "\n".join(lines) + "\n"


def main(argv):
    if len(argv) != 2:
        sys.exit(__doc__)
    sys.stdout.write(render(argv[1]))


if __name__ == "__main__":
    main(sys.argv)
