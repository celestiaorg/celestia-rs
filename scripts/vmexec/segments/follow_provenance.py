#!/usr/bin/env python3
"""Record the executable of each Linux segment follower before its VM is reclaimed."""

import datetime
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import socket
import subprocess
import sys

PROC = Path("/proc")
CHECKOUT = Path("/opt/celestia-rs")


def start_ticks(process):
    # comm is parenthesized and may contain spaces or closing parentheses.
    return int((process / "stat").read_text().rsplit(")", 1)[1].split()[19])


def embedded_version(image):
    return subprocess.check_output(
        [f"/proc/self/fd/{image.fileno()}", "version", "--long"],
        pass_fds=(image.fileno(),), text=True,
    )


def capture(process, home, spool, proc=PROC, checkout=CHECKOUT):
    binary = checkout / "target/release/celestia-rs"
    try:
        ticks = start_ticks(process)
        exe = process / "exe"
        if os.readlink(exe).removesuffix(" (deleted)") != str(binary):
            return False
        argv = (process / "cmdline").read_bytes().split(b"\0")
        if len(argv) < 3 or argv[1] != b"follow":
            return False
        homes = [argv[i + 1] for i, arg in enumerate(argv[:-1]) if arg == b"--home"]
        homes.extend(arg[7:] for arg in argv if arg.startswith(b"--home="))
        if homes != [os.fsencode(home)]:
            return False
        # The watcher runs as root. Another user's process must never choose
        # an executable for the watcher to invoke, even in a mount namespace
        # where its executable has the same absolute pathname.
        status = (process / "status").read_text()
        uids = re.search(r"^Uid:\s+([0-9 \t]+)$", status, re.MULTILINE)
        if not uids or set(uids[1].split()) != {str(os.geteuid())}:
            return False
        worker = socket.gethostname()
        boot = (proc / "sys/kernel/random/boot_id").read_text().strip()
        name = f"{worker}-{boot}-{process.name}-{ticks}"
        if (spool / f"{name}.sent").exists() or (spool / f"{name}.json").exists():
            return True
        # Pin the running inode even if the installed binary is replaced.
        with exe.open("rb") as image:
            if start_ticks(process) != ticks or not os.path.samestat(
                os.fstat(image.fileno()), exe.stat()
            ):
                return False
            try:
                output = Path(os.readlink(process / "fd/1"))
            except FileNotFoundError:
                output = None
            digest = hashlib.sha256()
            for chunk in iter(lambda: image.read(1024 * 1024), b""):
                digest.update(chunk)
            version = embedded_version(image)
    except (FileNotFoundError, ProcessLookupError, PermissionError):
        # A process can exit during a scan; the watcher also runs on restart.
        return False
    commit = re.search(r"^commit: (.+)$", version, re.MULTILINE)
    if not commit:
        raise ValueError("follow executable reported no embedded commit")
    receipt = {
        "observed_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "worker": worker,
        "segment": home.name.removeprefix("home-"),
        "boot_id": boot,
        "pid": int(process.name),
        "start_ticks": ticks,
        "executable": str(binary),
        "sha256": digest.hexdigest(),
        "embedded_commit": commit[1],
        "version": version,
        "log": output.name if output and output.parent == home / "logs" else None,
        "checkout_commit": subprocess.check_output(
            ["git", "-C", checkout, "rev-parse", "HEAD"], text=True,
        ).strip(),
    }
    tmp = spool / f"{name}.tmp"
    tmp.write_text(json.dumps(receipt, indent=2) + "\n")
    tmp.replace(spool / f"{name}.json")
    return True


def poll(home, processes, proc=PROC, checkout=CHECKOUT):
    segment = home.name.removeprefix("home-")
    spool = home.parent / f"follow-provenance-{segment}"
    spool.mkdir(exist_ok=True)
    # The launcher and watcher may see the same invocation simultaneously.
    captured = True
    with (spool / "capture.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        found = None
        for process in processes:
            try:
                if capture(process, home, spool, proc, checkout):
                    found = process.name
            except (OSError, ValueError, subprocess.SubprocessError) as err:
                print(f"could not capture follower {process.name}: {err}", file=sys.stderr)
                captured = False
    # A slow or failed upload must not delay capture of another invocation.
    with (spool / "publish.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        published = True
        for receipt in sorted(spool.glob("*.json")):
            obj = f"rs-replay/{segment}/provenance/{receipt.name}"
            try:
                subprocess.run(["vmx-gcs", "put", receipt, obj], check=True, stdout=subprocess.DEVNULL)
            except (OSError, subprocess.CalledProcessError) as err:
                print(f"will retry upload of {receipt.name}: {err}", file=sys.stderr)
                published = False
            else:
                receipt.rename(receipt.with_suffix(".sent"))
        return found, captured and published


def main():
    mode, home, *args = sys.argv[1:]
    home = Path(home)
    if mode == "watch":
        pid, published = poll(home, PROC.glob("[0-9]*"))
        if pid:
            print(pid)
        return 0 if published else 1
    if mode != "launch":
        raise ValueError("expected launch or watch")
    # Popen returns after exec. Capture now, even for a replay that finishes
    # before the watcher's first poll. The child inherits its normal log.
    with subprocess.Popen(args) as child:
        for sig in (signal.SIGINT, signal.SIGTERM):
            signal.signal(sig, lambda signum, _frame: child.send_signal(signum))
        while True:
            try:
                found, _ = poll(home, [PROC / str(child.pid)])
            except OSError as err:
                print(f"will retry recording follower {child.pid}: {err}", file=sys.stderr)
                found = None
            if found or child.poll() is not None:
                break
            try:
                child.wait(timeout=1)
            except subprocess.TimeoutExpired:
                continue
        status = child.wait()
        if not found:
            print("follower exited without an executable receipt", file=sys.stderr)
        return status if status >= 0 else 128 - status


if __name__ == "__main__":
    sys.exit(main())
