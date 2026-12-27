"""Offline checks of pair-only guest shell fragments in a private fixture."""
from pathlib import Path
import os
import stat
import subprocess
import tempfile
from unittest import TestCase
from unittest.mock import Mock
from uuid import uuid4

import coresan as san
import coresan_pair as pair


class PairSocket(TestCase):
    def setUp(self):
        tmp = self.enterContext(tempfile.TemporaryDirectory(dir=Path(__file__).parent))
        self.root = Path(tmp).resolve()
        (self.root/'run').mkdir()
        self.directory = self.root/'run/vmm-san'
        self.volume = str(uuid4())
        self.path = self.directory/(self.volume + '.sock')

    def shell(self, command):
        # Translate the guest path before executing any filesystem operation.
        script = command.replace('/run', 'run')
        self.assertNotIn('/run', script)
        self.assertNotIn('/lab/', script)
        self.assertNotIn('/dev/', script)
        proc = subprocess.run(['bash', '-c', script], cwd=self.root, timeout=7, capture_output=True)
        if proc.returncode:
            raise RuntimeError('Fixture rejected')
        return proc.stdout

    def guest(self, index=1, paired=True):
        guest = san.Guest(index, Mock(), None, Mock(return_value='/var/tmp/coresan.abcdefgh'))
        guest.api = Mock(return_value=dict(node_id=str(uuid4()), hostname=guest.name, running=True))
        guest.run = Mock()
        guest.start('fixture', Mock(), pair=paired)
        guest.restart()
        commands = [c.args[0] for c in guest.run.call_args_list]
        launches = [c for c in commands if 'export VMM_SAN_SOCK_DIR=' in c]
        self.assertEqual(len(launches), 2)
        if not paired:
            self.assertFalse(any('/run/vmm-san' in c for c in commands))
            for launch in launches:
                self.assertTrue(launch.startswith('export VMM_SAN_SOCK_DIR="$PWD/sock"; '))
            return
        create, = [c for c in commands if 'mkdir -m 700' in c]
        self.shell(create)
        self.prefixes = []
        for launch in launches:
            prefix, sep, _ = launch.partition('( /lab/')
            self.prefixes.append(prefix)
            self.assertTrue(sep)
            self.assertIn('export VMM_SAN_SOCK_DIR=/run/vmm-san;', prefix)
            self.assertEqual(self.shell(prefix + 'echo "$VMM_SAN_SOCK_DIR"'), b'run/vmm-san\n')
        guest.run = self.shell
        return guest

    def socket_entry(self, path):
        # Only the filesystem type is under test. No listener or UDS connection.
        os.mknod(path, stat.S_IFSOCK | 0o600)
        self.assertTrue(path.is_socket())

    def test_socket_entry_before_and_after_restart(self):
        guest = self.guest()
        self.assertEqual(self.directory.stat().st_mode & 0o777, 0o700)
        self.assertFalse(self.directory.is_symlink())
        self.socket_entry(self.path)
        pair.wait_pair_socket(guest, self.volume)
        self.path.unlink()
        self.socket_entry(self.path)
        pair.wait_pair_socket(guest, self.volume)

    def test_refuse_existing_directory_and_dangling_link(self):
        self.directory.mkdir()
        with self.assertRaises(RuntimeError):
            self.guest()
        self.directory.rmdir()
        self.directory.symlink_to('absent')
        with self.assertRaises(RuntimeError):
            self.guest()
        self.assertTrue(self.directory.is_symlink())

    def test_refuse_redirected_directory_even_with_socket(self):
        guest = self.guest(0)
        self.socket_entry(self.path)
        self.directory.rename(self.root/'run/other')
        self.directory.symlink_to('other')
        for prefix in self.prefixes:
            with self.assertRaises(RuntimeError):
                self.shell(prefix + 'true')
        with self.assertRaises(RuntimeError):
            pair.wait_pair_socket(guest, self.volume)

    def test_refuse_file_dangling_link_and_link_to_socket(self):
        guest = self.guest()
        self.path.touch()
        with self.assertRaises(RuntimeError):
            pair.wait_pair_socket(guest, self.volume)
        self.path.unlink()
        self.path.symlink_to('other.sock')
        with self.assertRaises(RuntimeError):
            pair.wait_pair_socket(guest, self.volume)
        self.socket_entry(self.directory/'other.sock')
        with self.assertRaises(RuntimeError):
            pair.wait_pair_socket(guest, self.volume)

    def test_non_pair_keeps_private_socket_directory(self):
        self.guest(paired=False)
