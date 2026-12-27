"""Offline-only CPU worker tests. Both executables are Python fixtures."""
import contextlib
import fcntl
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import cvg1_native as n

OUT = (f'running 1 test\ntest {n.CPU_WORKER} ... ok\n'
       'test result: ok. 1 passed; 0 failed; 0 ignored;').encode()
RELEASE = (b'vgpu_release vm=7 vm_generation=51 percent=35 limit_bytes=2147483648 generation=1 '
           b'frames=3 delivered=3 discarded=0 pool_used_bytes=0 pool_reserved_bytes=0 reason=eof')
ERR = RELEASE + b'\n' + n.WORKER_PROOF + b'\n'
BUDGET = {'COREVM_CVG1_PERCENT': '35', 'COREVM_CVG1_LIMIT_BYTES': '2147483648'}


class WorkerEvidence(unittest.TestCase):
    def test_approved_pairs(self):
        for path, digest, name, expected in (
            (n.WORKER_HV, n.WORKER_HV_SHA256, 'qa-0100/hv-verified',
             '33ed8eda2cbc27e3c726add0678fe884a316b622ced683e0e367643841618a7d'),
            (n.NET_HV, n.NET_HV_SHA256, 'qa-0121-net/hv-verified',
             '2abeab083dd09b32dd0deb84836ec24a4246bf975e534bcf4a98f7ed5e2091fb'),
            (n.WORKER_CHILD, n.WORKER_CHILD_SHA256, 'qa-0100/worker-verified',
             'df246f533e881d4132a4df9f683311c4ba991c00b718c4416476b53c063deed8'),
        ):
            self.assertEqual((path, digest), (n.images.REPO/'dist'/name, expected))

    def test_release_requires_nonzero_broker_identity(self):
        n.verify(OUT, ERR, BUDGET, cpu=True, worker=True)
        for key in (b'vm=7', b'vm_generation=51'):
            for bad in (b'0', b'00', b'-1', b'18446744073709551616', b''):
                with self.subTest(key=key, bad=bad), self.assertRaises(ValueError):
                    n.verify(OUT, ERR.replace(key, key.split(b'=')[0]+b'='+bad), BUDGET, cpu=True, worker=True)
            with self.assertRaises(ValueError):
                n.verify(OUT, ERR.replace(key, b''), BUDGET, cpu=True, worker=True)

    def test_mismatch_budget_release_and_exact_proof(self):
        for bad in (ERR + RELEASE, ERR + n.WORKER_PROOF, RELEASE, n.WORKER_PROOF,
                    ERR + n.CPU_PROOF, ERR.replace(b'only:', b'only: extra'),
                    ERR.replace(n.WORKER_PROOF, b'prefix ' + n.WORKER_PROOF),
                    ERR.replace(b'eof', b'truncated'), ERR.replace(b'frames=3', b'frames=2'),
                    ERR.replace(b'delivered=3', b'delivered=2'), ERR.replace(b'discarded=0', b'discarded=1'),
                    ERR.replace(b'percent=35', b'percent=36'), ERR.replace(b'2147483648', b'1'),
                    ERR.replace(b'generation=1', b'generation=2'), ERR.replace(b'vm=7', b'vm=7 vm=7'),
                    ERR.replace(b'used_bytes=0', b'used_bytes=1'), ERR.replace(b'reserved_bytes=0', b'reserved_bytes=1')):
            with self.assertRaises(ValueError):
                n.verify(OUT, bad, BUDGET, cpu=True, worker=True)
        for bad in (OUT+n.WORKER_PROOF, OUT+RELEASE, OUT.replace(n.CPU_WORKER.encode(), n.CPU.encode()),
                    OUT.replace(n.CPU_WORKER.encode(), n.TEST.encode())):
            with self.assertRaises(ValueError):
                n.verify(bad, ERR, BUDGET, cpu=True, worker=True)
        for cpu, test in ((True, n.CPU), (False, n.TEST)):
            with self.assertRaises(ValueError):
                n.verify(OUT.replace(n.CPU_WORKER.encode(), test.encode()), ERR, BUDGET, cpu=cpu)

    def test_cli_exclusivity_and_authorization(self):
        base = ['fixture', '--binary', 'parent', '--cpu-worker', 'child']
        for extra in ([], ['--authorized-kvm', '--gpu-worker'], ['--authorized-kvm', '--cpu-transport'],
                      ['--authorized-kvm', '--driver-diagnostic', n.images.IRQ_DRIVER]):
            with patch.object(sys, 'argv', base+extra), patch.object(n, 'run') as run, \
                    contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as result:
                n.main()
            self.assertEqual(result.exception.code, 2)
            run.assert_not_called()


