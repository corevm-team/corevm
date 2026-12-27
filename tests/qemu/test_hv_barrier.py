"""Offline contracts. Never launch bwrap, vmm-san or a test executable."""
from contextlib import nullcontext
import io
from pathlib import Path
import signal
import struct
import subprocess
import tempfile
import unittest
from unittest.mock import MagicMock, Mock, patch

import hv_barrier as hv
import single


class Barrier(unittest.TestCase):
    def setUp(self):
        self.popen = self.enterContext(patch.object(subprocess, 'Popen'))
        self.test = self.enterContext(patch.object(subprocess, 'run'))
        self.socket = self.enterContext(patch.object(hv.socket, 'socket'))
        self.enterContext(patch.object(hv.os, 'readlink', side_effect=lambda path: str(path)))
        self.reserve = self.enterContext(patch.object(single, 'reservation', return_value=nullcontext()))
        self.kvm = self.enterContext(patch.object(single, 'accelerator', return_value='kvm'))
        self.preview = self.enterContext(patch.dict(single.qemu, VMPreview=MagicMock()))

    def test_binary_preflight_and_normal_run_reject_before_setup(self):
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp)/'fixture'
            binary.touch(mode=0o700)
            args = ['hv_barrier.py', '--test-binary', str(binary), '--sha256']
            cases = [(b'old', 'BINARY_BARRIER_TEST_MISSING'),
                     (b'#!/bin/sh\n# '+b' '.join(hv.MARKERS), 'BINARY_NOT_X86_64_ELF'),
                     (b'VMM_SAN_SOCK_DIR hv-barrier-', 'BINARY_BARRIER_TEST_MISSING')]
            for marker, code in hv.MARKERS.items():
                cases.append((b' '.join(m for m in hv.MARKERS if m != marker), code))
            for data, code in cases:
                binary.write_bytes(data)
                digest = hv.hashlib.sha256(data).hexdigest()
                for mode in (['--check-binary'], ['--san', '/fixture/san']):
                    with patch('sys.argv', args+[digest]+mode), self.assertRaisesRegex(SystemExit, code):
                        hv.cli()
            with self.assertRaisesRegex(RuntimeError, 'BINARY_MISMATCH'):
                hv.run(Path('san'), binary, '0'*64)
            with self.assertRaisesRegex(RuntimeError, 'BINARY_UNAVAILABLE'):
                hv.check_binary(Path(tmp)/'missing', '0'*64)
        self.reserve.assert_not_called()
        self.kvm.assert_not_called()
        self.popen.assert_not_called()
        self.test.assert_not_called()
        self.socket.assert_not_called()

    def test_marker_across_block_boundary_only_reports_preflight(self):
        with tempfile.TemporaryDirectory() as tmp, patch('builtins.print') as output:
            binary = Path(tmp)/'fixture'
            header = bytearray(64)
            header[:7] = b'\x7fELF\x02\x01\x01'
            struct.pack_into('<HHIQ', header, 16, 3, 62, 1, 4096)
            data = bytes(header).ljust(1024*1024-7, b'x') + b' '.join(hv.MARKERS)
            binary.touch(mode=0o700)
            binary.write_bytes(data)
            args = ['hv_barrier.py', '--check-binary', '--test-binary', str(binary),
                    '--sha256', hv.hashlib.sha256(data).hexdigest()]
            with patch('sys.argv', args):
                hv.cli()
            output.assert_called_once_with('BINARY_BARRIER_MARKERS_PRESENT')
            with patch('sys.argv', args+['--san', 'other']), patch('sys.stderr', io.StringIO()), self.assertRaises(SystemExit):
                hv.cli()
        self.reserve.assert_not_called()
        self.kvm.assert_not_called()
        self.popen.assert_not_called()
        self.test.assert_not_called()

    def test_recheck_bound_binary_before_temporary_data(self):
        with patch.object(hv, 'check_isolation'), patch.object(hv.tempfile, 'TemporaryDirectory') as tmp, \
                patch.object(hv, 'check_binary', side_effect=RuntimeError('BINARY_MISMATCH')) as check:
            with self.assertRaisesRegex(RuntimeError, 'BINARY_MISMATCH'):
                hv.worker([], 'a'*64)
            check.assert_called_once_with(Path('/test'), 'a'*64)
            tmp.assert_not_called()
        self.popen.assert_not_called()
        self.test.assert_not_called()

    def test_isolation_and_no_host_mounts(self):
        cmd = hv.isolation_command(Path('/fixture/san'), Path('/fixture/test'), 'a'*64)
        self.assertEqual(cmd[cmd.index('/barrier.py', cmd.index('-IB')) + 1], 'a'*64)
        self.assertIn('--unshare-all', cmd)
        self.assertIn('--clearenv', cmd)
        self.assertIn('--die-with-parent', cmd)
        self.assertNotIn('--bind', cmd)
        self.assertNotIn('--share-net', cmd)
        self.assertEqual([cmd[i+1] for i, v in enumerate(cmd) if v == '--dev-bind'], ['/dev/kvm'])
        self.assertNotIn('/run', cmd)
        self.assertNotIn('/vmm', cmd)
        self.assertNotIn('/sys', cmd)
        self.assertEqual(cmd[cmd.index('--tmpfs')+1], '/tmp')

    def test_wrong_namespace_never_starts_service(self):
        with self.assertRaises(RuntimeError):
            hv.worker(['/proc/self/ns/'+key for key in hv.NS], 'a'*64)
        self.popen.assert_not_called()
        self.test.assert_not_called()

    def test_busy_or_unavailable_kvm_before_spawn(self):
        self.enterContext(patch.object(hv, 'check_binary'))
        self.reserve.side_effect = SystemExit('busy')
        with self.assertRaises(SystemExit):
            hv.run(Path('missing'), Path('missing'), 'a'*64)
        self.reserve.assert_called_once_with('Allgemein', single.qemu['LOCK'])
        self.reserve.side_effect = None
        self.kvm.side_effect = SystemExit('missing KVM')
        with self.assertRaises(SystemExit):
            hv.run(Path('missing'), Path('missing'), 'a'*64)
        self.kvm.assert_called_once_with('kvm')
        self.popen.assert_not_called()

    def test_exact_native_result(self):
        output = f'test {hv.TEST} ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured'
        hv.check_result(output)
        for bad in (output.replace('1 passed', '0 passed'), output.replace('1 passed', '2 passed'),
                    output.replace(hv.TEST, 'another'), output.replace('0 ignored', '1 ignored'), output*2):
            with self.assertRaises(RuntimeError):
                hv.check_result(bad)

    def test_real_protocol_order_and_zeroes(self):
        volume = 'hv-barrier-1234'
        fid = hv.hashlib.sha256((volume+'/barrier.raw').encode()).digest()[:8]
        number = int.from_bytes(fid, 'little') & (2**63-1)
        conn = self.socket.return_value.__enter__.return_value
        conn.getsockopt.return_value = struct.pack('3i', 111, 1, 1)
        def response(data):
            return struct.pack('<IIII', 0x53414E52, 0, len(data), 0) + data
        answers = [struct.pack('<Q', number), bytes(8), b'', b'', struct.pack('<Q', 8192), bytes(8192), b'']
        conn.makefile.return_value.__enter__.return_value = io.BytesIO(b''.join(map(response, answers)))
        hv.initialize(Path('/tmp/test.sock'), 111, volume)
        packets = [c.args[0] for c in conn.sendall.call_args_list]
        self.assertEqual([struct.unpack('<IIQQII', p[:32])[1] for p in packets], [0, 5, 2, 3, 5, 1, 4])
        self.assertEqual(packets[0][32:], b'barrier.raw')
        self.assertEqual(packets[2][32:], bytes(8192))

    def test_wrong_daemon_never_opens_disk(self):
        conn = self.socket.return_value.__enter__.return_value
        conn.getsockopt.return_value = struct.pack('3i', 222, 1, 1)
        with self.assertRaises(RuntimeError):
            hv.initialize(Path('/tmp/test.sock'), 111, 'hv-barrier-1234')
        conn.sendall.assert_not_called()

    def test_existing_volume_rejected(self):
        daemon = Mock()
        daemon.poll.return_value = None
        status = dict(running=True, volumes=[], peer_count=0, claimed_disks=0, quorum_status='solo')
        with patch.object(hv, 'api', side_effect=[status, dict(synced=True, already_exists=True)]) as api:
            with self.assertRaises(RuntimeError):
                hv.provision('fake', 'hv-barrier-1234', Path('/tmp/test'), daemon)
            self.assertEqual(api.call_count, 2)
        self.test.assert_not_called()

    def test_worker_uses_same_new_socket_dir_and_reaps_daemon_on_failure(self):
        self.enterContext(patch.object(hv, 'check_binary'))
        daemon = self.popen.return_value
        daemon.poll.return_value = None
        daemon.wait.return_value = 0
        self.test.side_effect = subprocess.TimeoutExpired('fixture', 1)
        with patch.object(hv, 'check_isolation'), patch.object(hv, 'provision'), patch.object(hv, 'initialize'):
            with self.assertRaises(subprocess.TimeoutExpired):
                hv.worker([], 'a'*64)
        env = self.test.call_args.kwargs['env']
        self.assertEqual(env, self.popen.call_args.kwargs['env'])
        self.assertRegex(env['COREVM_HV_LAB_VOLUME'], '^hv-barrier-[0-9a-f]{24}$')
        path = Path(env['VMM_SAN_SOCK_DIR'])
        self.assertTrue(path.is_absolute() and path.is_relative_to('/tmp'))
        self.assertFalse(path.exists())
        self.assertIn('--exact', self.test.call_args.args[0])
        self.assertIn(hv.TEST, self.test.call_args.args[0])
        daemon.send_signal.assert_called_once_with(signal.SIGINT)
        daemon.wait.assert_called_once()

    def test_isolation_failure_does_not_retry_directly(self):
        self.enterContext(patch.object(hv, 'check_binary'))
        with patch.object(Path, 'is_file', return_value=True), patch.object(Path, 'is_symlink', return_value=False), \
                patch.object(hv.os, 'access', return_value=True):
            proc = self.popen.return_value
            proc.communicate.return_value = (b'', None)
            proc.returncode = 1
            with self.assertRaises(RuntimeError):
                hv.run(Path('/mock/san'), Path('/mock/test'), 'a'*64)
            self.popen.assert_called_once()
            self.assertEqual(self.popen.call_args.args[0][0], '/usr/bin/bwrap')
            self.test.assert_not_called()

    def test_namespace_timeout_reaps_only_new_session(self):
        self.enterContext(patch.object(hv, 'check_binary'))
        with patch.object(Path, 'is_file', return_value=True), patch.object(Path, 'is_symlink', return_value=False), \
                patch.object(hv.os, 'access', return_value=True), patch.object(hv.os, 'killpg') as stop:
            proc = self.popen.return_value
            proc.pid = 123
            proc.poll.return_value = None
            proc.communicate.side_effect = subprocess.TimeoutExpired('fixture', 1)
            with self.assertRaises(subprocess.TimeoutExpired):
                hv.run(Path('/mock/san'), Path('/mock/test'), 'a'*64)
            self.assertTrue(self.popen.call_args.kwargs['start_new_session'])
            stop.assert_called_once_with(123, signal.SIGKILL)
            proc.wait.assert_called_once()
