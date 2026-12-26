"""Offline checks for the guest firmware. Never call apt or start a guest."""
import contextlib
import hashlib
import importlib.util
import io
import json
import os
import shutil
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[3]
SCRIPT = ROOT / "tools/iso/guest-ovmf.py"
spec = importlib.util.spec_from_file_location("guest_ovmf", SCRIPT)
fw = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fw)


class GuestFirmware(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.work = Path(tmp.name)
        self.root = self.work / "target"
        self.root.mkdir()
        self.bios = self.root / "opt/vmm/bios"

    def check(self):
        return subprocess.run([sys.executable, "-IB", SCRIPT, "--root", self.root],
                              capture_output=True, text=True)

    def test_grub_alone_and_code_alone_are_not_guest_firmware(self):
        grub = self.root / "EFI/BOOT/BOOTX64.EFI"
        grub.parent.mkdir(parents=True)
        grub.write_bytes(b"GRUB")
        for missing in (fw.CODE, fw.VARS):
            result = self.check()
            self.assertEqual(result.returncode, 10)
            self.assertIn("missing CODE/VARS pair", result.stderr)
            self.assertIn(missing, result.stderr)
            self.assertIn("ovmf=" + fw.VERSION, result.stderr)
            self.assertIn("Preserve guest VARS", result.stderr)
            self.assertFalse(result.stdout)
            if missing == fw.CODE:
                self.assertFalse(self.bios.exists())
                self.bios.mkdir(parents=True)
                (self.bios / fw.CODE).write_bytes(b"CODE")
        self.assertEqual(list(self.bios.iterdir()), [self.bios / fw.CODE])

    def test_rejects_missing_ambiguous_or_unverified_archive(self):
        for name in (None, fw.DEB, "other.deb"):
            if name:
                (self.work / name).write_bytes(b"wrong package")
            with self.assertRaisesRegex(ValueError, "SHA256" if name == fw.DEB else "exactly"):
                fw.stage(self.root, self.work)
            self.assertFalse(self.bios.exists())

    def test_dpkg_extraction_order_digests_and_cache(self):
        src = self.work / "source"
        (src / "DEBIAN").mkdir(parents=True)
        (src / "DEBIAN/control").write_text(
            f"Package: ovmf\nVersion: {fw.VERSION}\nArchitecture: all\n"
            "Maintainer: Test <test@example.invalid>\nDescription: fixture\n")
        share = src / "usr/share"
        (share / "OVMF").mkdir(parents=True)
        (share / "doc/ovmf").mkdir(parents=True)
        (share / "doc/ovmf/copyright").write_text("fixture")
        variables = b"V" * 540672
        code = b"C" * (fw.SIZE - len(variables))
        (share / "OVMF" / fw.CODE).write_bytes(code)
        (share / "OVMF" / fw.VARS).write_bytes(variables)
        package = self.work / fw.DEB
        subprocess.run(["dpkg-deb", "-Zgzip", "--build", src, package],
                       check=True, capture_output=True)
        # Only this in-memory test instance accepts the synthetic archive.
        fixture = {fw.CODE: code, fw.VARS: variables, fw.IMAGE: variables + code}
        pins = {k: (len(v), hashlib.sha256(v).hexdigest()) for k, v in fixture.items()}
        with patch.object(fw, "DEB_SHA256", hashlib.sha256(package.read_bytes()).hexdigest()), \
                patch.object(fw, "PINNED", pins):
            with contextlib.redirect_stdout(io.StringIO()):
                fw.stage(self.root, self.work)
                fw.verify(self.root)
            combined = self.bios / fw.IMAGE
            self.assertEqual(combined.read_bytes(), variables + code)
            record = json.loads((self.bios / fw.RECORD).read_text())
            self.assertEqual(record["files"][fw.VARS]["bytes"], len(variables))
            self.assertEqual(record["files"][fw.CODE]["sha256"], hashlib.sha256(code).hexdigest())
            self.assertNotEqual(self.check().returncode, 0)  # real package pin differs
            combined.write_bytes(code + variables)
            with self.assertRaisesRegex(ValueError, "VARS followed by CODE"):
                fw.verify(self.root)
            other = b"X" * len(variables)
            (self.bios / fw.VARS).write_bytes(other)
            combined.write_bytes(other + code)
            with self.assertRaisesRegex(ValueError, "digest mismatch"):
                fw.verify(self.root)
            retry = self.work / "retry"
            retry.mkdir()
            (retry / fw.DEB).write_bytes(package.read_bytes())
            with self.assertRaisesRegex(ValueError, "conflicting cached"):
                fw.stage(self.root, retry)
            self.assertEqual((self.bios / fw.VARS).read_bytes(), other)
            (self.bios / fw.VARS).write_bytes(variables)
            combined.unlink()
            combined.symlink_to(self.bios / fw.CODE)
            with self.assertRaisesRegex(ValueError, "invalid OVMF.fd"):
                fw.verify(self.root)

    @unittest.skipUnless(os.environ.get("COREVM_TEST_OVMF_DEB"), "supply the pinned Bookworm archive")
    def test_real_debian_package_and_rewritten_manifest(self):
        package = Path(os.environ["COREVM_TEST_OVMF_DEB"])
        self.assertEqual(package.name, fw.DEB)
        shutil.copyfile(package, self.work / fw.DEB)
        fw.stage(self.root, self.work)
        checked = self.check()
        self.assertEqual(checked.returncode, 0, checked.stderr)
        record = json.loads(checked.stdout)
        self.assertEqual(record["deb_sha256"], fw.DEB_SHA256)
        self.assertEqual(record["files"][fw.CODE]["bytes"], 3653632)
        self.assertEqual(record["files"][fw.VARS]["bytes"], 540672)
        original = {name: (self.bios / name).read_bytes()
                    for name in (fw.CODE, fw.VARS, fw.IMAGE, fw.RECORD)}
        self.assertEqual(original[fw.IMAGE], original[fw.VARS] + original[fw.CODE])
        for name in (fw.CODE, fw.VARS):
            with self.subTest(template=name):
                changed = original.copy()
                changed[name] = bytes([changed[name][0] ^ 1]) + changed[name][1:]
                changed[fw.IMAGE] = changed[fw.VARS] + changed[fw.CODE]
                # Recreate an internally consistent record independently of the verifier.
                forged = json.loads(original[fw.RECORD])
                for path in (name, fw.IMAGE):
                    forged["files"][path]["sha256"] = hashlib.sha256(changed[path]).hexdigest()
                changed[fw.RECORD] = (json.dumps(forged, sort_keys=True, indent=2) + "\n").encode()
                for path, data in changed.items():
                    (self.bios / path).write_bytes(data)
                result = self.check()
                self.assertEqual(result.returncode, 11, result.stderr)
                self.assertIn("digest mismatch", result.stderr)
                self.assertIn("rebuild", result.stderr)
                self.assertIn("Never overwrite", result.stderr)
                self.assertIn(name, result.stderr)
                self.assertFalse(result.stdout)
                for path, data in changed.items():
                    self.assertEqual((self.bios / path).read_bytes(), data)

    def test_builder_checks_before_compile_and_pack(self):
        builder = (ROOT / "tools/build-iso.sh").read_text()
        self.assertLess(builder.index("guest-ovmf.py --stage"), builder.index("cargo build --locked"))
        self.assertLess(builder.index('chroot "$ROOTFS_DIR" /opt/vmm/check-guest-ovmf'),
                        builder.index('# Pack rootfs tarball'))
        self.assertNotIn('assets/bios/."', builder)
        self.assertIn('bios_search_paths = ["/opt/vmm/bios"]', builder)


if __name__ == "__main__":
    unittest.main()
