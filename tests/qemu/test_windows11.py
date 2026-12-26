"""No guest or swtpm process is launched by this suite."""
import io
import json
import subprocess
import tempfile
import unittest
from contextlib import redirect_stdout, redirect_stderr
from pathlib import Path
from unittest.mock import Mock, patch

import windows11 as win


class WindowsDemo(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def test_missing_image_never_launches(self):
        with patch.object(win, 'observe') as launch, patch.object(win, 'tpm_support', return_value='ok'), \
                redirect_stderr(io.StringIO()), redirect_stdout(io.StringIO()) as output:
            self.assertEqual(win.main(['--dry-run']), 0)
            self.assertIn('Kein Medium', output.getvalue())
            with self.assertRaises(SystemExit) as error:
                win.main([])
            self.assertEqual(error.exception.code, 2)
            launch.assert_not_called()

    def test_only_standalone_images(self):
        for path in (Path('/dev/null'), self.root, self.root / 'setup.iso'):
            if path.suffix == '.iso':
                path.touch()
            with self.assertRaises(ValueError):
                win.inspect_image(path)
        disk = self.root / 'demo.qcow2'
        subprocess.run(['qemu-img', 'create', '-q', '-f', 'qcow2', disk, '64G'], check=True)
        before = disk.read_bytes()
        image, fmt = win.inspect_image(disk)
        work = self.root / 'overlay.qcow2'
        win.qemu['overlay'](image, work, fmt)
        info = json.loads(subprocess.check_output(['qemu-img', 'info', '--output=json', work]))
        self.assertEqual(info['backing-filename'], str(disk))
        self.assertEqual(disk.read_bytes(), before)
        with self.assertRaisesRegex(ValueError, 'Backing'):
            win.inspect_image(work)
        small = self.root / 'small.raw'
        small.write_bytes(bytes(1024))
        with self.assertRaisesRegex(ValueError, '64 GiB'):
            win.inspect_image(small)

    def test_missing_secure_boot_or_keys(self):
        descriptor = self.root / 'firmware.json'
        for features in (['secure-boot'], ['enrolled-keys']):
            descriptor.write_text(json.dumps({'interface-types': ['uefi'],
                                              'mapping': {'device': 'flash'}, 'features': features}))
            with self.assertRaisesRegex(ValueError, 'Secure Boot'):
                win.firmware(descriptor)

    def test_tpm2_required(self):
        with patch('shutil.which', return_value='/fixture/swtpm'), \
                patch('subprocess.check_output', return_value=b'{"features":["tpm-1.2"]}'):
            with self.assertRaisesRegex(ValueError, 'TPM-2.0'):
                win.tpm_support()

    def test_cleanup_when_tpm_dies(self):
        proc = Mock()
        proc.poll.return_value = 1
        with patch('subprocess.Popen', return_value=proc), patch.dict(win.qemu, node=Mock()) as helpers:
            with self.assertRaisesRegex(RuntimeError, 'swtpm'), win.ExitStack() as stack:
                win.start_tpm(stack, self.root)
            proc.wait.assert_called_once()
            helpers['node'].assert_not_called()

    def test_qmp_failure_stops_vm_before_tpm_and_discards_vars(self):
        events = []
        paths = []
        template = self.root / 'vars'
        template.write_bytes(b'pristine')

        def tpm(stack, root):
            paths.append(root)
            stack.callback(events.append, 'TPM stopped')
            return root / 'tpm.sock'

        def node(stack, disk, accel, name, options, **kwargs):
            stack.callback(events.append, 'VM stopped')
            self.assertTrue(kwargs['sata'])
            self.assertEqual(kwargs['memory'], 4096)
            self.assertIn('q35,smm=on', options)
            self.assertIn('tpm-crb,tpmdev=tpm0', options)
            self.assertIn('Windows 11', name)
            self.assertEqual(disk.parent, paths[0])
            (disk.parent / 'vars.fd').write_bytes(b'changed')
            return Mock(), None

        checks = {'Image': (self.root / 'demo.raw', 'raw'), 'Firmware': (self.root / 'code', template)}
        with patch.object(win, 'start_tpm', tpm), patch.dict(
                win.qemu, overlay=Mock(), node=node, command=Mock(return_value=[])):
            with self.assertRaisesRegex(RuntimeError, 'TPM-CRB'):
                win.observe(checks, 5)
        self.assertEqual(events, ['VM stopped', 'TPM stopped'])
        self.assertEqual(template.read_bytes(), b'pristine')
        self.assertFalse(paths[0].exists())


if __name__ == '__main__':
    unittest.main()
