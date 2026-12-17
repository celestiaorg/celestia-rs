#!/usr/bin/env python3
"""One row of machine and block sync figures for the node VM (README.md).

sample.sh calls it every 5 minutes and appends the row to sys.tsv, so a
slow run can be explained from the bucket alone:

- CPU user, system and iowait shares, the 1-minute load, available memory
  and the node's resident memory;
- disk read and write MB/s (the md RAID devices, or the NVMe disks when
  there is no RAID, so no I/O counts twice) and network MB/s
  (all interfaces but lo), from counter deltas since the last sample;
- the data disk's use and the sizes of the application and block store
  databases (data/application.<backend>, data/blockstore.<backend>);
- the fields of the node's last "Block Sync Rate" line (one per 100
  blocks): window_wait_ms is time spent waiting for blocks from peers,
  window_apply_ms is execution and commit.

The first row after a start has "?" for the rates.

    sysstat.py OUT_TSV STATE_JSON --data /data --home /data/home \
      --log /data/run/logs/node.log --pid PID
"""
import argparse
import json
import os
import re
import sys
import time

RATE_FIELDS = ["height", "blocks_per_s", "window_wait_ms", "window_apply_ms", "window_save_ms",
               "window_save_async_ms", "window_lookahead_ms", "window_verify_data_ms",
               "pending", "requesters", "peers", "serving_peers"]
FIELDS = (["epoch", "cpu_user_pct", "cpu_sys_pct", "iowait_pct", "load1", "mem_avail_mb",
           "node_rss_mb", "disk_read_mb_s", "disk_write_mb_s", "net_rx_mb_s", "net_tx_mb_s",
           "data_used_gb", "app_db_mb", "blockstore_mb"] + RATE_FIELDS)
SECTOR = 512
RAID = re.compile(r"^md\d+$")
NVME = re.compile(r"^nvme\d+n\d+$")


def read(path):
    try:
        with open(path) as f:
            return f.read()
    except OSError:
        return ""


def counters(proc):
    """The cumulative counters that rates are computed from."""
    cpu = read(os.path.join(proc, "stat")).split("\n", 1)[0].split()[1:]
    cpu = [int(x) for x in cpu] if cpu else []
    disks = [f for f in (x.split() for x in read(os.path.join(proc, "diskstats")).splitlines())
             if len(f) > 9]
    # A RAID device's sectors are also its members': count one or the other.
    pick = RAID if any(RAID.match(f[2]) for f in disks) else NVME
    rd = wr = 0
    for f in disks:
        if pick.match(f[2]):
            rd, wr = rd + int(f[5]), wr + int(f[9])
    rx = tx = 0
    for line in read(os.path.join(proc, "net", "dev")).splitlines():
        if ":" not in line:
            continue
        name, rest = line.split(":", 1)
        f = rest.split()
        if name.strip() != "lo" and len(f) > 8:
            rx, tx = rx + int(f[0]), tx + int(f[8])
    return {"cpu": cpu, "disk": [rd, wr], "net": [rx, tx]}


def db_mb(data_dir, name):
    """The size of the database `name` (any backend suffix) in data_dir."""
    try:
        dirs = [e.path for e in os.scandir(data_dir) if e.name.startswith(name + ".") and e.is_dir()]
    except OSError:
        return "?"
    return sum(dir_mb(d) for d in dirs) if dirs else "?"


def dir_mb(path):
    total = 0
    for root, _, files in os.walk(path):
        for name in files:
            try:
                total += os.lstat(os.path.join(root, name)).st_size
            except OSError:
                pass
    return round(total / 1e6)


def last_rate(log, tail_bytes=4 << 20):
    """The fields of the last "Block Sync Rate" line in the log's tail."""
    try:
        with open(log, "rb") as f:
            f.seek(max(0, os.path.getsize(log) - tail_bytes))
            text = f.read().decode(errors="replace")
    except OSError:
        return {}
    lines = [x for x in text.splitlines() if "Block Sync Rate" in x]
    if not lines:
        return {}
    return dict(re.findall(r"(\w+)=([0-9.]+)", lines[-1]))


def sample(state_path, now, proc="/proc", data="/data", home="/data/home", log="", pid=0):
    row = dict.fromkeys(FIELDS, "?")
    row["epoch"] = now
    cur = counters(proc)
    prev = None
    try:
        with open(state_path) as f:
            prev = json.load(f)
    except (OSError, ValueError):
        pass
    if prev and now > prev.get("epoch", now) and len(prev.get("cpu", [])) == len(cur["cpu"]) and cur["cpu"]:
        d = [a - b for a, b in zip(cur["cpu"], prev["cpu"])]
        total = sum(d) or 1
        # /proc/stat: user nice system idle iowait irq softirq steal ...
        row["cpu_user_pct"] = round(100 * (d[0] + d[1]) / total, 1)
        row["cpu_sys_pct"] = round(100 * (d[2] + d[5] + d[6]) / total, 1)
        row["iowait_pct"] = round(100 * d[4] / total, 1)
        dt = now - prev["epoch"]
        row["disk_read_mb_s"] = round((cur["disk"][0] - prev["disk"][0]) * SECTOR / 1e6 / dt, 3)
        row["disk_write_mb_s"] = round((cur["disk"][1] - prev["disk"][1]) * SECTOR / 1e6 / dt, 3)
        row["net_rx_mb_s"] = round((cur["net"][0] - prev["net"][0]) / 1e6 / dt, 3)
        row["net_tx_mb_s"] = round((cur["net"][1] - prev["net"][1]) / 1e6 / dt, 3)
    tmp = state_path + ".tmp"
    with open(tmp, "w") as f:
        json.dump(dict(cur, epoch=now), f)
    os.replace(tmp, state_path)

    load = read(os.path.join(proc, "loadavg")).split()
    if load:
        row["load1"] = float(load[0])
    m = re.search(r"MemAvailable:\s+(\d+) kB", read(os.path.join(proc, "meminfo")))
    if m:
        row["mem_avail_mb"] = int(m.group(1)) // 1024
    m = re.search(r"VmRSS:\s+(\d+) kB", read(os.path.join(proc, str(pid), "status"))) if pid else None
    if m:
        row["node_rss_mb"] = int(m.group(1)) // 1024
    try:
        st = os.statvfs(data)
        row["data_used_gb"] = round((st.f_blocks - st.f_bfree) * st.f_frsize / 1e9, 1)
    except OSError:
        pass
    row["app_db_mb"] = db_mb(os.path.join(home, "data"), "application")
    row["blockstore_mb"] = db_mb(os.path.join(home, "data"), "blockstore")
    rate = last_rate(log) if log else {}
    for k in RATE_FIELDS:
        if k in rate:
            row[k] = rate[k]
    return row


def append(out, row):
    new = not os.path.exists(out)
    with open(out, "a") as f:
        if new:
            f.write("\t".join(FIELDS) + "\n")
        f.write("\t".join(str(row[k]) for k in FIELDS) + "\n")


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("out")
    ap.add_argument("state")
    ap.add_argument("--data", default="/data")
    ap.add_argument("--home", default="/data/home")
    ap.add_argument("--log", default="")
    ap.add_argument("--pid", type=int, default=0)
    a = ap.parse_args(argv)
    append(a.out, sample(a.state, int(time.time()), data=a.data, home=a.home, log=a.log, pid=a.pid))
    return 0


if __name__ == "__main__":
    sys.exit(main())
