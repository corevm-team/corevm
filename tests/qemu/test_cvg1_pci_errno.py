"""Synthetic kernel lines only. Never invoke dmesg on the host."""
from pathlib import Path
import subprocess
import tempfile
import unittest

import cvg1_initramfs as images


class PciErrno(unittest.TestCase):
    SLOT = '0000:00:06.0'
    OLD = f'virtio-pci: probe of {SLOT} failed with error '
    NEW = f'virtio-pci {SLOT}: probe with driver virtio-pci failed with error '

    def setUp(self):
        self.sys = Path(self.enterContext(tempfile.TemporaryDirectory()))
        pci = self.sys/'bus/pci/devices'/self.SLOT
        pci.mkdir(parents=True)
        for directory in ('module/virtio_pci', 'bus/pci/drivers/virtio-pci',
                          'bus/virtio/drivers/corevm_cvg1', 'module/corevm_cvg1/parameters'):
            (self.sys/directory).mkdir(parents=True)
        (self.sys/'module/corevm_cvg1/parameters/probe_code').write_text('0\n')
        (pci/'vendor').write_text('0x1af4\n')
        (pci/'device').write_text('0x1050\n')
        (pci/'resource').write_text('0x00000000feb00000 0x00000000feb03fff 0x0000000000040200\n')
        self.script = ''.join(Path(__file__).with_name('cvg1-' + part + '.sh').read_text()
                              for part in ('driver', 'probe', 'pci', 'bar', 'child', 'reservation')) + """
            fixture_bb() {
                case "$1" in
                    dmesg) echo read >> calls; printf '%s\\n' "$fixture" ;;
                    awk) busybox "$@" ;;
                    *) exit 2 ;;
                esac
            }
            bb=fixture_bb
            fixture=$2
            check_driver "$1" "$1" || {
                if [ "$3" = reservation ]; then pci_with_reservation; else pci_reason; fi
                bar_reason
                child_reason
                probe_reason "$1"
                append_pci_errno
                if [ "$3" = reservation ]; then append_reservation; fi
                echo "CVG1 FAIL $driver_error"
                exit 1
            }
        """

    def check(self, fixture, label, mode='errno'):
        result = subprocess.run(['busybox', 'sh', '-c', self.script, 'fixture', self.sys, fixture, mode],
                                cwd=self.sys, capture_output=True, timeout=5)
        stage = 'pci_probe_failed' if label else 'pci_unbound'
        code = stage + '_bar_assigned_none_reg_probe_not_called'
        if label:
            code += '_errno_' + label
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stderr, b'')
        self.assertEqual(result.stdout, f'CVG1 FAIL {code}\n'.encode())
        self.assertEqual(images.driver_failure(result.stdout), code)

    def test_reservation_and_errno_share_one_snapshot(self):
        request = f"virtio-pci {self.SLOT}: BAR 0: can't reserve [mem 0xfebf4000-0xfebf7fff]"
        awk = 'cvg1-reservation.awk'
        (self.sys/awk).write_bytes(Path(__file__).with_name(awk).read_bytes())
        self.check(request + '\n' + self.NEW + '-16', 'EBUSY_PCI_BAR0_RESERVE_FAILED', 'reservation')
        self.check(self.OLD + '-16', 'EBUSY_PCI_RESERVATION_UNCONFIRMED', 'reservation')
        self.check(request + '\n' + self.NEW + '-22', 'EINVAL', 'reservation')
        self.assertEqual((self.sys/'calls').read_text().splitlines(), ['read'] * 3)
        for label in ('EBUSY_secret', 'EINVAL_PCI_BAR0_RESERVE_FAILED', 'EBUSY_PCI_BAR0_RESERVE_FAILED_extra'):
            self.assertIsNone(images.driver_failure(f'CVG1 FAIL pci_probe_failed_errno_{label}\n'.encode()))

    def test_exact_slot_and_both_kernel_formats(self):
        foreign = self.NEW.replace(self.SLOT, '0000:00:06.1') + '-5'
        for number, name in [(-22, 'EINVAL'), (-12, 'ENOMEM'), (-16, 'EBUSY'),
                             (-19, 'ENODEV'), (-5, 'EIO'), (-999, 'unknown')]:
            for prefix in (self.OLD, self.NEW):
                self.check(f'{foreign}\n<3>[    1.234567] {prefix}{number}\n{foreign}', name)

    def test_wrong_slot_or_driver_is_not_a_probe_failure(self):
        for other in ('0000:00:06X0', '0000:00:06.00', '0001:00:06.0', '0000:01:06.0'):
            self.check(self.OLD.replace(self.SLOT, other) + '-16', None)
        self.check(self.NEW.replace('driver virtio-pci', 'driver other') + '-22', None)
        self.check('secret ' + self.OLD + '-12', None)

    def test_ambiguous_malformed_and_untrusted_output(self):
        for value in ('-220', '22', '-22 secret', '\n-22', '-12\n' + self.NEW + '-16'):
            self.check(self.OLD + value, 'unknown')
        self.check(self.OLD + '-22\n' + self.NEW + '-22', 'EINVAL')
        for code in ('pci_probe_failed_errno_-22', 'pci_unbound_errno_EINVAL',
                     'pci_probe_failed_errno_EIO_errno_EIO', 'pci_probe_failed_errno_secret'):
            self.assertIsNone(images.driver_failure(f'CVG1 FAIL {code}\n'.encode()))
