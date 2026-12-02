import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest


INSTALLER = Path(__file__).resolve().parents[1] / "install.sh"
VERSION = "v0.1.0-alpha.4"


class InstallTest(unittest.TestCase):
    def test_installs_arm_release_and_apk_and_preserves_local_docs(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            name = f"pcdock-{VERSION}-linux-arm64"
            apk = f"pcdock-server-{VERSION}.apk"
            commands, release, installed = (root / name for name in ("commands", "release", "installed"))
            commands.mkdir()
            release.mkdir()
            (installed / "docs").mkdir(parents=True)
            (installed / "docs/notes.md").write_text("my notes")
            (root / name / "docs").mkdir(parents=True)
            (root / name / "docs/README.md").write_text("manual")
            for binary in ("pcdockd", "pcdock-autod", "pcdock-check", "pcdock-probe"):
                (root / name / binary).write_text(binary)
            with tarfile.open(release / f"{name}.tar.gz", "w:gz") as archive:
                archive.add(root / name, arcname=name)
            (release / apk).write_bytes(b"server apk")
            checksums = release / "SHA256SUMS"
            checksums.write_text(
                "".join(
                    f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n"
                    for path in sorted(release.iterdir())
                )
            )
            (release / "tags.json").write_text(json.dumps([{"tag_name": VERSION}]))
            (commands / "uname").write_text('#!/bin/sh\ncase "$1" in -s) echo Linux;; *) echo aarch64;; esac\n')
            (commands / "curl").write_text(
                f"#!{sys.executable}\n"
                "import os, pathlib, shutil, sys\n"
                "root = pathlib.Path(os.environ['FIXTURE_RELEASE'])\n"
                "if '-o' in sys.argv:\n"
                "    shutil.copyfile(root / sys.argv[-1].rsplit('/', 1)[1], sys.argv[sys.argv.index('-o')+1])\n"
                "else:\n"
                "    print((root / 'tags.json').read_text())\n"
            )
            for command in commands.iterdir():
                command.chmod(0o755)
            env = dict(
                os.environ,
                PCDOCK_HOME=str(installed),
                PCDOCK_VERSION="",
                FIXTURE_RELEASE=str(release),
                PATH=str(commands) + os.pathsep + os.environ["PATH"],
            )
            subprocess.run(["sh", INSTALLER], env=env, check=True, capture_output=True)
            self.assertEqual((installed / "server-adb.apk").read_bytes(), b"server apk")
            self.assertEqual((installed / "docs/notes.md").read_text(), "my notes")
            self.assertTrue(os.access(installed / "bin/pcdockd", os.X_OK))

            (release / apk).write_bytes(b"corrupt download")
            failed = subprocess.run(["sh", INSTALLER], env=env, capture_output=True)
            self.assertNotEqual(failed.returncode, 0)
            self.assertEqual((installed / "server-adb.apk").read_bytes(), b"server apk")


if __name__ == "__main__":
    unittest.main()
