"""Offline PCI-SMP checks. Only a temporary Python fixture can be executed."""
from contextlib import redirect_stdout, redirect_stderr
import fcntl
import hashlib
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

import pci_smp as smp

SERIAL = (b'boot\r\nPCI-SMP online=0-1 ecam=b0000000\r\n'
          b'PCI-SMP cpu0=cfc cpu1=ecam reads_each=4096 id=29c08086 PASS\r\n')
OUT = (b'\nrunning 1 test\ntest runtime::loop_core::pci_smp::kvm_linux_pci_smp ... ok\n\n'
       b'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 198 filtered out; finished in 2.43s\n\n')
ERR = b'KVM PCI-SMP verified online=0-1 cpu0_cfc=4096 cpu1_ecam=4096 overlap=12\n'


class Evidence(unittest.TestCase):
    def test_complete(self):
        for console in (SERIAL, SERIAL.replace(b'\r', b'')):
            self.assertEqual(smp.evidence(console, OUT, b'boot\n'+ERR), 12)

    def test_serial(self):
        for bad in (b'', SERIAL[:-1], SERIAL*2, SERIAL + b'Kernel panic\n', SERIAL + b'PCI-SMP FAIL\n',
                    b'\n'.join(reversed(SERIAL.splitlines())) + b'\n',
                    *(SERIAL.replace(k, b'x') for k in (b'0-1', b'b0000000', b'cpu1=ecam', b'4096',
                                                       b'29c08086', b'PASS'))):
            with self.assertRaisesRegex(smp.Failure, 'GUEST'):
                smp.evidence(bad, OUT, ERR)

    def test_runtime_requires_one_positive_measured_overlap(self):
        for bad in (b'', ERR*2, b'x'+ERR, ERR[:-1], ERR+b'panicked at', ERR.replace(b'4096', b'4095'),
                    *(ERR.replace(b'=12', b'='+v) for v in (b'0', b'-1', b'01', b'8192', b'1 extra'))):
            with self.assertRaisesRegex(smp.Failure, 'RUNTIME'):
                smp.evidence(SERIAL, OUT, bad)

    def test_exact_test(self):
        for bad in (OUT+ERR, OUT*2, OUT.replace(b'1 passed', b'0 passed'), OUT.replace(b'smp', b'other'),
                    OUT.replace(b'0 failed', b'1 failed'), OUT.replace(b'0 ignored', b'1 ignored')):
            with self.assertRaisesRegex(smp.Failure, 'RUST'):
                smp.evidence(SERIAL, bad, ERR)


