"""Offline byte-stream fixtures using the lab's actual expect loop."""
import re
import subprocess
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
            lab.check_appliance_san([console], [Mock()], previous=ID)
        self.assertEqual(caught.exception.code, code)
        self.assertNotIn('secret', str(caught.exception))
        self.assertLessEqual(len(console.line), 4096)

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
