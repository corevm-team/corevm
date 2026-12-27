"""Offline-only. The fake test process and worker have no VM or device code."""
from contextlib import ExitStack
from functools import partial
import fcntl
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import MagicMock, Mock, patch

import cvg1_native as native

OUT = f'running 1 test\ntest {native.TEST} ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored;'
RELEASE = ('vgpu_release vm=7 vm_generation=2 percent=10 limit_bytes=65536 generation=1 '
           'frames=3 delivered=3 discarded=0 pool_used_bytes=0 pool_reserved_bytes=0 reason=eof')
SERIAL = '\n'.join(native.images.EXPECTED) + '\n'


class FirstStatus(unittest.TestCase):
    @staticmethod
    def sample(phase, suffix='', status='00'):
        return (f'{phase} slot=06 id=10501af4 command=0003 pci_status=0010 cap=40 '
                f'bar=feb00000 status={status} offered=0000000100000002 accepted=0000000000000000 '
                'controlq=false feature_pages=1 status_writes=0000000000000000 '
                f'probe_reads=00000000{suffix}\n').encode()

    def setUp(self):
        self.prefix = self.sample('prepare') + self.sample('attached')
        self.zero = self.sample('serial')
        self.reset = self.sample('serial', ' first_status=01')

    def combined(self, bar, claim, command=3, gpu_command=0x103, first=''):
        suffix = f' ahci_command={command:04x} ahci_bar5={bar:08x} ahci_overlap={claim}' + first
        return (self.sample('serial', suffix).replace(b'bar=feb00000', b'bar=febf8000')
                .replace(b' command=0003', f' command={gpu_command:04x}'.encode()))

    def test_all_ahci_pages_and_adjacent_ranges(self):
        for bar in range(0xfebf7000, 0xfebfd000, 0x1000):
            claim = 'active' if 0xfebf8000 <= bar < 0xfebfc000 else 'none'
            with self.subTest(bar=bar):
                data = self.prefix + self.combined(bar, claim)
                self.assertEqual(native.pci_results(data, instrumented=True),
                                 ('PCI_FIRST_STATUS_UNCHANGED_ZERO', 'PCI_AHCI_OVERLAP_' + claim.upper()))

    def test_decode_required_on_both_devices(self):
        for commands in ((1, 3), (3, 0x105), (0, 0)):
            for claim, expected in [('none', 'PCI_AHCI_OVERLAP_NONE'), ('active', native.AHCI_UNKNOWN)]:
                data = self.prefix + self.combined(0xfebf8000, claim, *commands)
                self.assertEqual(native.pci_results(data)[1], expected)

    def test_only_latest_serial_geometry_but_keep_first_status(self):
        active = self.combined(0xfebf9000, 'active', first=' first_status=01')
        adjacent = self.combined(0xfebfc000, 'none')
        self.assertEqual(native.pci_results(self.prefix + active + adjacent),
                         ('PCI_FIRST_STATUS_CHANGED', 'PCI_AHCI_OVERLAP_NONE'))
        # Same transition as serial_ahci_decoding_and_first_status_share_one_sample.
        transition = self.combined(0xfebfb000, 'active') + self.combined(0xfebfc000, 'none', first=' first_status=01')
        self.assertEqual(native.pci_results(self.prefix + transition),
                         ('PCI_FIRST_STATUS_CHANGED', 'PCI_AHCI_OVERLAP_NONE'))
        for data in (self.prefix + self.reset, self.prefix + active + self.zero):
            self.assertEqual(native.pci_results(data), ('PCI_FIRST_STATUS_CHANGED', native.AHCI_UNKNOWN))

    def test_missing_invalid_or_contradictory_ahci_evidence(self):
        row = self.combined(0xfebf8000, 'active')
        for bad in (self.zero, self.combined(0xfebf8000, 'unknown'), self.combined(0xfebf8000, 'none'),
                    self.combined(0xfebfc000, 'active'), self.combined(0xfebf8001, 'active'),
                    self.combined(0xfec00000, 'none'), self.combined(0xdffff000, 'none'),
                    self.combined(0xfebf8000, 'active', 0xffff), self.combined(0xfebf8000, 'active', 3, 0xffff),
                    row.replace(b'bar=febf8000', b'bar=febf7000')):
            self.assertEqual(native.pci_results(self.prefix + bad)[1], native.AHCI_UNKNOWN)
        for bad in (self.prefix + row.replace(b' ahci_command=0003', b''),
                    self.prefix + row.replace(b'active', b'active ahci_overlap=none'),
                    self.sample('prepare') + row.replace(b'serial', b'attached') + row):
            self.assertEqual(native.pci_results(bad, instrumented=True), native.NO_SAMPLE)

    def test_once_even_if_reset_or_followed_by_other_values(self):
        for data in (self.prefix + self.reset, self.prefix + self.reset + self.sample('serial', status='03'),
                     self.prefix + self.zero * 29 + self.sample('serial', ' first_status=80', '80')):
            self.assertEqual(native.first_status(data), 'PCI_FIRST_STATUS_CHANGED')

    def test_no_inference_from_rolling_trace_or_malformed_log(self):
        data = self.prefix + self.zero
        self.assertEqual(native.first_status(data), native.PCI_MISSING)
        masked = data.replace(b'status_writes=0000000000000000', b'status_writes=000000000000000c')
        self.assertEqual(native.first_status(masked, instrumented=True), 'PCI_FIRST_STATUS_UNCHANGED_ZERO')
        for bad in (b'', self.prefix, data[:-1], data + data, self.prefix + self.reset * 2,
                    self.prefix + self.sample('serial', status='01'),
                    self.prefix + self.sample('serial', ' first_status=00'),
                    self.prefix + self.sample('serial', ' first_status=secret'),
                    self.prefix + self.sample('serial', ' first_status=01 first_status=02'),
                    data.replace(b'slot=06', b'slot=07'), self.prefix + self.zero * 31):
            self.assertEqual(native.first_status(bad, instrumented=True), native.PCI_MISSING)

    def test_checked_producer_required_for_unchanged_zero(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root/'fixture'
            (root/'pci.log').write_bytes(self.prefix + self.zero)
            for name, variant, expected in [('BAR', native.images.BAR_DRIVER, native.PCI_MISSING),
                                            ('STATUS', native.FIRST_STATUS, 'PCI_FIRST_STATUS_UNCHANGED_ZERO'),
                                            ('PID1', native.images.PID1_DRIVER, 'PCI_FIRST_STATUS_UNCHANGED_ZERO')]:
                payload = name.encode()
                if name == 'PID1':
                    payload += b'\0'.join(native.AHCI_BINARY_MARKERS)
                binary.write_bytes(payload)
                binary.chmod(0o700)
                with patch.object(native, name+'_BINARY', binary), \
                        patch.object(native, name+'_SHA256', native.images.sha(payload)), \
                        native.checked_binary(binary, variant) as exe:
                    self.assertEqual(native.cpu_status(root, exe), expected)
                    self.assertEqual(native.cpu_status(root, binary), native.PCI_MISSING)


class Native(unittest.TestCase):
    def setUp(self):
        self.base = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.env = {'COREVM_CVG1_POOL_BYTES': '131072', 'COREVM_CVG1_LIMIT_BYTES': '65536', 'COREVM_CVG1_PERCENT': '10',
                    'COREVM_CVG1_LAB': str(self.base)}
        self.fake = self.base/'fixture'
        self.view = Mock()
        (self.base/'apps/vmmanager/assets/bios').mkdir(parents=True)
        boot = self.base/'linuxboot_dma.bin'
        boot.write_bytes(b'fixture')
        self.enterContext(patch.object(native.images, 'REPO', self.base))
        self.enterContext(patch.object(native, 'LINUXBOOT', boot))

    def fixture(self, script):
        self.fake.write_text(f'#!{sys.executable}\nimport os, sys, time\n' + script)
        self.fake.chmod(0o700)

    def test_exact_arguments_and_com1(self):
        self.fixture(f"""
assert sys.argv[1:] == ['--exact', {native.TEST!r}, '--ignored', '--nocapture', '--test-threads=1']
print({OUT!r})
print({RELEASE!r}, file=sys.stderr)
with open(os.environ['COREVM_CVG1_LAB']+'/com1.raw','x') as f:
    f.write({SERIAL!r})
""")
        proof = native.supervise(self.fake, self.env, lambda: False, self.view)
        self.assertNotIn('gpu_ns', proof)
        (self.base/'com1.raw').unlink()
        with patch.object(native.images, 'check_serial', side_effect=ValueError) as check, self.assertRaises(ValueError):
            native.supervise(self.fake, self.env, lambda: False, self.view)
        check.assert_called_once_with(SERIAL.encode())

    def hardware_fixture(self, stack, serial, release):
        self.fixture(f"""
print({OUT!r})
print({release!r}, file=sys.stderr)
with open(os.environ['COREVM_CVG1_LAB']+'/com1.raw','x') as stream:
    stream.write('private-console-data\\n')
    stream.write({serial!r})
""")
        env = dict(self.env, COREVM_CVG1_ADAPTER='private-adapter', COREVM_CVG1_PERCENT='15',
                   COREVM_CVG1_LIMIT_BYTES='16777216', COREVM_CVG1_POOL_BYTES='33554432')
        stack.enter_context(patch.object(native.images, 'OUT', self.base))
        stack.enter_context(patch.dict(native.single.qemu, LOCK=self.base/'test.lock', VMPreview=MagicMock()))
        stack.enter_context(patch.object(native.single, 'accelerator'))
        stack.enter_context(patch.object(native, 'environment', return_value=env))
        return stack.enter_context(patch('builtins.print'))

    def test_hardware_evidence_only_checked_numbers_and_com1(self):
        release = RELEASE.replace('percent=10', 'percent=15').replace('65536', '16777216')
        output = self.hardware_fixture(self.enterContext(ExitStack()), SERIAL, release + ' gpu_ns=12345 extra=private-session')
        native.run(self.fake, lambda: False)
        path, = self.base.glob('native-*/hardware.json')
        record = path.read_text()
        self.assertEqual(json.loads(record), dict(percent=15, limit_bytes=16777216,
                         configured_pool_bytes=33554432, pool_used_bytes=0, pool_reserved_bytes=0,
                         gpu_ns=12345, com1=['begin', 'frame_0_16384', 'frame_1_16384', 'pass']))
        output.assert_any_call('CVG1 hardware', record.strip(), flush=True)
        self.assertNotIn('private-', str(output.call_args_list))
        self.assertTrue(native.single.qemu['VMPreview'].return_value.__enter__.return_value.finish.call_args.args[0])

    def test_incomplete_hardware_evidence_stays_unpublished(self):
        release = RELEASE.replace('percent=10', 'percent=15').replace('65536', '16777216')
        cases = [(SERIAL.replace(line + '\n', ''), release) for line in native.images.EXPECTED]
        cases += [(SERIAL, release.replace('percent=15', 'percent=14')),
                  (SERIAL, release.replace('16777216', '16777215')),
                  (SERIAL, release + ' gpu_ns=private-data'),
                  (SERIAL, release + ' gpu_ns=' + str(2**128))]
        for i, (serial, report) in enumerate(cases):
            with self.subTest(case=i), ExitStack() as stack:
                output = self.hardware_fixture(stack, serial, report)
                with self.assertRaises(ValueError):
                    native.run(self.fake, lambda: False)
                self.assertFalse(list(self.base.glob('native-*/hardware.json')))
                self.assertNotIn('CVG1 hardware', str(output.call_args_list))
                self.assertFalse(native.single.qemu['VMPreview'].return_value.__enter__.return_value.finish.call_args.args[0])

    def test_hardware_cancel_or_existing_record(self):
        for cancel in (True, False):
            with self.subTest(cancel=cancel), ExitStack() as stack:
                output = self.hardware_fixture(stack, SERIAL, RELEASE)
                stopped = False

                def completed(binary, env, *args, **kwargs):
                    nonlocal stopped, path
                    path = Path(env[native.PREFIX+'LAB'])/'hardware.json'
                    stopped = cancel
                    if not cancel:
                        path.write_text('existing')
                    return dict(percent=15)

                path = None
                with patch.object(native, 'supervise', side_effect=completed), self.assertRaises(
                        RuntimeError if cancel else FileExistsError):
                    native.run(self.fake, lambda: stopped)
                if cancel:
                    self.assertFalse(path.exists())
                else:
                    self.assertEqual(path.read_text(), 'existing')
                self.assertNotIn('CVG1 hardware', str(output.call_args_list))

    def test_refuse_wrong_count_or_release(self):
        for out, err in [(OUT.replace('1 passed', '0 passed'), RELEASE), (OUT+OUT, RELEASE),
                         (OUT, RELEASE.replace('delivered=3', 'delivered=2')),
                         (OUT, RELEASE.replace('reserved_bytes=0', 'reserved_bytes=1')),
                         (OUT, RELEASE+' reason=eof'), (OUT, RELEASE+'\n'+RELEASE),
                         (OUT, ''), (OUT.replace(native.TEST, 'other'), RELEASE)]:
            with self.assertRaises(ValueError):
                native.verify(out.encode(), err.encode(), self.env)

    def test_busy_before_preview(self):
        view = Mock()
        with patch.object(native.single, 'reservation', side_effect=SystemExit) as lock, \
                patch.dict(native.single.qemu, VMPreview=view), self.assertRaises(SystemExit):
            native.run(self.fake, lambda: False)
        lock.assert_called_once_with('Allgemein', native.single.qemu['LOCK'])
        view.assert_not_called()

    def test_monitor_and_lock_for_success_and_failure(self):
        for failure in (False, True):
            with self.subTest(failure=failure), patch.object(native.images, 'OUT', self.base), \
                    patch.dict(native.single.qemu, LOCK=self.base/'cluster.lock', VMPreview=MagicMock()) as qemu, \
                    patch.object(native.single, 'accelerator') as kvm, \
                    patch.object(native, 'environment', return_value=self.env.copy()), \
                    patch('builtins.print'), patch.object(native, 'supervise') as check:
                def inside(binary, env, cancelled, preview, *, cpu, worker):
                    with self.assertRaises(SystemExit):
                        with native.single.reservation('Allgemein', qemu['LOCK']):
                            self.fail('double reservation')
                    if failure:
                        raise ValueError
                    return dict(percent=10)
                check.side_effect = inside
                if failure:
                    with self.assertRaises(ValueError):
                        native.run(Path(__file__), lambda: False)
                else:
                    native.run(Path(__file__), lambda: False)
                kvm.assert_called_once_with('kvm')
                view = qemu['VMPreview'].return_value.__enter__.return_value
                self.assertEqual(view.finish.call_args.args[0], not failure)
                with native.single.reservation('Allgemein', qemu['LOCK']):
                    pass

    def test_exec_failure_and_exit_before_com1_release_resources(self):
        for fault in ('missing_interpreter', 'exit0', 'exit1'):
            if fault == 'missing_interpreter':
                self.fixture('')
                self.fake.write_text(f'#!{self.base}/absent\n')
            else:
                self.fixture('sys.exit(' + fault[-1] + ')')
            lock = self.base/'cluster.lock'
            # Exercise the actual preview thread with a private, absent QMP socket.
            output = self.base/'monitor'
            view = native.single.qemu['VMPreview']('offline')
            monitor = Mock(return_value=view)
            with self.subTest(fault=fault), patch.object(native.images, 'OUT', self.base), \
                    patch.object(native, 'HV_BINARY', self.fake), \
                    patch.object(native, 'HV_SHA256', native.images.sha(self.fake.read_bytes())), \
                    patch('preview.ROOT', output), patch.object(view, 'finish', wraps=view.finish), \
                    patch.dict(native.single.qemu, LOCK=lock, VMPreview=monitor), \
                    patch.object(native.single, 'accelerator'), patch('builtins.print'), \
                    patch.object(native, 'environment', return_value=self.env.copy()):
                fds = set(os.listdir('/proc/self/fd'))
                error = {'missing_interpreter': FileNotFoundError, 'exit0': ValueError, 'exit1': RuntimeError}
                with self.assertRaises(error[fault]):
                    native.run(self.fake, lambda: False, cpu=True, diagnostic=native.images.PROBE_DRIVER)
                self.assertEqual(set(os.listdir('/proc/self/fd')), fds)
                monitor.assert_called_once()
                view.finish.assert_called_once()
                self.assertIs(view.finish.call_args.args[0], False)
                self.assertTrue(view.stop.is_set())
                self.assertFalse(view.worker.is_alive())
                self.assertFalse(view.sock.parent.exists())
                self.assertEqual(json.loads((output/(view.key+'.json')).read_text())['status'], 'failed')
                self.assertFalse(list(self.base.glob('cpu-*/com1.raw')))
                # A second shared reservation alone cannot detect a leaked LOCK_SH.
                with lock.open('r') as lab:
                    fcntl.flock(lab, fcntl.LOCK_EX | fcntl.LOCK_NB)
                with native.single.reservation('Allgemein', lock):
                    pass

    def test_abort_reaps_worker_and_leader(self):
        self.fixture("""
child = os.fork()
if child:
    with open(os.environ['COREVM_CVG1_LAB']+'/pids','w') as f:
        print(os.getpid(), child, file=f)
time.sleep(20)
""")
        script = """
import cvg1_native as n, ctypes, signal, sys
from pathlib import Path
from unittest.mock import Mock
assert ctypes.CDLL(None).prctl(36,1,0,0,0) == 0
stop = []
signal.signal(signal.SIGTERM, lambda *_: stop.append(1))
n.supervise(Path(sys.argv[1]), {'COREVM_CVG1_LAB': sys.argv[2]}, lambda: stop, Mock(), timeout=4)
"""
        proc = subprocess.Popen([sys.executable, '-B', '-c', script, self.fake, self.base],
                                cwd=Path(__file__).parent, stderr=subprocess.PIPE)
        with proc:
            for _ in range(150):
                if (self.base/'pids').exists() or proc.poll() is not None:
                    break
                time.sleep(.02)
            proc.send_signal(signal.SIGTERM)
            _, err = proc.communicate(timeout=6)
        self.assertIn(b'Aborted or timed out', err)
        for pid in (self.base/'pids').read_text().split():
            self.assertFalse(Path('/proc', pid).exists())

    def test_cpu_ignores_inherited_gpu_and_old_image(self):
        inherited = {native.PREFIX+k: 'stale' for k in ('ADAPTER', 'RENDERER', 'PERCENT',
                     'LIMIT_BYTES', 'POOL_BYTES', 'LAB', 'KERNEL', 'INITRD')}
        boot = self.base/native.images.REOPEN
        boot.mkdir()
        (boot/'cvg1-bzImage').write_bytes(b'kernel')
        (boot/'cvg1-initramfs.cpio').write_bytes(b'archive')
        hashes = dict(KERNEL=native.images.sha(b'kernel'), INITRD=native.images.sha(b'archive'))
        with patch.dict(os.environ, inherited), patch.object(native.images, 'OUT', self.base), \
                patch.object(native, 'DIGESTS', hashes):
            env = native.environment(True)
            self.assertEqual({k for k in env if k.startswith(native.PREFIX)},
                             {native.PREFIX+k for k in ('KERNEL', 'INITRD', 'BIOS_DIR', 'LINUXBOOT')})
            (boot/'cvg1-initramfs.cpio').write_bytes(b'old')
            with self.assertRaises(ValueError):
                native.environment(True)

    def test_first_status_reuses_only_the_bar_guest_without_gpu(self):
        boot = self.base/('cvg1-diagnostic-' + native.images.BAR_DRIVER)
        boot.mkdir()
        (boot/'cvg1-bzImage').write_bytes(b'kernel')
        archive = boot/'cvg1-initramfs.cpio'
        archive.write_bytes(b'bar')
        self.assertEqual(native.DIAGNOSTICS[native.FIRST_STATUS], native.DIAGNOSTICS[native.images.BAR_DRIVER])
        with patch.object(native.images, 'OUT', self.base), \
                patch.dict(os.environ, {native.PREFIX+'RENDERER': 'stale', native.PREFIX+'ADAPTER': 'stale'}), \
                patch.dict(native.DIGESTS, KERNEL=native.images.sha(b'kernel')), \
                patch.dict(native.DIAGNOSTICS, {native.FIRST_STATUS: native.images.sha(b'bar')}):
            env = native.environment(True, native.FIRST_STATUS)
            self.assertEqual(Path(env[native.PREFIX+'INITRD']), archive)
            self.assertNotIn(native.PREFIX+'RENDERER', env)
            self.assertNotIn(native.PREFIX+'ADAPTER', env)
            with self.assertRaises(ValueError):
                native.environment(False, native.FIRST_STATUS)
            archive.write_bytes(b'other')
            with self.assertRaises(ValueError):
                native.environment(True, native.FIRST_STATUS)

    def test_child_requires_own_archive_and_unique_guest_markers(self):
        self.check_archive(native.images.CHILD_DRIVER)

    def test_reservation_requires_own_archive_and_unique_guest_markers(self):
        self.check_archive(native.images.RESERVATION_DRIVER)

    def test_irq_requires_own_archive_and_guest_filter(self):
        self.check_archive(native.images.IRQ_DRIVER)

    def test_pid1_requires_new_archive_and_guest_codes(self):
        self.check_archive(native.images.PID1_DRIVER)

    def test_phase_requires_guest_filter(self):
        self.check_archive(native.images.PHASE_DRIVER)

    def test_iomem_requires_guest_filter_and_combined_producer(self):
        self.check_archive(native.images.IOMEM_DRIVER)

    def test_ahci_requires_corrected_guest_filter(self):
        self.check_archive(native.images.AHCI_DRIVER)
        # Both filters strip kernel priority. Only the reservation rule counts.
        sources = [Path(__file__).with_name(name).read_bytes() for name in
                   ('cvg1-pci.sh', 'cvg1-reservation.awk')]
        for marker in set(native.INITRD_MARKERS[native.images.AHCI_DRIVER]) - set(
                native.INITRD_MARKERS[native.images.RESERVATION_DRIVER]):
            self.assertEqual(sources[0].count(marker), 0)
            self.assertEqual(sources[1].count(marker), 1)

    def test_errno_requires_own_archive_and_unique_guest_markers(self):
        self.check_archive(native.images.ERRNO_DRIVER)

    def check_archive(self, variant):
        markers = native.INITRD_MARKERS[variant]
        boot = self.base/('cvg1-diagnostic-' + variant)
        boot.mkdir()
        (boot/'cvg1-bzImage').write_bytes(b'kernel')
        archive = boot/'cvg1-initramfs.cpio'
        valid = b'\n'.join(markers)
        archive.write_bytes(valid)
        with patch.object(native.images, 'OUT', self.base), \
                patch.dict(os.environ, {native.PREFIX+'RENDERER': 'stale', native.PREFIX+'ADAPTER': 'stale'}), \
                patch.dict(native.DIGESTS, KERNEL=native.images.sha(b'kernel')), \
                patch.dict(native.DIAGNOSTICS, {variant: native.images.sha(valid)}):
            env = native.environment(True, variant)
            self.assertEqual(Path(env[native.PREFIX+'INITRD']), archive)
            self.assertNotIn(native.PREFIX+'RENDERER', env)
            self.assertNotIn(native.PREFIX+'ADAPTER', env)
            with self.assertRaises(ValueError):
                native.environment(False, variant)
            archive.write_bytes(b'bar')
            with self.assertRaisesRegex(ValueError, 'boot artifact'):
                native.environment(True, variant)
            for marker in markers:
                for data in (valid.replace(marker, b''), valid + marker):
                    archive.write_bytes(data)
                    native.DIAGNOSTICS[variant] = native.images.sha(data)
                    with self.assertRaisesRegex(ValueError, 'diagnostic marker'):
                        native.environment(True, variant)

    def test_cpu_exact_filter_and_proof(self):
        out = OUT.replace(native.TEST, native.CPU)
        self.fixture(f"""
assert sys.argv[1:] == ['--exact', {native.CPU!r}, '--ignored', '--nocapture', '--test-threads=1']
print({out!r})
print({native.CPU_PROOF.decode()!r}, file=sys.stderr)
with open(os.environ['COREVM_CVG1_LAB']+'/com1.raw','x') as f:
    f.write({SERIAL!r})
""")
        native.supervise(self.fake, {'COREVM_CVG1_LAB': str(self.base)}, lambda: False, self.view, cpu=True)
        for stdout, stderr in ((out.encode(), b''), (OUT.encode(), native.CPU_PROOF),
                               (out.encode(), native.CPU_PROOF+b'\n'+RELEASE.encode()),
                               (out.encode(), native.CPU_PROOF+b'\n'+native.CPU_PROOF)):
            with self.assertRaises(ValueError):
                native.verify(stdout, stderr, {}, cpu=True)

    def test_gsi16_cpu_success_publishes_to_private_monitor(self):
        variant = native.images.PID1_DRIVER
        boot = self.base/('cvg1-diagnostic-' + variant)
        boot.mkdir()
        archive = b'\n'.join(native.INITRD_MARKERS[variant])
        (boot/'cvg1-bzImage').write_bytes(b'kernel')
        (boot/'cvg1-initramfs.cpio').write_bytes(archive)
        pci = (FirstStatus.sample('prepare') + FirstStatus.sample('attached') +
               FirstStatus.sample('serial', ' ahci_command=0107 ahci_bar5=febfc000 '
                                  'ahci_overlap=none first_status=01', status='0f')
               .replace(b'bar=feb00000', b'bar=febf8000').replace(b'controlq=false', b'controlq=true'))
        self.fixture(f"""
# {b' '.join(native.AHCI_BINARY_MARKERS).decode()}
from pathlib import Path
assert sys.argv[1:] == ['--exact', {native.CPU!r}, '--ignored', '--nocapture', '--test-threads=1']
assert 'COREVM_CVG1_RENDERER' not in os.environ and 'COREVM_CVG1_ADAPTER' not in os.environ
assert Path(os.environ['COREVM_CVG1_INITRD']) == Path({str(boot)!r})/'cvg1-initramfs.cpio'
root = Path(os.environ['COREVM_CVG1_LAB'])
(root/'pci.log').write_bytes({pci!r})
(root/'com1.raw').write_text({SERIAL!r})
print({OUT.replace(native.TEST, native.CPU)!r})
print({native.CPU_PROOF.decode()!r}, file=sys.stderr)
""")
        monitor = self.base/'monitor'
        lock = self.base/'cluster.lock'
        with patch.object(native, 'GSI16_BINARY', self.fake), \
                patch.object(native, 'GSI16_SHA256', native.images.sha(self.fake.read_bytes())), \
                patch.object(native.images, 'OUT', self.base), patch('preview.ROOT', monitor), \
                patch.dict(native.DIGESTS, KERNEL=native.images.sha(b'kernel')), \
                patch.dict(native.DIAGNOSTICS, {variant: native.images.sha(archive)}), \
                patch.dict(native.single.qemu, LOCK=lock), patch.object(native.single, 'accelerator') as kvm, \
                patch.dict(os.environ, COREVM_CVG1_RENDERER='stale', COREVM_CVG1_ADAPTER='stale'), \
                patch('builtins.print') as output:
            native.run(self.fake, lambda: False, cpu=True, diagnostic=variant)
        kvm.assert_called_once_with('kvm')
        record, = monitor.glob('*.json')
        card = json.loads(record.read_text())
        self.assertEqual(card['status'], 'passed')
        self.assertIn('CPU-Transport', card['name'])
        self.assertEqual(card['step'], 'Nur CPU-Gasttransport · Challenge, zwei Frames und EOF · '
                         'PCI_FIRST_STATUS_CHANGED · PCI_AHCI_OVERLAP_NONE')
        output.assert_any_call('KVM CVG1 CPU transport only, 1 guest, challenge, 2 frames, EOF.')
        self.assertNotIn('Worker', record.read_text())
        self.assertNotIn('slot=', record.read_text())
        with lock.open('r') as lab:
            fcntl.flock(lab, fcntl.LOCK_EX | fcntl.LOCK_NB)

    def test_cpu_monitor_has_no_worker_claim(self):
        with patch.object(native.images, 'OUT', self.base), \
                patch.dict(native.single.qemu, LOCK=self.base/'cluster.lock', VMPreview=MagicMock()) as qemu, \
                patch.object(native.single, 'accelerator'), patch.object(native, 'environment', return_value={}), \
                patch('builtins.print') as output, patch.object(native, 'supervise') as check:
            native.run(Path(__file__), lambda: False, cpu=True)
            self.assertTrue(check.call_args.kwargs['cpu'])
            self.assertFalse(list(self.base.glob('cpu-*/hardware.json')))
            self.assertNotIn('CVG1 hardware', str(output.call_args_list))
            view = qemu['VMPreview'].return_value.__enter__.return_value
            self.assertIn('CPU-Gasttransport', view.finish.call_args.args[1])
            self.assertIn(native.PCI_MISSING, view.finish.call_args.args[1])
            self.assertNotIn('Worker', view.finish.call_args.args[1])
            self.assertIn('CPU transport only', output.call_args.args[0])

    def test_cpu_monitor_rejects_late_failure(self):
        for fault in ('missing_pass', 'timeout', 'abort', 'driver'):
            with self.subTest(fault=fault), patch.object(native.images, 'OUT', self.base), \
                    patch.dict(native.single.qemu, LOCK=self.base/'cluster.lock', VMPreview=MagicMock()) as qemu, \
                    patch.object(native.single, 'accelerator'), patch.object(native, 'environment', return_value={}), \
                    patch('builtins.print') as output:
                serial = SERIAL.split('CVG1 PASS')[0] if fault != 'driver' else 'CVG1 FAIL virtio_driver_probe_status\n'
                self.fixture(f"""
with open(os.environ['COREVM_CVG1_LAB']+'/com1.raw','x') as f:
    f.write({serial!r})
if {fault == 'driver'}:
    with open(os.environ['COREVM_CVG1_LAB']+'/pci.log','xb') as f:
        f.write({FirstStatus.sample('prepare') + FirstStatus.sample('attached') + FirstStatus.sample('serial', ' first_status=01')!r})
print({OUT.replace(native.TEST, native.CPU)!r})
print({native.CPU_PROOF.decode()!r}, file=sys.stderr)
time.sleep({10 if fault in ('timeout', 'abort') else 0})
""")
                previous = set(self.base.glob('cpu-*/com1.raw'))
                def stop():
                    return fault == 'abort' and bool(set(self.base.glob('cpu-*/com1.raw')) - previous)
                with patch.object(native, 'supervise', wraps=partial(
                        native.supervise, timeout=.5)), self.assertRaises((ValueError, RuntimeError)):
                    native.run(self.fake, stop, cpu=True)
                view = qemu['VMPreview'].return_value.__enter__.return_value
                view.finish.assert_called_once()
                self.assertIs(view.finish.call_args.args[0], False)
                if fault == 'driver':
                    self.assertIn('virtio_driver_probe_status', view.finish.call_args.args[1])
                    self.assertIn('PCI_FIRST_STATUS_CHANGED', view.finish.call_args.args[1])
                    output.assert_any_call('PCI_FIRST_STATUS_CHANGED', flush=True)
                    output.assert_any_call(native.AHCI_UNKNOWN, flush=True)
                    self.assertNotIn('slot=', str(output.call_args_list))
                self.assertNotIn('CPU transport only', str(output.call_args_list))


class DiagnosticBinary(unittest.TestCase):
    def setUp(self):
        self.base = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.path = self.base/'hv-8b140a30'
        self.data = b'fixture executable'
        self.path.write_bytes(self.data)
        self.path.chmod(0o700)
        self.enterContext(patch.object(native, 'HV_BINARY', self.path))
        self.enterContext(patch.object(native, 'HV_SHA256', native.images.sha(self.data)))
        self.enterContext(patch.dict(native.single.qemu, LOCK=self.base/'cluster.lock', VMPreview=MagicMock()))
        self.kvm = self.enterContext(patch.object(native.single, 'accelerator'))
        self.spawn = self.enterContext(patch.object(subprocess, 'Popen'))

    def rejected(self, path):
        with self.assertRaises(native.BinaryMismatch):
            native.run(path, lambda: False, cpu=True, diagnostic=native.images.PROBE_DRIVER)
        self.kvm.assert_not_called()
        native.single.qemu['VMPreview'].assert_not_called()
        self.spawn.assert_not_called()
        with native.single.reservation('Allgemein', native.single.qemu['LOCK']):
            pass

    def test_missing_renamed_symlink_and_changed_digest(self):
        other = self.path.rename(self.base/'renamed')
        self.rejected(self.path)
        self.rejected(other)
        self.path.symlink_to(other)
        self.rejected(self.path)
        self.path.unlink()
        other.rename(self.path)
        self.path.write_bytes(b'changed executable')
        self.rejected(self.path)

    def test_replace_or_mutate_after_hash_fails_before_spawn(self):
        for action in ('replace', 'modify', 'remove'):
            with self.subTest(action=action):
                self.path.write_bytes(self.data)
                self.path.chmod(0o700)
                with native.checked_binary(self.path, native.images.PROBE_DRIVER) as binary:
                    if action == 'replace':
                        self.path.rename(self.base/'old')
                        self.path.write_bytes(self.data)
                        self.path.chmod(0o700)
                    elif action == 'modify':
                        self.path.write_bytes(b'changed')
                    else:
                        self.path.unlink()
                    with self.assertRaises(native.BinaryMismatch):
                        native.supervise(binary, {native.PREFIX+'LAB': str(self.base)},
                                         lambda: False, Mock(), cpu=True)
                    self.spawn.assert_not_called()
                with self.assertRaises(OSError):
                    os.fstat(binary[0])

    def test_launch_uses_validated_descriptor(self):
        def inspect(args, **kwargs):
            self.assertEqual(kwargs['pass_fds'], (binary[0],))
            self.assertEqual(args[0], f'/proc/self/fd/{binary[0]}')
            self.path.rename(self.base/'old')
            self.path.write_bytes(b'replacement')
            self.assertEqual(Path(args[0]).read_bytes(), self.data)
            raise InterruptedError
        self.spawn.side_effect = inspect
        with native.checked_binary(self.path, native.images.PROBE_DRIVER) as binary:
            with self.assertRaises(InterruptedError):
                native.supervise(binary, {native.PREFIX+'LAB': str(self.base)}, lambda: False, Mock(), cpu=True)
        self.spawn.assert_called_once()

    def test_reservation_missing_binary_marker_fails_before_kvm(self):
        self.check_binary_markers(native.images.RESERVATION_DRIVER, 'RESERVATION')

    def test_pid1_missing_binary_marker_fails_before_kvm(self):
        self.check_binary_markers(native.images.PID1_DRIVER, 'PID1')

    def test_phase_missing_binary_marker_fails_before_kvm(self):
        self.check_binary_markers(native.images.PHASE_DRIVER, 'AHCI')

    def test_iomem_missing_binary_marker_fails_before_kvm(self):
        self.check_binary_markers(native.images.IOMEM_DRIVER, 'AHCI')

    def test_ahci_missing_binary_marker_fails_before_kvm(self):
        self.check_binary_markers(native.images.AHCI_DRIVER, 'AHCI')

    def test_errno_missing_binary_marker_fails_before_kvm(self):
        self.check_binary_markers(native.images.ERRNO_DRIVER)

    def test_child_missing_binary_marker_fails_before_kvm(self):
        self.check_binary_markers(native.images.CHILD_DRIVER)

    def check_binary_markers(self, variant, name='STATUS'):
        binary = self.base/'hv-verified'
        markers = native.AHCI_BINARY_MARKERS if name in ('AHCI', 'PID1', 'GSI16') else native.CHILD_BINARY_MARKERS
        for missing in markers:
            data = b'\0'.join(m for m in markers if m != missing)
            binary.write_bytes(data)
            binary.chmod(0o700)
            with patch.object(native, name+'_BINARY', binary), \
                    patch.object(native, name+'_SHA256', native.images.sha(data)), \
                    self.assertRaisesRegex(native.BinaryMismatch, 'missing CPU diagnostic marker'):
                native.run(binary, lambda: False, cpu=True, diagnostic=variant)
        self.kvm.assert_not_called()
        self.spawn.assert_not_called()

    def test_gsi16_only_for_pid1_phase(self):
        path = self.base/'qa-0052'/'hv-verified'
        path.parent.mkdir()
        data = b'GSI16' + b'\0'.join(native.AHCI_BINARY_MARKERS)
        path.write_bytes(data)
        path.chmod(0o700)
        with patch.object(native, 'GSI16_BINARY', path), patch.object(native, 'GSI16_SHA256', native.images.sha(data)):
            for variant in (None, *native.DIAGNOSTICS):
                if variant == native.images.PID1_DRIVER:
                    with native.checked_binary(path, variant) as binary:
                        self.assertTrue(Path(native.launch_target(binary)[0]).samefile(path))
                        (self.base/'pci.log').write_bytes(b''.join(
                            FirstStatus.sample(stage) for stage in ('prepare', 'attached', 'serial')))
                        self.assertEqual(native.cpu_status(self.base, binary), 'PCI_FIRST_STATUS_UNCHANGED_ZERO')
                else:
                    with self.assertRaises(native.BinaryMismatch), native.checked_binary(path, variant):
                        self.fail('unexpected GSI16 pairing')
            path.write_bytes(data + b'changed')
            with self.assertRaisesRegex(native.BinaryMismatch, 'SHA-256'), native.checked_binary(path, native.images.PID1_DRIVER):
                self.fail('accepted modified GSI16 binary')
        self.spawn.assert_not_called()

    def test_gsi16_requires_all_markers(self):
        self.check_binary_markers(native.images.PID1_DRIVER, 'GSI16')

    def test_separate_pci_and_bar_pins(self):
        pins = {}
        for name, variant, filename in [('PCI', 'fXwOR6Ga-pci', 'hv-6c7dc7ac'),
                                        ('BAR', 'fXwOR6Ga-bar', 'hv-topology'),
                                        ('STATUS', 'fXwOR6Ga-bar-first-status', 'qa-2358/hv-verified'),
                                        ('RESERVATION', 'fXwOR6Ga-reservation', 'qa-0014/hv-verified'),
                                        ('AHCI', 'fXwOR6Ga-ahci', 'qa-0026/hv-verified'),
                                        ('PID1', 'QZTcii10-phase', 'qa-0043/hv-verified')]:
            path = self.base/filename
            path.parent.mkdir(exist_ok=True)
            data = name.encode()
            if name in ('AHCI', 'PID1'):
                data += b'\0'.join(native.AHCI_BINARY_MARKERS)
            elif name in ('STATUS', 'RESERVATION'):
                data += b'\0'.join(native.CHILD_BINARY_MARKERS)
            path.write_bytes(data)
            path.chmod(0o700)
            self.enterContext(patch.object(native, name+'_BINARY', path))
            self.enterContext(patch.object(native, name+'_SHA256', native.images.sha(path.read_bytes())))
            pins[variant] = path
        pins['QZTcii10-irq'] = pins['QZTcii10-phase']
        pins['fXwOR6Ga-phase'] = pins['fXwOR6Ga-iomem'] = pins['fXwOR6Ga-ahci']
        pins['fXwOR6Ga-errno'] = pins['fXwOR6Ga-child'] = pins['fXwOR6Ga-bar-first-status']
        self.assertTrue(pins.keys() <= native.DIAGNOSTICS.keys())
        for variant in native.DIAGNOSTICS:
            expected = pins.get(variant, self.path)
            with native.checked_binary(expected, variant) as binary:
                self.assertTrue(Path(native.launch_target(binary)[0]).samefile(expected))
            for wrong in {self.path, *pins.values()} - {expected}:
                with self.assertRaises(native.BinaryMismatch), native.checked_binary(wrong, variant):
                    self.fail('accepted mismatched build')
        for variant, path in pins.items():
            with self.assertRaises(native.BinaryMismatch), native.checked_binary(path, None):
                self.fail('accepted without diagnostic')
            path.write_bytes(self.data)
            with self.assertRaises(native.BinaryMismatch), native.checked_binary(path, variant):
                self.fail('accepted old contents')
        self.spawn.assert_not_called()
