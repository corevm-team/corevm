"""Rehearse just the stage checkpoint and recovery. No ISO tools or mounts."""
from pathlib import Path
import hashlib
import subprocess
import tempfile
import unittest

BUILDER = (Path(__file__).resolve().parents[3] / 'tools/build-iso.sh').read_text()
FILES = ('live/vmlinuz', 'live/initrd.img', 'live/filesystem.squashfs',
         'boot/grub/grub.cfg', 'isolinux/isolinux.cfg')


def part(start, end):
    return BUILDER[BUILDER.index(start):BUILDER.index(end, BUILDER.index(start))]


# Use the actual resume branch but replace the entire heavyweight payload with
# a fail-fast guard. Stop before EFI generation or publication.
SETUP = '''
set -euo pipefail
ROOT=$PWD
BUILD_DIR=$ROOT/dist/iso-build
SCRIPT_DIR=$ROOT/tools
COREVM_DEPS=$ROOT/deps
'''
RECORD = (SETUP + part('ISO_STAGING="$BUILD_DIR/iso-staging"', 'if (( resume_iso )); then') + '''
COREVM_VERSION=0.2.72
kernel=6.1.0-fixture
BUILD_TIMESTAMP=20261226T204942Z
COREVM_ISO_TIMESTAMP=1
''' + part('record_tmp=$(mktemp', '\nfi'))
RESUME = (SETUP + part('boot_deps=', '# Must run as root')
          + part('# Auto-bump patch version', '# Refuse a populated builder cache')
          + 'echo "Unexpected payload rebuild" >&2; exit 88\n'
          + part('\nfi\n\n# Revalidate the exact files', '# Build EFI boot image')
          + 'printf "output=%s\\n" "$ISO_OUTPUT"')