class Supervision(unittest.TestCase):
    def setUp(self):
        self.base = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.lock = self.base/'cluster.lock'
        self.cards = self.base/'cards'
        self.pid = self.base/'pid'
        self.enterContext(patch.dict(smp.single.qemu, LOCK=self.lock))
        self.enterContext(patch('preview.ROOT', self.cards))
        self.enterContext(patch.object(smp, 'OUT', self.base))
        self.enterContext(patch.object(smp, 'BIOS', self.base))
        self.enterContext(patch.object(smp, 'INPUTS', {}))
        self.kvm = self.enterContext(patch.object(smp.single, 'accelerator'))
        self.log = self.enterContext(redirect_stdout(io.StringIO()))
        self.enterContext(patch.dict(os.environ, COREVM_CVG1_RENDERER='forbidden', COREVM_PCI_SMP_OTHER='x'))
        for key in ('KERNEL', 'INITRD', 'LINUXBOOT', 'BIOS', 'VGA'):
            self.pin(key, key.encode())
        self.fixture()

    def pin(self, key, data):
        path = self.base/key
        path.write_bytes(data)
        smp.INPUTS[key] = path, hashlib.sha256(data).hexdigest()

    def fixture(self, action='pass'):
        self.pin('HV', f"""#!{sys.executable}
import os, sys, time
from pathlib import Path
assert sys.argv[1:] == ['--ignored','--exact',{smp.TEST!r},'--nocapture','--test-threads=1']
env = {{k:v for k,v in os.environ.items() if k.startswith('COREVM_')}}
assert set(env) == {{'COREVM_PCI_SMP_'+k for k in ('LAB','BIOS_DIR','KERNEL','INITRD','LINUXBOOT')}}
for k in ('KERNEL','INITRD','LINUXBOOT'):
    assert Path(env['COREVM_PCI_SMP_'+k]).read_bytes() == k.encode()
assert Path(env['COREVM_PCI_SMP_BIOS_DIR']) == Path({str(self.base)!r})
assert Path.cwd() == Path(env['COREVM_PCI_SMP_LAB'])
Path({str(self.pid)!r}).write_text(str(os.getpid()))
{action}
Path('pci-smp-com1.raw').write_bytes({SERIAL!r})
sys.stdout.buffer.write({OUT!r})
sys.stderr.buffer.write({ERR!r})
""".encode())
        (self.base/'HV').chmod(0o700)

    def cleanup_check(self, status):
        record, = self.cards.glob('*.json')
        self.assertEqual(json.loads(record.read_text())['status'], status)
        self.assertNotIn('secret', record.read_text()+self.log.getvalue())
        for path in (self.lock, self.base/'single-allgemein.lock'):
            with path.open() as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if self.pid.exists():
            self.assertFalse(Path('/proc', self.pid.read_text()).exists())

    def test_success(self):
        fds = set(os.listdir('/proc/self/fd'))
        smp.run(lambda: False)
        self.kvm.assert_called_once_with('kvm')
        self.assertIn('PCI_SMP_VERIFIED guests=1 vcpus=2', self.log.getvalue())
        self.assertEqual(fds, set(os.listdir('/proc/self/fd')))
        self.cleanup_check('passed')
        root, = self.base.glob('pci-smp-*')
        self.assertEqual(root.stat().st_mode & 0o777, 0o700)
        self.assertEqual(smp.replay(root), 12)
        for name, expected in [('stdout.log', OUT), ('stderr.log', ERR)]:
            self.assertEqual((root/name).read_bytes(), expected)
            self.assertEqual((root/name).stat().st_mode & 0o777, 0o600)

    def test_bad_hash_and_marker(self):
        for path, digest in smp.INPUTS.values():
            data = path.read_bytes()
            path.write_bytes(data + b'x')
            with self.assertRaisesRegex(smp.Failure, 'HASH_MISMATCH'):
                smp.run(lambda: False)
            path.write_bytes(data)
        self.pin('HV', b'other')
        with self.assertRaisesRegex(smp.Failure, 'MARKER_MISSING'):
            smp.run(lambda: False)
        self.kvm.assert_not_called()

    def test_preflight_and_cli(self):
        with patch.object(sys, 'argv', ['fixture','--check-inputs']):
            smp.main()
        for opts in ([], ['--authorized'], ['--authorized-kvm','--check-inputs'],
                     ['--authorized-kvm','--binary','other']):
            with patch.object(sys, 'argv', ['fixture', *opts]), redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                smp.main()
        self.kvm.assert_not_called()

    def test_busy(self):
        with self.lock.open('a') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            with self.assertRaisesRegex(SystemExit, 'busy'):
                smp.run(lambda: False)
        self.kvm.assert_not_called()

    def test_failed(self):
        self.fixture("print('secret'); sys.stderr.write('secret'); sys.exit(1)")
        with self.assertRaisesRegex(smp.Failure, 'TEST_FAILED'):
            smp.run(lambda: False)
        self.cleanup_check('failed')

        root, = self.base.glob('pci-smp-*')
        self.assertEqual((root/'stdout.log').read_bytes(), b'secret\n')
        self.assertEqual((root/'stderr.log').read_bytes(), b'secret')

    def test_invalid_rust_output_retained(self):
        self.fixture("sys.stdout.buffer.write(b'secret')")
        with self.assertRaisesRegex(smp.Failure, 'RUST_RESULT_INVALID'):
            smp.run(lambda: False)
        self.cleanup_check('failed')
        root, = self.base.glob('pci-smp-*')
        self.assertEqual((root/'stdout.log').read_bytes(), b'secret'+OUT)
        self.assertEqual((root/'stderr.log').read_bytes(), ERR)
        with self.assertRaisesRegex(smp.Failure, 'RUST_RESULT_INVALID'):
            smp.replay(root)

    def test_truncation_is_never_proof(self):
        self.fixture("sys.stdout.buffer.write(b'x'*512); sys.stderr.buffer.write(b'y'*512)")
        with patch.object(smp, 'LIMIT', 256), self.assertRaisesRegex(smp.Failure, 'PROOF_TOO_LARGE'):
            smp.run(lambda: False)
        self.cleanup_check('failed')
        root, = self.base.glob('pci-smp-*')
        for name, suffix in [('stdout', OUT), ('stderr', ERR)]:
            self.assertFalse((root/(name+'.log')).exists())
            tail = (root/(name+'.tail')).read_bytes()
            self.assertEqual(len(tail), 256)
            self.assertTrue(tail.endswith(suffix))

    def test_timeout(self):
        self.fixture('time.sleep(30)')
        with patch.object(smp, 'TIMEOUT', 0.3), self.assertRaisesRegex(smp.Failure, 'TIMEOUT'):
            smp.run(lambda: False)
        self.cleanup_check('failed')

    def test_abort(self):
        self.fixture('time.sleep(30)')
        with patch.object(smp, 'TIMEOUT', 3), self.assertRaisesRegex(smp.Failure, 'ABORTED'):
            smp.run(self.pid.exists)
        self.cleanup_check('failed')
