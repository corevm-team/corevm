"""Feed synthetic trace records to BusyBox. Never mount or enable tracing here."""
from pathlib import Path
import subprocess
import unittest

import cvg1_initramfs as images


class FirstProbe(unittest.TestCase):
    paths = {
        'ENABLE': 'probe enable enret! pret!',
        'BAR0': 'probe enable enret modern bars bret! mret! pret!',
        'AFTER_BAR': 'probe enable enret modern bars bret mret! pret!',
        'REGISTER': 'probe enable enret modern bars bret mret register rret! pret!',
    }

    def trace(self, path):
        rows = []
        for token in path.split():
            name = token.rstrip('!')
            body = '(function+0x0/0x80 [module])'
            if name == 'bars':
                body += ' mask=1'
            if name.endswith('ret'):
                body = '(secret <- function [module]) rc=' + ('-16' if token.endswith('!') else '0')
            rows.append(f' busybox-23 [000] ...1. 0.123456: cvg_{name}: {body}')
        n = len(rows)
        return f'# entries-in-buffer/entries-written: {n}/{n}   #P:1\n#\n' + '\n'.join(rows) + '\n'

    def check(self, data, expected='UNKNOWN'):
        result = subprocess.run(['busybox', 'awk', '-v', 'loader=23', '-f',
                                 Path(__file__).with_name('cvg1-phase.awk')],
                                input=data.encode(), capture_output=True, timeout=3, check=True)
        self.assertEqual(result.stderr, b'')
        self.assertEqual(result.stdout, (expected+'\n').encode())

    def test_exact_call_and_return_pairs(self):
        for result, path in self.paths.items():
            self.check(self.trace(path), result)

    def test_missed_unrelated_and_contradictory_evidence(self):
        path = self.paths['BAR0']
        data = self.trace(path)
        for bad in ('', data + data, self.trace(path + ' ' + path), data.replace('8/8', '8/9'),
                    data.replace('mask=1', 'mask=3'),
                    data.replace('rc=-16', 'rc=0 rc=-16'), data.replace('mask=1', 'mask=2 mask=1'),
                    self.trace('probe enable enretbusy pret!'), data.replace('mask=1', 'mask=10'),
                    data.replace('mask=1', 'mask=0'), data.replace('rc=-16', 'rc=-12', 1),
                    data.replace('rc=-16', 'rc=0'), data.replace('-23 ', '-24 ', 1),
                    data.replace('-23 ', '-123 '), data.replace('bret:', 'rret:'),
                    self.trace('probe enable enret modern mret! pret!'),
                    self.trace('probe enable enret modern bars bret mret pret!'),
                    self.trace('probe enable enret modern bars bret mret register pret!')):
            self.check(bad)

    def test_shell_allowlist_and_com1(self):
        base = 'pci_probe_failed_bar_assigned_none_reg_probe_not_called_errno_'
        for slot, errno, value, suffix in [
                ('06.0', 'EBUSY', 'BAR0', '_PHASE_BAR0'), ('06.1', 'EBUSY', 'BAR0', ''),
                ('06.0', 'EINVAL', 'REGISTER', ''), ('06.0', 'EBUSY', 'secret', '_PHASE_UNKNOWN')]:
            script = """
                . ./cvg1-phase.sh
                pci=/fixture/0000:00:$1
                pci_errno=$2
                phase_result=$3
                driver_error=$4
                append_phase
                echo "CVG1 FAIL $driver_error"
            """
            result = subprocess.run(['busybox', 'sh', '-c', script, 'fixture', slot, errno, value, base+errno],
                                    cwd=Path(__file__).parent, capture_output=True, timeout=3, check=True)
            self.assertEqual(result.stderr, b'')
            self.assertEqual(images.driver_failure(result.stdout), base+errno+suffix)
        for bad in ('EBUSY_PHASE_secret', 'EINVAL_PHASE_BAR0', 'EBUSY_PHASE_ENABLE_extra'):
            self.assertIsNone(images.driver_failure(('CVG1 FAIL ' + base + bad + '\n').encode()))