class WorkerPair(unittest.TestCase):
    def setUp(self):
        self.base = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.hv, self.child = self.base/'hv', self.base/'worker'
        self.lock = self.base/'cluster.lock'
        self.cards = self.base/'cards'
        for key, value in [('WORKER_HV', self.hv), ('WORKER_CHILD', self.child), ('LINUXBOOT', self.base/'rom')]:
            self.enterContext(patch.object(n, key, value))
        n.LINUXBOOT.write_bytes(b'rom')
        (self.base/'apps/vmmanager/assets/bios').mkdir(parents=True)
        self.enterContext(patch.object(n.images, 'REPO', self.base))
        self.enterContext(patch.object(n.images, 'OUT', self.base))
        self.enterContext(patch.dict(n.single.qemu, LOCK=self.lock))
        self.enterContext(patch('preview.ROOT', self.cards))
        self.kvm = self.enterContext(patch.object(n.single, 'accelerator'))
        self.enterContext(patch.dict(os.environ, {n.PREFIX+k: 'stale' for k in
            ('RENDERER', 'ADAPTER', 'POOL_BYTES', 'CPU_WORKER', 'SESSION', 'LIMIT_BYTES', 'PERCENT')}))
        variant = n.images.PID1_DRIVER
        self.boot = self.base/('cvg1-diagnostic-'+variant)
        self.boot.mkdir()
        archive = b'\n'.join(n.INITRD_MARKERS[variant])
        (self.boot/'cvg1-bzImage').write_bytes(b'kernel')
        (self.boot/'cvg1-initramfs.cpio').write_bytes(archive)
        self.enterContext(patch.dict(n.DIGESTS, KERNEL=n.images.sha(b'kernel')))
        self.enterContext(patch.dict(n.DIAGNOSTICS, {variant: n.images.sha(archive)}))
        self.enterContext(contextlib.redirect_stdout(io.StringIO()))

    def fixtures(self, fault=''):
        self.child.write_text(f"""#!{sys.executable}
import sys, os, time
assert sys.argv[1:] == ['--ignored','--exact',{n.WORKER_TEST!r},'--test-threads=1','--nocapture']
if {fault!r} == 'cancel':
    with open({str(self.base/'pids')!r}, 'w') as f: print(os.getppid(), os.getpid(), file=f)
    time.sleep(20)
print({RELEASE.decode()!r}, file=sys.stderr)
""")
        serial = '\n'.join(n.images.EXPECTED)+'\n'
        if fault == 'serial':
            serial = serial.replace('CVG1 PASS', 'CVG1 FAIL guest-test')
        self.hv.write_text(f"""#!{sys.executable}
# first_status= ahci_command= ahci_bar5= ahci_overlap=
import sys, os, subprocess
from pathlib import Path
assert sys.argv[1:] == ['--exact',{n.CPU_WORKER!r},'--ignored','--nocapture','--test-threads=1']
env = os.environ
assert all(env[k] == v for k,v in {BUDGET!r}.items())
assert not any('COREVM_CVG1_'+k in env for k in ('ADAPTER','POOL_BYTES','RENDERER','SESSION'))
assert Path(env['COREVM_CVG1_INITRD']).parent == Path({str(self.boot)!r})
worker = env['COREVM_CVG1_CPU_WORKER']
assert worker.startswith('/proc/self/fd/') and Path(worker).samefile({str(self.child)!r})
subprocess.run([worker,'--ignored','--exact',{n.WORKER_TEST!r},'--test-threads=1','--nocapture'],
               pass_fds=(int(Path(worker).name),), check=True)
(Path(env['COREVM_CVG1_LAB'])/'com1.raw').write_text({serial!r})
print({OUT.decode()!r})
print({n.WORKER_PROOF.decode()!r}, file=sys.stderr)
""")
        for path, key in [(self.hv, 'WORKER_HV_SHA256'), (self.child, 'WORKER_CHILD_SHA256')]:
            path.chmod(0o700)
            self.enterContext(patch.object(n, key, n.images.sha(path.read_bytes())))

    @staticmethod
    def pci_trace(first='01'):
        from test_cvg1_native import FirstStatus
        sample = FirstStatus.sample
        return (sample('prepare') + sample('attached') +
                sample('serial', ' ahci_command=0107 ahci_bar5=febfc000 ahci_overlap=none'
                       f' first_status={first}', status='0f').replace(b'controlq=false', b'controlq=true'))

    def net_fixture(self, trace):
        self.fixtures()
        self.net = self.base/'net'
        self.net.write_text(self.hv.read_text() +
                            f"(Path(env['COREVM_CVG1_LAB'])/'pci.log').write_bytes({trace!r})\n")
        self.net.chmod(0o700)
        self.enterContext(patch.object(n, 'NET_HV', self.net))
        self.enterContext(patch.object(n, 'NET_HV_SHA256', n.images.sha(self.net.read_bytes())))

    def test_net_ack_and_release_to_monitor(self):
        self.net_fixture(self.pci_trace())
        n.run(self.net, lambda: False, cpu_worker=self.child)
        step = self.check_card('passed')
        self.assertIn('PCI_ACKNOWLEDGE_VERIFIED', step)
        self.assertIn('PCI_FINAL_SERIAL_VERIFIED', step)
        self.assertIn('Freigabe bestätigt', step)

    def test_net_requires_ack_even_with_valid_worker_release(self):
        self.net_fixture(self.pci_trace('03'))
        with self.assertRaisesRegex(ValueError, 'ACKNOWLEDGE'):
            n.run(self.net, lambda: False, cpu_worker=self.child)
        self.assertNotIn('Freigabe bestätigt', self.check_card('failed'))
        good = self.pci_trace()
        for bad in (b'', good[:-1], good + good, good.replace(b' first_status=01', b''),
                    self.pci_trace('80'), self.pci_trace('00')):
            (self.base/'pci.log').write_bytes(bad)
            with self.assertRaisesRegex(ValueError, 'ACKNOWLEDGE'):
                n.report_cpu(self.base, self.net, require_ack=True)

    def test_net_final_snapshot_separate_from_ack(self):
        good = self.pci_trace()
        prepare, attached, serial = good.splitlines(keepends=True)
        ack = prepare + attached.replace(b'\n', b' first_status=01\n')
        final = serial.replace(b' first_status=01', b'')
        self.assertEqual(n.pci_results(ack + final, require_ack=True), n.pci_results(good))
        with self.assertRaisesRegex(n.FinalSnapshotError, 'PCI_FINAL_SERIAL_MISSING'):
            n.pci_results(ack, require_ack=True)
        # A previous good observation must never mask a later failure.
        for value in (b'00', b'07', b'04', b'4f', b'8f', b'ff'):
            with self.subTest(status=value), self.assertRaisesRegex(n.FinalSnapshotError, 'DRIVER_NOT_READY'):
                n.pci_results(good + final.replace(b' status=0f', b' status='+value), require_ack=True)
        collision = final.replace(b'febfc000', b'feb01000')
        for bad in (collision, collision.replace(b'overlap=none', b'overlap=active'),
                    collision.replace(b'ahci_command=0107', b'ahci_command=0105'),
                    final.replace(b'overlap=none', b'overlap=unknown'),
                    final.replace(b'febfc000', b'febfc001'),
                    final.split(b' ahci_command=')[0]+b'\n'):
            self.assertEqual(n.first_status(good + bad), 'PCI_FIRST_STATUS_CHANGED')
            with self.assertRaisesRegex(n.FinalSnapshotError, 'BAR5_UNVERIFIED'):
                n.pci_results(good + bad, require_ack=True)

    def test_net_inactive_final_queue_fails_monitor_despite_ack_and_release(self):
        self.net_fixture(self.pci_trace().replace(b'controlq=true', b'controlq=false'))
        with self.assertRaisesRegex(n.FinalSnapshotError, 'CONTROLQ_INACTIVE'):
            n.run(self.net, lambda: False, cpu_worker=self.child)
        step = self.check_card('failed')
        self.assertIn('PCI_ACKNOWLEDGE_VERIFIED', step)
        self.assertIn('PCI_FINAL_CONTROLQ_INACTIVE', step)
        self.assertNotIn('PCI_FINAL_SERIAL_VERIFIED', step)

    def test_net_swaps_and_unapproved_combinations(self):
        self.net_fixture(self.pci_trace())
        copy = self.base/'copy'
        copy.write_bytes(self.net.read_bytes())
        copy.chmod(0o700)
        for path in (self.net, copy):
            for opts in ({}, dict(cpu=True), dict(cpu=True, diagnostic=n.images.PID1_DRIVER)):
                with self.assertRaises(n.BinaryMismatch):
                    n.run(path, lambda: False, **opts)
        for parent, child in ((copy, self.child), (self.net, self.hv)):
            with self.assertRaises(n.BinaryMismatch):
                n.run(parent, lambda: False, cpu_worker=child)
        for variant in set(n.DIAGNOSTICS) - {n.images.PID1_DRIVER}:
            with self.assertRaises(n.BinaryMismatch):
                n.run(self.net, lambda: False, cpu_worker=self.child, diagnostic=variant)
        for dest, source in ((self.hv, self.net), (self.net, self.hv), (self.child, self.net)):
            original = dest.read_bytes()
            dest.write_bytes(source.read_bytes())
            with self.assertRaisesRegex(n.BinaryMismatch, 'SHA-256'):
                n.run(self.hv if dest == self.hv else self.net, lambda: False, cpu_worker=self.child)
            dest.write_bytes(original)
        self.kvm.assert_not_called()
        self.assertFalse(self.cards.exists())

    def check_card(self, status):
        record, = self.cards.glob('*.json')
        card = json.loads(record.read_text())
        self.assertEqual(card['status'], status)
        self.assertIn('CPU-Testworker', card['name'])
        self.assertNotIn('GPU-Worker', record.read_text())
        with self.lock.open() as lab:
            fcntl.flock(lab, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return card['step']

    def test_success_and_cleanup(self):
        self.fixtures()
        fds = set(os.listdir('/proc/self/fd'))
        n.run(self.hv, lambda: False, cpu_worker=self.child)
        self.assertEqual(fds, set(os.listdir('/proc/self/fd')))
        self.assertIn('Freigabe bestätigt', self.check_card('passed'))

    def test_incomplete_serial(self):
        self.fixtures('serial')
        with self.assertRaises(ValueError):
            n.run(self.hv, lambda: False, cpu_worker=self.child)
        self.assertNotIn('Freigabe bestätigt', self.check_card('failed'))

    def test_wrong_mode_path_and_hash(self):
        self.fixtures()
        for path in (self.hv, self.child):
            with self.assertRaises(n.BinaryMismatch):
                n.run(path, lambda: False, cpu=True)
            copy = self.base/'copy'
            copy.write_bytes(path.read_bytes())
            with self.assertRaises(n.BinaryMismatch):
                n.run(copy, lambda: False)
        for opts in (dict(cpu=True), dict(diagnostic=n.images.IRQ_DRIVER)):
            with self.assertRaises(n.BinaryMismatch):
                n.run(self.hv, lambda: False, cpu_worker=self.child, **opts)
        with self.assertRaises(n.BinaryMismatch):
            n.run(self.child, lambda: False, cpu_worker=self.hv)
        for path in (self.child, self.hv):
            data = path.read_bytes()
            path.write_bytes(data+b'changed')
            with self.assertRaises(n.BinaryMismatch):
                n.run(self.hv, lambda: False, cpu_worker=self.child)
            path.write_bytes(data)
        self.kvm.assert_not_called()
        self.assertFalse(self.cards.exists())

    def test_abort_reaps_both_processes_and_closes_fds(self):
        # Keep the subreaper setting local to the fixture supervisor, like main().
        program = """
import ctypes, os
from test_cvg1_worker import WorkerPair, n
assert ctypes.CDLL(None).prctl(36, 1, 0, 0, 0) == 0
case = WorkerPair()
try:
    case.setUp()
    case.fixtures('cancel')
    pids = case.base/'pids'
    fds = set(os.listdir('/proc/self/fd'))
    with case.assertRaisesRegex(RuntimeError, 'Aborted'):
        n.run(case.hv, lambda: pids.exists() and pids.stat().st_size, cpu_worker=case.child)
    case.assertEqual(fds, set(os.listdir('/proc/self/fd')))
    case.check_card('failed')
    parent, child = pids.read_text().split()
    for pid in (parent, child):
        case.assertFalse((n.Path('/proc')/pid).exists())
finally:
    case.doCleanups()
"""
        subprocess.run([sys.executable, '-B', '-c', program], cwd=Path(__file__).parent, check=True, timeout=8)

    def test_archive_corruption_and_worker_changed_after_preflight(self):
        self.fixtures()
        with patch.object(subprocess, 'Popen') as spawn:
            with n.checked_pair(self.hv, n.images.PID1_DRIVER, self.child) as (exe, child):
                self.child.rename(self.base/'replaced')
                with self.assertRaises(n.BinaryMismatch):
                    n.supervise(exe, {n.PREFIX+'LAB': str(self.base)}, lambda: False, None, cpu=True, worker=child)
            (self.base/'replaced').rename(self.child)
            (self.boot/'cvg1-initramfs.cpio').write_bytes(b'wrong')
            with self.assertRaisesRegex(ValueError, 'boot artifact'):
                n.run(self.hv, lambda: False, cpu_worker=self.child)
            spawn.assert_not_called()
        self.assertFalse(self.cards.exists())
