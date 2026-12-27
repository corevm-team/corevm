"""Offline: execute a local libtest stand-in, never a renderer or a guest."""
import hashlib
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import MagicMock, patch

import cvg1_native as n
from test_cvg1_native import OUT, RELEASE, SERIAL
from test_cvg1_vdrs_log import LOG

ADAPTER = 'pci:0000:01:00.0'
WORKER = f'Vulkan adapter={ADAPTER} sessions=1 pool_bytes=32800\n'.encode() + LOG
MARK = 'CVG1 VDRS vm=1 vm_generation=42 pool_bytes=32800 exit_code=0'


class Dynamic(unittest.TestCase):
    def setUp(self):
        self.base = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.fake = self.base/'fixture'
        self.fake.touch(mode=0o700)
        boot = self.base/n.images.REOPEN
        boot.mkdir()
        (boot/'cvg1-bzImage').write_bytes(b'kernel')
        (boot/'cvg1-initramfs.cpio').write_bytes(b'archive')
        (self.base/'apps/vmmanager/assets/bios').mkdir(parents=True)
        self.enterContext(patch.multiple(n.images, OUT=self.base, REPO=self.base))
        self.enterContext(patch.multiple(n, LINUXBOOT=self.fake,
                          DIGESTS=dict(KERNEL=n.images.sha(b'kernel'), INITRD=n.images.sha(b'archive'))))
        self.enterContext(patch.dict(os.environ, dict(COREVM_CVG1_RENDERER=str(self.fake),
                          COREVM_CVG1_ADAPTER=ADAPTER, COREVM_CVG1_POOL_BYTES='32800'), clear=True))
        self.monitor = MagicMock()
        self.enterContext(patch.dict(n.single.qemu, LOCK=self.base/'test.lock', VMPreview=self.monitor))
        self.enterContext(patch.object(n.single, 'accelerator'))
        self.output = self.enterContext(patch('builtins.print'))

    def fixture(self, marker=MARK, worker=WORKER, serial=SERIAL, stdout=OUT, code=0):
        self.fake.write_text(f"""#!{sys.executable}
import os, sys
from pathlib import Path
assert sys.argv[1:] == ['--exact', {n.TEST!r}, '--ignored', '--nocapture', '--test-threads=1']
assert os.environ['COREVM_CVG1_VDRS'] == '1'
assert 'COREVM_CVG1_PERCENT' not in os.environ and 'COREVM_CVG1_LIMIT_BYTES' not in os.environ
root = Path(os.environ['COREVM_CVG1_LAB'])
(root/'com1.raw').write_text({serial!r})
(root/'worker.stderr').write_bytes({worker!r})
print({stdout!r})
print({marker!r}, file=sys.stderr)
sys.exit({code})
""")

    def test_end_to_end(self):
        self.fixture()
        n.run(self.fake, lambda: False, vdrs=True)
        path, = self.base.glob('native-*/vdrs.json')
        self.assertEqual(path.with_name('worker.stderr').read_bytes(), WORKER)
        self.assertFalse(path.with_name('hardware.json').exists())
        self.assertEqual(json.loads(path.read_bytes()), dict(mode='vdrs', gpu_ns=40,
                         dispatch_gpu_ns=[10, 15, 15], configured_pool_bytes=32800,
                         worker_log_sha256=hashlib.sha256(WORKER).hexdigest(),
                         active=0, pool_used_bytes=0, delivered=3,
                         com1=['begin', 'frame_0_16384', 'frame_1_16384', 'pass']))
        self.output.assert_any_call('CVG1 vDRS', path.read_text().strip(), flush=True)
        self.assertNotIn(ADAPTER, str(self.output.call_args_list))
        self.assertTrue(self.monitor.return_value.__enter__.return_value.finish.call_args.args[0])

    def test_no_success(self):
        for case in [dict(marker=RELEASE), dict(marker=MARK+'\n'+MARK), dict(marker=MARK+'\n'+RELEASE),
                     dict(marker=MARK.replace('vm=1', 'vm=2')), dict(marker=MARK.replace('42', '43')),
                     dict(marker=MARK.replace('32800', '32801')), dict(marker=MARK.replace('code=0', 'code=1')),
                     dict(worker=WORKER.replace(b'sessions=1', b'sessions=2')), dict(worker=WORKER[:-1]),
                     dict(worker=WORKER.replace(b'credit_waits=1', b'credit_waits=18446744073709551616')),
                     dict(stdout=OUT+'\ntest other ... ok'), dict(worker=b''), dict(code=1), dict(stdout=OUT.replace(n.TEST, n.CPU)),
                     *(dict(serial=SERIAL.replace(line+'\n', '')) for line in n.images.EXPECTED)]:
            with self.subTest(case=case):
                self.fixture(**case)
                with self.assertRaises((ValueError, RuntimeError)):
                    n.run(self.fake, lambda: False, vdrs=True)
                self.assertFalse(list(self.base.glob('native-*/*.json')))
                self.assertFalse(self.monitor.return_value.__enter__.return_value.finish.call_args.args[0])
        self.assertNotIn('CVG1 vDRS', str(self.output.call_args_list))

    def test_unsafe_log(self):
        path = self.base/'worker.stderr'
        env = n.environment(False, vdrs=True)
        env[n.PREFIX+'LAB'] = str(self.base)
        target = self.base/'other'
        target.write_bytes(WORKER)
        path.symlink_to(target)
        with self.assertRaises(OSError):
            n.verify(OUT.encode(), MARK.encode(), env)
        path.unlink()
        path.write_bytes(b'x'*8449)
        with self.assertRaises(ValueError):
            n.verify(OUT.encode(), MARK.encode(), env)

    def test_modes(self):
        with patch.object(n.subprocess, 'Popen') as launch:
            for key, value in [('PERCENT', '15'), ('LIMIT_BYTES', '65536'),
                               ('POOL_BYTES', '32799'), ('ADAPTER', 'auto')]:
                with patch.dict(os.environ, {n.PREFIX+key: value}), self.assertRaises(ValueError):
                    n.run(self.fake, lambda: False, vdrs=True)
            for opts in (dict(cpu=True), dict(cpu_worker=self.fake), dict(diagnostic=n.FIRST_STATUS)):
                with self.assertRaises(ValueError):
                    n.run(self.fake, lambda: False, vdrs=True, **opts)
            launch.assert_not_called()
        with patch.dict(os.environ, dict(COREVM_CVG1_VDRS='1', COREVM_CVG1_PERCENT='15',
                                         COREVM_CVG1_LIMIT_BYTES='32800')):
            env = n.environment(False)
            self.assertNotIn(n.PREFIX+'VDRS', env)
            with self.assertRaises(ValueError):
                n.verify(OUT.encode(), (RELEASE+'\n'+MARK).encode(), env)

    def test_cli_requires_explicit_hardware(self):
        args = ['cvg1_native.py', '--binary', str(self.fake), '--authorized-kvm', '--vdrs']
        with patch.object(n.ctypes, 'CDLL') as libc, patch.object(n.signal, 'signal'), patch.object(n, 'run') as run:
            libc.return_value.prctl.return_value = 0
            with patch.object(sys, 'argv', args+['--cpu-transport']), patch('sys.stderr'), self.assertRaises(SystemExit):
                n.main()
            libc.assert_not_called()
            run.assert_not_called()
            with patch.object(sys, 'argv', args+['--gpu-worker']):
                n.main()
            self.assertTrue(run.call_args.kwargs['vdrs'])

    def test_cancel_after_proof(self):
        self.fixture()
        with patch.object(n, 'supervise', return_value={}), self.assertRaises(RuntimeError):
            n.run(self.fake, iter([False, True]).__next__, vdrs=True)
        self.assertFalse(list(self.base.glob('native-*/*.json')))
