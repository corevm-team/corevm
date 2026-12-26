"""Drive real lab teardown and monitor state with simulated QEMU processes."""
import json
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

import lab
import preview


class Lifecycle(unittest.TestCase):
    def exercise(self, failure, expected, starts=1):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            iso = root / 'fixture.iso'
            iso.touch()
            lock = lab.qemu['cluster_lock']
            original = {s: signal.getsignal(s) for s in (signal.SIGTERM, signal.SIGHUP)}
            procs, paths, views = [], [], []

            def launch(args, **kwargs):
                disk = next(v for v in args if v.startswith('if=none,id=os'))
                paths.append(Path(disk.split('file=')[1].split(',')[0]).parent)
                proc = Mock()
                proc.stdout.readline.side_effect = [b'{"QMP":{}}', b'{"return":{}}']
                proc.wait.return_value = 0
                procs.append(proc)
                if len(procs) == starts:
                    failure(proc)
                return proc

            def capture(view):
                view.stop.wait(3)

            def channel(stack, view):
                views.append(view)

            descriptors = Mock()
            descriptors.openpty.return_value = (10, 11)
            descriptors.ttyname.return_value = 'fixture'

            # Use real ExitStack, VMPreview, cluster_lock and node(). No
            # boot, PTY, QMP transport, host signals or external processes.
            with patch.dict(lab.qemu['node'].__globals__, LOCK=root / 'fixture.lock',
                            preview_channel=channel, os=descriptors, tty=Mock()), \
                    patch.object(lab.probe_link, 'connect') as link, \
                    patch.object(preview, 'ROOT', root / 'monitor'), \
                    patch.object(preview.VMPreview, 'capture', capture), \
                    patch.object(lab.select, 'select', return_value=([1], [], [])), \
                    patch.object(subprocess, 'run'), patch.object(subprocess, 'Popen', launch), \
                    patch.object(sys, 'argv', ['lab.py', '--iso', str(iso)]):
                with self.assertRaises(expected) as caught:
                    lab.main()
                if starts > 4:
                    link.return_value.__exit__.assert_called_once()
                self.assertEqual(len(procs), starts)
                self.assertEqual(len(views), starts)
                self.assertEqual([c.args[0] for c in descriptors.close.call_args_list], [11, 10] * starts)
                completed = min(starts - 1, len(lab.NAMES))
                names = [f'Installation · {name}' for name in lab.NAMES]
                names.extend(f'Appliance · {name}' for name in ('controller', 'node1', 'node2'))
                for index, (proc, path, view) in enumerate(zip(procs, paths, views)):
                    proc.terminate.assert_called_once()
                    proc.wait.assert_any_call(timeout=10)
                    proc.stdin.close.assert_called_once()
                    proc.stdout.close.assert_called_once()
                    self.assertFalse(path.exists())
                    self.assertFalse(view.worker.is_alive())
                    self.assertFalse(view.sock.parent.exists())
                    info = json.loads((root / 'monitor' / (view.key + '.json')).read_text())
                    self.assertEqual(info['name'], names[index])
                    if index < completed:
                        self.assertEqual(info['status'], 'passed', info['name'])
                        self.assertIn('Installer beendet, Bootprüfung folgt', info['step'])
                    else:
                        self.assertEqual(info['status'], 'failed', info['name'])
                for sig, old in original.items():
                    self.assertEqual(signal.getsignal(sig), old)
                with lock():
                    pass
                return caught.exception

    def test_installer_timeout_and_kill(self):
        def timeout(proc):
            proc.wait.side_effect = [subprocess.TimeoutExpired('fixture', 1200),
                                     subprocess.TimeoutExpired('fixture', 10), 0]
            self.proc = proc
        self.exercise(timeout, subprocess.TimeoutExpired)
        self.proc.kill.assert_called_once()
        self.assertEqual(self.proc.wait.call_count, 3)

    def test_signal_while_installing(self):
        for sig in (signal.SIGTERM, signal.SIGHUP):
            def interrupt(proc):
                def wait(timeout):
                    if timeout == 1200:
                        signal.getsignal(sig)(sig, None)
                    return 0
                proc.wait.side_effect = wait
            self.assertEqual(self.exercise(interrupt, SystemExit).code, 128 + sig)

    def test_controller_boot_dies_before_qmp(self):
        def eof(proc):
            proc.stdout.readline.side_effect = [b'']
        self.assertIn('QEMU stopped', str(self.exercise(eof, RuntimeError, starts=4)))

    def test_last_peer_failure_tears_down_entire_cluster(self):
        def bad_greeting(proc):
            proc.stdout.readline.side_effect = [b'{}']
        self.assertIn('No QMP greeting', str(self.exercise(bad_greeting, RuntimeError, starts=6)))

    def test_failed_installer_prevents_peer_launch(self):
        def failed(proc):
            proc.wait.return_value = 1
        for starts in (1, 2, 3):
            with self.subTest(starts=starts):
                self.assertIn('installer exited unsuccessfully',
                              str(self.exercise(failed, RuntimeError, starts=starts)))
