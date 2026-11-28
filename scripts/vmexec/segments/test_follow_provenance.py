import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import follow_provenance as provenance


class FollowProvenanceTest(unittest.TestCase):
    def test_failed_upload_survives_process_replacement_and_watcher_restart(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            checkout = root / "checkout"
            image = checkout / "target/release/celestia-rs"
            image.parent.mkdir(parents=True)
            proc = root / "proc"
            process = proc / "123"
            process.mkdir(parents=True)
            (process / "status").write_text("Uid:\t" + "\t".join([str(os.geteuid())] * 4) + "\n")
            (process / "exe").symlink_to(image)
            (process / "fd").mkdir()
            home = root / "home-120000"
            (process / "fd/1").symlink_to(home / "logs/follow-first.log")
            (proc / "sys/kernel/random").mkdir(parents=True)
            (proc / "sys/kernel/random/boot_id").write_text("fake-boot")

            def launch(ticks, commit, target):
                image.write_bytes(f"#!/bin/sh\necho 'commit: {commit}'\n".encode())
                image.chmod(0o755)
                (process / "stat").write_text("123 (spaces and )) S " + "0 " * 18 + str(ticks))
                (process / "cmdline").write_bytes(b"\0".join(
                    [bytes(image), b"follow", b"--home", bytes(target), b"--rpc", b"private", b""]
                ))
                return hashlib.sha256(image.read_bytes()).hexdigest()

            def observe():
                return provenance.poll(home, [process], proc, checkout)

            # Use an isolated fake git, so the receipt's checkout and embedded
            # revisions can differ without touching the user's checkout.
            git = root / "git"
            git.write_text("#!/bin/sh\necho checkout-revision\n")
            git.chmod(0o755)
            bucket = root / "uploads"
            bucket.mkdir()
            offline = root / "offline"
            gcs = root / "vmx-gcs"
            gcs.write_text(
                '#!/bin/sh\n'
                'test ! -f "$TEST_ROOT/offline" || exit 1\n'
                'key=${3##*/}\n'
                'test ! -e "$TEST_ROOT/uploads/$key" || exit 2\n'
                'cp "$2" "$TEST_ROOT/uploads/$key"\n'
            )
            gcs.chmod(0o755)

            def version(image):
                # Linux runs the pinned descriptor directly. macOS lacks procfs.
                if sys.platform.startswith("linux"):
                    return real_version(image)
                return subprocess.check_output(["sh", image.name, "version", "--long"], text=True)

            real_version = provenance.embedded_version
            with patch.dict(os.environ, TEST_ROOT=str(root), PATH=str(root) + os.pathsep + os.environ["PATH"]), \
                    patch.object(provenance, "embedded_version", version):
                launch(10, "wrong-home", root / "other")
                self.assertEqual(observe(), (None, True))
                first = launch(10, "first-commit", home)
                offline.touch()
                self.assertEqual(observe(), ("123", False))
                second = launch(20, "second-commit", home)
                offline.unlink()
                self.assertEqual(observe(), ("123", True))
                self.assertEqual(observe(), ("123", True))
                uploads = {p.name: json.loads(p.read_text()) for p in bucket.iterdir()}
                self.assertEqual(len(uploads), 2)
                receipts = sorted(uploads.values(), key=lambda r: r["start_ticks"])
                self.assertEqual([(r["embedded_commit"], r["sha256"]) for r in receipts],
                                 [("first-commit", first), ("second-commit", second)])
                self.assertTrue(all(r["checkout_commit"] == "checkout-revision" for r in receipts))
                self.assertTrue(all(r["segment"] == "120000" for r in receipts))
                self.assertNotIn("private", json.dumps(receipts))

    def test_short_job_keeps_its_exit_status_when_no_process_can_be_observed(self):
        with tempfile.TemporaryDirectory() as tmp:
            for code in (0, 7):
                with self.subTest(code=code):
                    run = subprocess.run(
                        [sys.executable, provenance.__file__, "launch", Path(tmp) / "home-120000",
                         sys.executable, "-c", f"raise SystemExit({code})"],
                        capture_output=True, text=True,
                    )
                    self.assertEqual(run.returncode, code)
                    self.assertIn("without an executable receipt", run.stderr)

    @unittest.skipUnless(sys.platform.startswith("linux"), "requires Linux procfs")
    def test_capture_uses_the_unlinked_running_image(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home-120000"
            spool = root / "spool"
            spool.mkdir()
            image = root / "target/release/celestia-rs"
            image.parent.mkdir(parents=True)
            shutil.copy2("/bin/sh", image)
            digest = hashlib.sha256(image.read_bytes()).hexdigest()
            (root / "follow").write_text("read line\n")
            (root / "version").write_text("echo 'commit: running-image'\n")
            git = root / "git"
            git.write_text("#!/bin/sh\necho checkout-revision\n")
            git.chmod(0o755)
            cwd = Path.cwd()
            try:
                os.chdir(root)
                with patch.dict(os.environ, PATH=str(root) + os.pathsep + os.environ["PATH"]), \
                        subprocess.Popen([image, "follow", "--home", home], stdin=subprocess.PIPE) as child:
                    try:
                        image.unlink()
                        image.write_text("replacement bytes")
                        self.assertTrue(provenance.capture(
                            Path("/proc") / str(child.pid), home, spool, checkout=root
                        ))
                    finally:
                        child.stdin.close()
                receipt = json.loads(next(spool.glob("*.json")).read_text())
                self.assertEqual((receipt["embedded_commit"], receipt["sha256"]),
                                 ("running-image", digest))
            finally:
                os.chdir(cwd)


if __name__ == "__main__":
    unittest.main()
