"""Offline-only checks of the optional target agent boundary."""
from contextlib import ExitStack
from pathlib import Path
import hashlib
import re
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import Mock, patch

import coresan
import coresan_agent as agent
import lab


SUCCESS = ('\nrunning 1 test\ntest agent::open_guest::guest_coresan_verify ... \n'
           'AGENT_VERIFY_OK slots=1\nok\n\ntest result: ok. 1 passed; 0 failed; '
           '0 ignored; 0 measured; 8 filtered out; finished in 0.02s\n\n')


class TargetAgent(unittest.TestCase):
    def test_requires_restart_and_service_before_reservation(self):
        for options in (['--coresan', 'san'], ['--coresan', 'san', '--generations'], ['--iso', 'iso']):
            args = ['lab', *options, '--coresan-agent', 'agent']
            with patch('sys.argv', args), patch('sys.stderr'), patch.dict(lab.qemu, cluster_lock=Mock()), \
                    self.assertRaises(SystemExit) as exc:
                lab.main()
            self.assertEqual(exc.exception.code, 2)

    def test_only_optional_target_enables_loopback_binding(self):
        for index, enabled, expected in ((0, True, '10.77.0.11'), (1, False, '10.77.0.12'), (1, True, '0.0.0.0')):
            guest = coresan.Guest(index, Mock(), Mock(), Mock(return_value='/var/tmp/coresan.abcdefgh'))
            guest.launch = Mock()
            guest.run = Mock()
            with patch.object(agent, 'check_binaries') as check, ExitStack() as cleanup:
                guest.start('secret', cleanup, ('a'*64, 'b'*64) if enabled else None)
                self.assertEqual(check.called, enabled)
                commands = [c.args[0] for c in guest.run.call_args_list]
                self.assertIn(f'bind="{expected}"', commands[-1])
                self.assertEqual(any('ip link set lo up' in c for c in commands), expected == '0.0.0.0')

    def test_hash_exact_archive_and_reject_wrong_input(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            service, binary = root/'service', root/'agent'
            for path in (service, binary):
                path.write_bytes(path.name.encode())
                path.chmod(0o700)
            with self.assertRaises(RuntimeError):
                coresan.pack(root, service, service)
            with self.assertRaises(RuntimeError):
                coresan.pack(root, service, root)
            archive = root/'tools.tar'
            with tarfile.open(archive, 'w') as tar:
                tar.add(service, 'vmm-san')
                tar.add(binary, 'agent-tests')
            binary.write_bytes(b'changed')
            self.assertEqual(agent.payload_hashes(archive),
                             tuple(hashlib.sha256(v).hexdigest() for v in (b'service', b'agent')))

    def test_serial_filter_only_emits_exact_proof(self):
        good = SUCCESS
        with tempfile.TemporaryDirectory() as tmp:
            for output in (good, good*2, good.replace('slots=1', 'slots=2'), good.replace('1 passed', '0 passed'),
                           good.replace('slots=1', 'slots=1 '), good.replace('verify', 'other'),
                           good.replace('AGENT_VERIFY_OK', 'secret AGENT_VERIFY_OK'), good+'private-data'):
                (Path(tmp)/'agent.out').write_text(output)
                result = subprocess.run(['bash', '-ec', agent.CHECK], cwd=tmp, capture_output=True)
                self.assertEqual(result.returncode == 0, output == good)
                self.assertEqual(result.stdout, b'AGENT_VERIFY_OK slots=1\n' if output == good else b'')
                self.assertFalse(result.stderr)

    def test_serial_agent_command_requires_marker_and_zero_exit(self):
        # Exercise Guest.run, the real shell framing and expect loop, including
        # timeout, redirections and the status of the entire command chain.
        root = '/var/tmp/coresan.abcdefgh'
        loader = '/lab/ld-linux-x86-64.so.2 --library-path /lab /lab/agent-tests'
        marker = 'AGENT_VERIFY_OK slots=1'
        for status in (0, 17):
            for line, err in ((marker, 'private'), ('', 'private'), (marker[:-1], 'private'),
                              (marker + '\n' + marker, 'private'), (marker, marker)):
                with self.subTest(status=status, line=line, err=err), tempfile.TemporaryDirectory(
                        dir=Path(__file__).parent) as tmp:
                    path = Path(tmp)
                    (path/'header').write_text('fixture')
                    (path/'output').write_text(SUCCESS.replace(marker, line))
                    (path/'errors').write_text(err + '\n')
                    (path/'fixture.sh').write_text(f'cat output\ncat errors >&2\nexit {status}\n')
                    replies = []

                    def sendall(frame):
                        self.assertLess(len(frame), 4096)
                        script = frame.decode().removesuffix('\r').replace('cd ' + root, 'cd .')
                        script = script.replace(loader, 'bash fixture.sh')
                        self.assertNotIn('/lab/', script)
                        self.assertNotIn('/var/tmp/', script)
                        proc = subprocess.run(['bash', '-c', script], cwd=tmp, timeout=5,
                                              capture_output=True, check=True)
                        self.assertEqual(proc.stderr, b'')
                        replies.append(proc.stdout)
                        console.recv.side_effect = [proc.stdout[:-2], proc.stdout[-2:]]

                    console = Mock(sendall=sendall)
                    guest = coresan.Guest(1, None, console, lab.shell)
                    guest.root = root
                    accepted = status == 0 and line == marker and err != marker
                    with patch.object(agent, 'check_binaries'):
                        if accepted:
                            self.assertEqual(agent.verify(guest, (), b'{}'), hashlib.sha256(b'{}').hexdigest())
                        else:
                            with self.assertRaisesRegex(RuntimeError, '^Private guest command failed$'):
                                agent.verify(guest, (), b'{}')
                    self.assertEqual((path/'agent.err').read_text(), err + '\n')
                    self.assertEqual(len(replies), 2)
                    body = marker.encode() + b'\n' if accepted else b''
                    code = status or int(not accepted)
                    self.assertRegex(replies[-1], rb'^\nLAB-([0-9a-f]{24})-BEGIN\n' + re.escape(body)
                                     + rb'\nLAB-\1-END-' + str(code).encode() + rb'\n\Z')