class Resume(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        self.stage = self.root / 'dist/iso-build/iso-staging'
        self.record = self.stage.parent / 'iso-staging.sha256'
        (self.root / 'VERSION').write_text('0.2.72\n')
        self.record_fixture()

    def record_fixture(self):
        for name in FILES:
            path = self.stage / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(('original ' + name).encode())
        for name in ('isolinux.bin', 'isohdpfx.bin', 'ldlinux.c32', 'menu.c32', 'libcom32.c32', 'libutil.c32'):
            subdir = 'ISOLINUX' if name.endswith('.bin') else 'syslinux/modules/bios'
            path = self.root / 'deps/usr/lib' / subdir / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text('fixture ' + name)
        recorded = self.invoke(RECORD)
        self.assertEqual(recorded.returncode, 0, recorded.stderr)

    def invoke(self, script, *args):
        return subprocess.run(['bash', '-c', script, 'test', *args], cwd=self.root, text=True,
                              capture_output=True, env={'PATH': '/usr/bin:/bin'})

    def rejected(self, *args):
        result = self.invoke(RESUME, '--resume-iso', *args)
        self.assertNotIn(result.returncode, (0, 88), result.stdout)
        self.assertNotIn('output=', result.stdout)
        self.assertFalse((self.stage / 'isolinux/isolinux.bin').exists())

    def test_resume_uses_only_recorded_set_and_original_time(self):
        before = [(self.stage / f).read_bytes() for f in FILES]
        (self.stage / 'isolinux/menu.c32').write_text('interrupted copy')
        result = self.invoke(RESUME, '--resume-iso')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('Verified ISO stage: 0.2.72 20261226T204942Z kernel 6.1.0-fixture', result.stdout)
        self.assertIn('corevm-appliance-0.2.72-20261226T204942Z.iso', result.stdout)
        self.assertEqual((self.stage / 'isolinux/menu.c32').read_text(), 'fixture menu.c32')
        self.assertEqual(before, [(self.stage / f).read_bytes() for f in FILES])
        self.assertFalse(self.record.exists())
        self.assertNotEqual(self.invoke(RESUME, '--resume-iso').returncode, 0)

    def test_firmware_swap_after_checkpoint_cannot_change_embedded_pair(self):
        bios = self.stage.parent / 'rootfs-coresan/opt/vmm/bios'
        bios.mkdir(parents=True)
        payload = self.stage / 'live/filesystem.squashfs'

        def templates(label):
            code, variables = label + b'-code', label + b'-vars'
            (bios / 'OVMF_CODE_4M.fd').write_bytes(code)
            (bios / 'OVMF_VARS_4M.fd').write_bytes(variables)
            (bios / 'OVMF.fd').write_bytes(variables + code)
            return b'fixture:' + variables + code

        original = templates(b'first')
        payload.write_bytes(original)
        self.assertEqual(self.invoke(RECORD).returncode, 0)
        changed = templates(b'later')
        # A repacked payload with the swapped pair no longer matches the record.
        payload.write_bytes(changed)
        self.rejected('--no-bump')
        # Changes outside staging cannot feed a verified, already packed image.
        payload.write_bytes(original)
        result = self.invoke(RESUME, '--resume-iso', '--no-bump')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(payload.read_bytes(), original)
        self.assertEqual((bios / 'OVMF.fd').read_bytes(), b'later-varslater-code')

    def test_new_attempt_expires_checkpoint_even_if_version_stays_the_same(self):
        # The payload guard stops the regular path before any build work.
        result = self.invoke(RESUME, '--no-bump')
        self.assertEqual(result.returncode, 88, result.stderr)
        self.assertFalse(self.record.exists())
        self.assertTrue(all((self.stage / name).is_file() for name in FILES))
        self.rejected('--no-bump')

    def test_version_change_preserves_original_checkpoint_and_naming(self):
        saved = self.record.read_bytes()
        version = self.root / 'VERSION'
        version.write_text('0.2.73\n')
        self.rejected('--no-bump')
        self.assertEqual(self.record.read_bytes(), saved)
        self.assertEqual(version.read_text(), '0.2.73\n')
        version.write_text('0.2.72\n')
        result = self.invoke('COREVM_ISO_TIMESTAMP=0\n' + RESUME, '--resume-iso', '--no-bump')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('corevm-appliance-0.2.72-20261226T204942Z.iso', result.stdout)

    def test_resumed_publication_faults_never_pair_new_image_with_old_checksum(self):
        # Skip EFI and replace xorriso with a tiny payload. Inject errors after
        # each successful rename, including a reported failure after ISO commit.
        script = RESUME + r"""
xorriso() {
    [[ "$3" == -o ]] || return 2
    printf 'new payload' > "$4"
}
mv() {
    command mv "$@" || return 1
    if [[ "$3" == "$ISO_OUTPUT" ]]; then
        (cd "$ROOT/dist" && sha256sum -c "$name.sha256") || return 99
        echo 'verified at ISO rename'
        return 42
    fi
    if [[ "$1" == -fT && "$2" == "$pending/$name.sha256" && "$3" == "$checksum" ]]; then
        [[ "$fault" != checksum ]] || return 41
    fi
    return 0
}
""" + BUILDER[BUILDER.index('# Publish only complete output'):]
        image = self.root / 'dist/corevm-appliance-0.2.72-20261226T204942Z.iso'
        sidecar = image.with_suffix('.iso.sha256')
        image.write_bytes(b'old payload')
        sidecar.write_text(hashlib.sha256(image.read_bytes()).hexdigest() + '  ' + image.name + '\n')
        original = sidecar.read_bytes()
        for fault, code in [('checksum', 41), ('image', 42)]:
            with self.subTest(fault=fault):
                if fault == 'image':
                    self.record_fixture()
                result = self.invoke('fault=' + fault + '\n' + script, '--resume-iso', '--no-bump')
                self.assertEqual(result.returncode, code, result.stderr)
                self.assertNotIn('[9/9] Done!', result.stdout)
                self.assertNotIn('SHA256:', result.stdout)
                self.assertFalse(self.record.exists())
                self.assertFalse(list(self.stage.parent.glob('.publish.*')))
                subprocess.run(['sha256sum', '-c', sidecar.name], cwd=image.parent,
                               capture_output=True, check=True)
                if fault == 'checksum':
                    self.assertEqual(image.read_bytes(), b'old payload')
                    self.assertEqual(sidecar.read_bytes(), original)
                else:
                    self.assertIn('verified at ISO rename', result.stdout)
                    self.assertEqual(image.read_bytes(), b'new payload')
                    self.assertIn('# BUILD_TIMESTAMP=20261226T204942Z', sidecar.read_text())

    def test_failed_bios_copy_leaves_checkpoint_for_retry(self):
        record = self.record.read_bytes()
        copy = 'bios_boot_files "$ISO_STAGING/isolinux"'
        fail = RESUME.replace(copy, ': > "$COREVM_DEPS/usr/lib/ISOLINUX/isolinux.bin"\n' + copy)
        result = self.invoke(fail, '--resume-iso', '--no-bump')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('isolinux.bin', result.stderr)
        self.assertIn('COREVM_DEPS', result.stderr)
        self.assertEqual(self.record.read_bytes(), record)
        (self.root / 'deps/usr/lib/ISOLINUX/isolinux.bin').write_text('restored')
        result = self.invoke(RESUME, '--resume-iso', '--no-bump')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.stage / 'isolinux/isolinux.bin').read_text(), 'restored')
        self.assertFalse(self.record.exists())

    def test_rejects_mixed_payload_and_unexpected_files(self):
        for name in FILES:
            with self.subTest(name=name):
                path = self.stage / name
                original = path.read_bytes()
                path.write_bytes(b'other build')
                self.rejected()
                path.unlink()
                self.rejected()
                path.write_bytes(original)
        (self.stage / 'old.efi').write_bytes(b'foreign')
        self.rejected()
        (self.stage / 'old.efi').unlink()
        (self.stage / 'isolinux/menu.c32').symlink_to('../live/vmlinuz')
        self.rejected()
        self.assertTrue(self.record.exists())

    def test_prior_version_header_cannot_authorize_new_file_list(self):
        old = self.record.read_text().splitlines(keepends=True)
        for name in FILES:
            (self.stage / name).write_text('0.2.73 ' + name)
        newer = self.invoke(RECORD.replace('0.2.72', '0.2.73').replace('204942Z', '205942Z'))
        self.assertEqual(newer.returncode, 0, newer.stderr)
        new = self.record.read_text().splitlines(keepends=True)
        # A stale header and its original footer belong to the old file set.
        self.record.write_text(''.join(old[:1] + new[1:-1] + old[-1:]))
        self.rejected()

    def test_missing_stage_and_expired_checkpoint_do_not_restart_build(self):
        self.stage.rename(self.stage.with_name('expired'))
        self.rejected()
        self.stage.with_name('expired').rename(self.stage)
        self.record.unlink()
        self.rejected('--no-bump')

    def test_rejects_reset_version_change_and_untrusted_record(self):
        self.rejected('--reset')
        self.rejected('--clean')
        (self.root / 'VERSION').write_text('0.2.73')
        self.rejected()
        (self.root / 'VERSION').write_text('0.2.72')
        saved = self.record.read_text()
        for bad in (saved.replace('204942Z', '204943Z'), saved.splitlines()[0] + '\n',
                    saved.replace('live/vmlinuz', '../vmlinuz'), 'invalid\n'):
            self.record.write_text(bad)
            self.rejected()
        self.record.unlink()
        self.rejected()


if __name__ == '__main__':
    unittest.main()
