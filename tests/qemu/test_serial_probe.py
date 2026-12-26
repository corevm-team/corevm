"""Offline byte-stream fixtures using the lab's actual expect loop."""
import re
import subprocess
import sys
import unittest
from unittest.mock import Mock

import lab

ID = '11223344-1122-4334-8112-123456789011'
OK = 'SAN-BOOT ' + ID


class Console:
    def __init__(self, body, status=0, truncate=0):
        self.body, self.status, self.truncate = body, status, truncate

    def sendall(self, line):
        self.line = line
        tag, end = re.findall(rb' [a-f0-9]{24}(?=[ ;])', line)
        assert tag == end
        marker = b'LAB-' + tag.strip()
        data = (b'root# secret-credential\r\nLAB-END-0\r\n' + line + b'\r\n'
                + marker + b'-BEGIN\r\n' + self.body.encode() + b'\r\n'
                + marker + b'-END-' + str(self.status).encode() + b'\r\n')
        self.data = data[:-self.truncate] if self.truncate else data + b'root# '

    def recv(self, size):
        part, self.data = self.data[:3], self.data[3:]
        return part


class SerialProbe(unittest.TestCase):
    def check_error(self, code, console):
        with self.assertRaises(lab.RegistrationError) as caught:
            lab.check_appliance_san([console], [Mock()], previous=[ID])
        self.assertEqual(caught.exception.code, code)
        self.assertNotIn('secret', str(caught.exception))
        self.assertLessEqual(len(console.line), 4096)

    def test_missing_guest_import_before_main(self):
        program = lab.probe_program(b'import secret_missing_guest_module')
        self.assertNotIn('\n', program)
        result = subprocess.run([sys.executable, '-IB', '-c', program], capture_output=True)
        self.assertEqual((result.returncode, result.stdout, result.stderr), (1, b'SAN-FAIL imports\n', b''))
        self.check_error('san_probe_import_failed', Console(result.stdout.decode(), 1))

    def test_fragmented_echo_prompt_and_crlf(self):
        for newline in ('\n', '\r\n', '\r\r\n'):
            c = Console(OK + newline)
            self.assertEqual(lab.shell(c, 'true', probe=True), OK)

    def test_cut_status_and_missing_end(self):
        for cut in (1, 4, 50):
            self.check_error('san_serial_frame_invalid', Console(OK + '\n', 127, cut))

    def test_reject_contamination_and_partial_uuid(self):
        for body in ('', OK, OK[:-1] + '\n', OK + '\n' + OK + '\n',
                     'secret\r' + OK + '\n', OK + '\nroot# ', 'SAN-FAIL node_i\n'):
            self.check_error('san_boot_probe_failed', Console(body))
        for status in (1, 10, 127):
            self.check_error('san_boot_probe_failed', Console(OK + '\n', status))
        self.check_error('san_boot_probe_failed', Console('SAN-FAIL node_id\n', 0))

    def test_confirmed_guest_diagnostics(self):
        for reason, code in [('node_id', 'san_node_id_invalid'), ('unit', 'san_service_missing'),
                             ('missing_id', 'san_node_id_missing')]:
            self.check_error(code, Console('SAN-FAIL ' + reason + '\r\n', 1))

    def test_wrapper_printf_exit_status_in_bash(self):
        # Only run fixed printf fixtures. No guest commands or guest payload.
        for script, ok in [("printf '%s\\n' '" + OK + "'", True), ('exit 123', False)]:
            c = Console('')
            def fixture(line):
                c.data = subprocess.check_output(['bash', '--noprofile', '--norc', '-c',
                                                  line.rstrip(b'\r')], env={})
            c.sendall = fixture
            if ok:
                self.assertEqual(lab.shell(c, script, probe=True), OK)
            else:
                with self.assertRaisesRegex(RuntimeError, '123'):
                    lab.shell(c, script)


class EchoPty(unittest.TestCase):
    """Real local Bash over an echoing PTY. Never execute the appliance payload."""

    def setUp(self):
        import os
        import termios
        master, slave = os.openpty()
        self.addCleanup(os.close, master)
        self.addCleanup(os.close, slave)
        self.assertTrue(termios.tcgetattr(slave)[3] & termios.ECHO)
        proc = subprocess.Popen(['/bin/bash', '--noprofile', '--norc', '-s'],
                                stdin=slave, stdout=slave, stderr=slave, env={'PATH': '/nonexistent'})
        self.addCleanup(proc.wait, timeout=2)
        self.addCleanup(proc.kill)
        self.console = lab.qemu['Console'](master, proc)
        self.command = ("payload='" + lab.base64.b64encode(lab.zlib.compress(
            (lab.HERE / 'appliance_san.py').read_bytes())).decode() + "'; printf '%s\\n' '" + OK + "'")
        self.assertGreater(len(self.command), 2000)

    def test_echo_long_payload_and_missing_python(self):
        self.assertEqual(lab.shell(self.console, self.command, 2, probe=True), OK)
        with self.assertRaisesRegex(RuntimeError, '^Invalid probe response$'):
            lab.shell(self.console, 'python3 -IB -c pass', 2, probe=True)

    def test_interrupted_frame_never_accepted(self):
        from unittest.mock import patch
        import os
        write = os.write

        def partial(fd, data):
            if fd == self.console.fd:
                write(fd, data[:17])
                raise InterruptedError
            return write(fd, data)

        with patch.object(os, 'write', partial), self.assertRaises(lab.SerialFrameError):
            lab.shell(self.console, self.command, 1, probe=True)

    def test_short_write_cannot_confirm_truncated_command(self):
        from unittest.mock import patch
        import os
        write = os.write
        sent = bytearray()

        def short(fd, data):
            if fd != self.console.fd:
                return write(fd, data)
            count = write(fd, data[:37])
            sent.extend(data[:count])
            return count

        with patch.object(os, 'write', short):
            try:
                reply = lab.shell(self.console, self.command, 1, probe=True)
            except lab.SerialFrameError:
                self.assertEqual(len(sent), 37)
                self.assertNotIn(b'\r', sent)
            else:
                self.assertTrue(sent.endswith(b'\r'))
                self.assertIn(self.command.encode(), sent)
                self.assertEqual(reply, OK)
