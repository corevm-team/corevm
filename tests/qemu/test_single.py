"""One-guest reservations, payload boundaries and guest result propagation."""
import fcntl
import re
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

import single


class SingleGuest(unittest.TestCase):
    def test_owner_limit_and_cluster_exclusion(self):
        with tempfile.TemporaryDirectory() as tmp:
            lock = Path(tmp) / 'cluster.lock'
            with single.reservation('High Availability', lock):
                with self.assertRaises(SystemExit), single.reservation('high-availability', lock):
                    self.fail('Duplicate guest')
                with single.reservation('Portal', lock), lock.open('a') as cluster:
                    with self.assertRaises(BlockingIOError):
                        fcntl.flock(cluster, fcntl.LOCK_EX | fcntl.LOCK_NB)
            with lock.open('a') as cluster:
                fcntl.flock(cluster, fcntl.LOCK_EX | fcntl.LOCK_NB)
                with self.assertRaises(SystemExit), single.reservation('Portal', lock):
                    self.fail('Cluster already running')

    def test_slot_released_on_abort(self):
        with tempfile.TemporaryDirectory() as tmp:
            lock = Path(tmp) / 'cluster.lock'
            with self.assertRaises(SystemExit), single.reservation('GPU', lock):
                single.interrupt(15, None)
            with single.reservation('GPU', lock):
                self.assertTrue(lock.exists())
            with self.assertRaises(ValueError), single.reservation('../other', lock):
                self.fail('Unexpected owner name')

    def test_payload_contains_only_the_selected_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            script, data, archive = root / 'script', root / 'test', root / 'out.tar'
            script.write_text('exit 0')
            data.write_text('guest data')
            link = root / 'link'
            link.symlink_to(data)
            single.pack(archive, script, [data])
            with tarfile.open(archive) as tar:
                self.assertEqual(tar.getnames(), ['run.sh', 'test'])
                self.assertEqual(tar.extractfile('test').read(), b'guest data')
            for invalid in [[link], [root], [data, data]]:
                with self.assertRaises(ValueError):
                    single.pack(archive, script, invalid)

    def test_no_silent_fallback_for_hardware_tests(self):
        with patch('builtins.open', side_effect=PermissionError):
            self.assertEqual(single.accelerator('auto'), 'tcg')
            with self.assertRaises(SystemExit):
                single.accelerator('kvm')

    def test_guest_exit_status_survives_embedded_log_markers(self):
        console = Mock()
        for status in (0, 7, 124):
            def output(sock, pattern, timeout):
                self.assertIn(b'timeout -k 5 30 bash', sock.sendall.call_args.args[0])
                return re.search(pattern, f'LAB-END-0\nabc={status};'.encode())
            with patch.dict(single.qemu, expect=output), patch('builtins.print'), \
                    patch.object(single.secrets, 'token_hex', return_value='abc'):
                self.assertEqual(single.run_guest(console, 30), status)
