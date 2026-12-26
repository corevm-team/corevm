"""Only synthetic stdin for BusyBox. No guest, module or kernel-log access."""
from pathlib import Path
import subprocess
import unittest


class Reservation(unittest.TestCase):
    slot = '0000:00:06.0'
    request = f"virtio-pci {slot}: BAR 0: can't reserve [mem 0xfebf4000-0xfebf7fff]"
    old = f'virtio-pci: probe of {slot} failed with error -16'
    new = f'virtio-pci {slot}: probe with driver virtio-pci failed with error -16'

    def check(self, *lines, confirmed=False):
        script = Path(__file__).with_name('cvg1-reservation.awk')
        result = subprocess.run(['busybox', 'awk', '-f', script],
                                input=('\n'.join(lines) + '\n').encode(),
                                capture_output=True, timeout=5, check=True)
        self.assertEqual(result.stderr, b'')
        self.assertEqual(result.stdout, b'PCI_BAR0_RESERVE_FAILED\n' if confirmed
                         else b'PCI_RESERVATION_UNCONFIRMED\n')

    def test_exact_slot_both_probe_formats(self):
        for probe in (self.old, self.new):
            self.check('<4>[    1.234567] ' + self.request, 'unrelated secret',
                       self.new.replace(self.slot, '0000:00:06.1'), '[ 2.123456] ' + probe,
                       confirmed=True)

    def test_debian_resource_suffixes_and_printk_prefixes(self):
        for suffix in ('', ' 64bit', ' pref', ' 64bit pref', ' window', ' disabled',
                       ' 64bit pref window disabled'):
            resource = self.request[:-1] + suffix + ']'
            for prefix in ('', '<4>', '[    0.123456] ', '<4>[    0.123456] '):
                with self.subTest(suffix=suffix, prefix=prefix):
                    self.check(prefix + resource, prefix + self.old, confirmed=True)

    def test_suffixes_are_not_free_text(self):
        for suffix in (' pref pref', ' pref 64bit', ' 64bit secret', ' flags 0x200',
                       ' disabled window', ' windowx', ' ', 'pref'):
            self.check(self.request[:-1] + suffix + ']', self.new)

    def test_other_device_or_wrong_resource(self):
        for slot in ('0000:00:06.1', '0000:00:06x0', '0000:00:06.00', '0001:00:06.0', '0000:01:06.0'):
            self.check(self.request.replace(self.slot, slot), self.old)
            self.check(self.request, self.new.replace(self.slot, slot))
        for line in (self.request.replace('BAR 0', 'BAR 1'), self.request.replace('mem', 'io'),
                     self.request.replace('virtio-pci', 'other'), self.request.replace('reserve', 'ioremap'),
                     self.request + ' secret', 'prefix ' + self.request, 'region in use'):
            self.check(line, self.new)

    def test_no_inference_from_missing_or_ambiguous_evidence(self):
        self.check(self.old)
        self.check(self.request)
        self.check(self.new, self.request)
        self.check(self.request, self.new.replace('-16', '-12'))
        self.check(self.request, self.new + '0')
        self.check(self.request, self.new, self.old)
        self.check(self.request, self.request, self.old)
        self.check(self.request, self.request.replace('BAR 0', 'BAR 1'), self.old)
