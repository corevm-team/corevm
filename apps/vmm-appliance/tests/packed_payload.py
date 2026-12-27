"""Offline CLI regression with real gzip/tar and stand-ins for the two image readers."""

from io import BytesIO
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[3]
SERVER = "etc/systemd/system/vmm-server.service"
SAN = "etc/systemd/system/vmm-san.service"


class PayloadTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.work = Path(temp.name)
        self.image = self.work / "image fixture.iso"
        self.files = {
            "opt/vmm/vmm-server": b"server fixture",
            "opt/vmm/vmm-san": b"san fixture",
            SERVER: (ROOT / "tools/iso/vmm-server.service").read_bytes(),
            SAN: (ROOT / "tools/iso/vmm-san.service").read_bytes(),
        }
        for name, data in self.files.items():
            folder = "tools/iso" if name.endswith(".service") else "target/release"
            path = self.work / folder / Path(name).name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        self.stub("xorriso", """
test "$4" = -indev
test "$9" = /live/filesystem.squashfs
cp "${5#stdio:}" "${10}"
exit "${ISO_EXIT:-0}"
""")
        self.stub("unsquashfs", """
test "$4" = -cat
test "$6" = opt/vmm/rootfs.tar.gz
cat "$5"
exit "${SQUASH_EXIT:-0}"
""")

    def stub(self, name, body):
        path = self.work / name
        path.write_text("#!/bin/sh -eu\n" + body)
        path.chmod(0o700)

    def pack(self, *, change=None, skip=None, link=None, duplicate=None, no_exec=None):
        with tarfile.open(self.image, "w:gz") as archive:
            for name, data in self.files.items():
                if name == skip:
                    continue
                if name == change:
                    data = bytes([data[0] ^ 1]) + data[1:]
                entry = tarfile.TarInfo("./" + name)
                entry.mode = 0o644 if name == no_exec or name.endswith(".service") else 0o755
                if name == link:
                    entry.type = tarfile.SYMTYPE
                    entry.linkname = "other"
                else:
                    entry.size = len(data)
                archive.addfile(entry, BytesIO(data))
                if name == duplicate:
                    entry.name = name
                    archive.addfile(entry, BytesIO(data))

    def check_cli(self, error=None, *, vgpu=False, **options):
        before = {p: p.read_bytes() for p in self.work.rglob("*") if p.is_file()}
        result = subprocess.run(
            [sys.executable, "-B", ROOT / "tools/iso/verify_payload.py",
             "--iso", self.image, "--build-copy", self.work] + (["--with-vgpu"] if vgpu else []),
            env=dict(os.environ, PATH=f"{self.work}:/usr/bin:/bin", TMPDIR=str(self.work),
                     ISO_EXIT="0", SQUASH_EXIT="0") | options,
            text=True, capture_output=True, timeout=10)
        self.assertEqual(before, {p: p.read_bytes() for p in self.work.rglob("*") if p.is_file()})
        self.assertFalse(list(self.work.glob("corevm-payload-*")))
        if error:
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertIn(error, result.stderr)
            self.assertEqual(result.stdout, "")
        else:
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertCountEqual([line.split()[1] for line in result.stdout.splitlines()], self.files)

    def test_require_worker(self):
        name = "opt/vmm/vmm-vgpu"
        self.files[name] = b"worker"
        (self.work / "target/release/vmm-vgpu").write_bytes(self.files[name])
        self.pack()
        self.check_cli(vgpu=True)
        self.pack(skip=name)
        self.check_cli("Missing: " + name, vgpu=True)
        self.pack(change=name)
        self.check_cli("SHA256 mismatch: " + name, vgpu=True)

    def test_exact(self):
        self.pack()
        self.check_cli()

    def test_same_size_corruption(self):
        for name in self.files:
            with self.subTest(name=name):
                self.pack(change=name)
                self.check_cli("SHA256 mismatch: " + name)

    def test_missing_storage_guard(self):
        self.files[SERVER] = b"".join(line for line in self.files[SERVER].splitlines(True)
                                     if b"check-storage" not in line)
        self.pack()
        self.check_cli("SHA256 mismatch: " + SERVER)

    def test_invalid_entries(self):
        self.pack(skip=SAN)
        self.check_cli("Missing: " + SAN)
        self.pack(link=SERVER)
        self.check_cli("regular file: " + SERVER)
        self.pack(duplicate=SAN)
        self.check_cli("Duplicate entry: " + SAN)
        self.pack(no_exec="opt/vmm/vmm-san")
        self.check_cli("execute bit: opt/vmm/vmm-san")

    def test_reader_failures(self):
        self.pack()
        self.check_cli("xorriso", ISO_EXIT="2")
        self.check_cli("unsquashfs", SQUASH_EXIT="2")
        self.image.write_bytes(self.image.read_bytes()[:-4])
        self.check_cli("Payload verification failed")


if __name__ == "__main__":
    unittest.main()
