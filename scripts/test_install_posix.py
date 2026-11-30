"""Run the POSIX installer with a synthetic release and local download fixture."""

import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest


INSTALLER = Path(__file__).with_name("install.sh").resolve()
RECEIPT = ".xswap-install-receipt.json"


class Installer(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.bin = self.root / "bin"
        self.docs = self.root / "data"
        mocks = self.root / "mocks"
        mocks.mkdir()
        for tool, body in {
            "uname": 'case "$1" in -s) echo Linux;; -m) echo x86_64;; *) exit 2;; esac',
            "curl": 'while [ "$1" != "-o" ]; do shift; done\ncp "$ASSETS/${3##*/}" "$2"',
        }.items():
            executable = mocks / tool
            executable.write_text("#!/bin/sh\nset -eu\n" + body + "\n")
            executable.chmod(0o755)

        archive = self.root / "codex-swap-1.2.3-x86_64-unknown-linux-musl.tar.gz"
        with tarfile.open(archive, "w:gz") as release:
            for name in ("xswap", "README.md", "LICENSE", "THIRD_PARTY_NOTICES.md"):
                data = b'#!/bin/sh\necho "xswap 1.2.3"\n' if name == "xswap" else name.encode()
                entry = tarfile.TarInfo(name)
                entry.mode = 0o755 if name == "xswap" else 0o644
                entry.size = len(data)
                release.addfile(entry, io.BytesIO(data))
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        (self.root / "SHA256SUMS").write_text(f"{digest}  {archive.name}\n")
        self.env = dict(HOME=str(self.root), ASSETS=str(self.root), PATH=f"{mocks}:{os.defpath}")

    def install(self):
        return subprocess.run(
            ["sh", INSTALLER], capture_output=True, timeout=10,
            env=dict(self.env, XSWAP_INSTALL_DIR=str(self.bin), XDG_DATA_HOME=str(self.docs)),
        )

    def test_install_and_upgrade_round_trip_receipt_paths(self):
        self.bin = self.root / 'bin\t"\\中文'
        self.docs = self.root / "data\nwith\rcontrols"
        for _ in range(2):
            result = self.install()
            self.assertEqual(result.returncode, 0, result.stderr)
            binary = self.bin / "xswap"
            receipt = json.loads((self.bin / RECEIPT).read_text())
            self.assertTrue(os.access(binary, os.X_OK))
            self.assertEqual(receipt["sha256"], hashlib.sha256(binary.read_bytes()).hexdigest())
            self.assertEqual(receipt["installDir"], str(self.bin))
            self.assertEqual(receipt["docDir"], str(self.docs / "doc/codex-swap"))

    def test_collisions_fail_before_replacement(self):
        for name in ("xswap", RECEIPT):
            with self.subTest(name=name):
                self.bin = self.root / ("dest-" + name)
                target = self.bin / name
                target.mkdir(parents=True)
                (target / "keep").write_text("original")
                result = self.install()
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual([p.name for p in target.iterdir()], ["keep"])
                self.assertEqual((target / "keep").read_text(), "original")
                self.assertEqual([p.name for p in self.bin.iterdir()], [name])
                self.assertFalse(self.docs.exists())

    def test_non_utf8_receipt_path_rejected_before_install(self):
        self.docs = self.root / os.fsdecode(b"invalid-\xff")
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.bin.exists())
        self.assertFalse(self.docs.exists())


if __name__ == "__main__":
    unittest.main()
