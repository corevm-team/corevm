"""Exercise only version selection and the final Cargo commands, fully offline."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import tomllib
import unittest

TOOLS = Path(__file__).resolve().parents[3] / "tools"
BUILDER = (TOOLS / "build-iso.sh").read_text()
BUMP = BUILDER[BUILDER.index("# Auto-bump patch version"):BUILDER.index("# Read version from VERSION")]
# Retain the real bash -c argument passing, but omit chroot, packages and Rust setup.
CARGO = BUILDER[BUILDER.index("    cd /build\n"):BUILDER.index("# Copy chroot-built binaries")]
SCRIPT = """
set -euo pipefail
ROOT=$PWD
SCRIPT_DIR=$ROOT/tools
resume_iso=0
""" + BUMP + "bash -eo pipefail -c '\n" + CARGO.replace("    cd /build\n", "")
APPS = ("vmm-appliance", "vmm-server", "vmm-cluster", "vmm-san", "vmm-s3gw")


class CargoLock(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name) / "isolated build"
        self.root.mkdir()
        self.env = dict(os.environ, CARGO_HOME=str(self.root / "cargo-home"),
                        CARGO_NET_OFFLINE="true", CARGO_TARGET_DIR=str(self.root / "target"),
                        TMPDIR=tmp.name)
        self.lock = self.root / "Cargo.lock"
        (self.root / "tools").mkdir()
        shutil.copy2(TOOLS / "bump-version.sh", self.root / "tools")
        (self.root / "VERSION").write_text("0.2.72\n")
        (self.root / "Cargo.toml").write_text(
            '[workspace]\nmembers = ["apps/*"]\nexclude = ["libs/libcorevm"]\nresolver = "2"\n'
            '[workspace.package]\nversion = "0.2.72"\n')
        for app in APPS:
            self.crate("apps/" + app, app, "version.workspace = true")
        self.crate("libs/libcorevm", "libcorevm", 'version = "0.2.72"')
        self.server = self.root / "apps/vmm-server/Cargo.toml"
        self.server.write_text(self.server.read_text() + '''
[dependencies]
libcorevm = { path = "../../libs/libcorevm" }
foreign = "1"
''')
        # Local directory source, including the registry identity in Cargo.lock.
        (self.root / ".cargo").mkdir()
        (self.root / ".cargo/config.toml").write_text(
            '[source.crates-io]\nreplace-with = "fixture"\n[source.fixture]\ndirectory = "vendor"\n')
        self.foreign("1.0.0")

    def crate(self, path, name, version):
        directory = self.root / path
        (directory / "src").mkdir(parents=True)
        (directory / "src/lib.rs").write_text("pub const VALUE: u8 = 1;\n")
        (directory / "Cargo.toml").write_text(f'[package]\nname = "{name}"\n{version}\nedition = "2021"\n')
        return directory

    def foreign(self, version):
        directory = self.crate(f"vendor/foreign-{version}", "foreign", f'version = "{version}"')
        (directory / ".cargo-checksum.json").write_text(json.dumps({"files": {}, "package": None}))

    def run_builder(self, *args):
        return subprocess.run(["bash", "-c", SCRIPT, "test", *args], cwd=self.root, env=self.env,
                              capture_output=True, text=True)

    def seed(self):
        subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=self.root,
                       env=self.env, check=True, capture_output=True)
        self.foreign("1.1.0")

    def packages(self):
        return {pkg["name"]: pkg for pkg in tomllib.loads(self.lock.read_text())["package"]}

    def test_first_checkout_and_strict_reuse(self):
        self.assertFalse(self.lock.exists())
        result = self.run_builder("--no-bump")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.packages()["vmm-server"]["version"], "0.2.72")
        saved = self.lock.read_bytes()
        self.foreign("1.1.0")
        result = self.run_builder("--no-bump")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.lock.read_bytes(), saved)
        self.assertIn("cargo build --locked -j 3", CARGO)

    def test_first_checkout_with_automatic_bump(self):
        result = self.run_builder()
        self.assertEqual(result.returncode, 0, result.stderr)
        packages = self.packages()
        self.assertEqual(packages["libcorevm"]["version"], "0.2.73")
        self.assertEqual(packages["vmm-appliance"]["version"], "0.2.73")

    def test_linked_lock_refused_before_bump(self):
        outside = self.root.parent / "other.lock"
        outside.write_bytes(b"untouched")
        self.lock.symlink_to(outside)
        result = self.run_builder()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(outside.read_bytes(), b"untouched")
        self.assertEqual((self.root / "VERSION").read_text().strip(), "0.2.72")

    def test_bump_preserves_foreign_pin_and_updates_path_dependency(self):
        self.seed()
        pinned = self.packages()["foreign"]
        self.assertIn("source", pinned)
        result = self.run_builder()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.root / "VERSION").read_text().strip(), "0.2.73")
        packages = self.packages()
        for name in (*APPS, "libcorevm"):
            self.assertEqual(packages[name]["version"], "0.2.73")
        self.assertEqual(packages["foreign"], pinned)
        self.assertFalse((self.root / "libs/libcorevm/Cargo.lock").exists())

    def test_no_bump_rejects_stale_lock_unchanged(self):
        self.seed()
        saved = self.lock.read_bytes()
        self.server.write_text(self.server.read_text().replace('foreign = "1"', 'foreign = "=1.1.0"'))
        result = self.run_builder("--no-bump")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--locked", result.stderr)
        self.assertEqual(self.lock.read_bytes(), saved)


if __name__ == "__main__":
    unittest.main()
