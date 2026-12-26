"""Debian guest BusyBox with synthetic resources only. No host procfs inputs."""
from pathlib import Path
import subprocess
import tempfile
import unittest

import cvg1_initramfs as images


class Iomem(unittest.TestCase):
    windows = ('e0000000-febfffff : PCI Bus 0000:00\n'
               '  feb00000-febfffff : PCI Bus 0000:01\n')
    own = '    febf8000-febfbfff : 0000:00:06.0\n'
    adjacent = '    febfc000-febfcfff : 0000:00:02.0\n'
    stage = 'pci_probe_failed_bar_assigned_none_reg_probe_not_called_errno_EBUSY_PCI_RESERVATION_UNCONFIRMED'

    def check(self, rows, expected, slot='0000:00:06.0', errno='EBUSY'):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pci = root / slot
            pci.mkdir()
            (pci/'resource').write_text('0x00000000febf8000 0x00000000febfbfff 0x0000000000040200\n')
            if rows is not None:
                (root/'map').write_text(rows)
            program = """
                bb=busybox
                . ./cvg1-bar.sh
                . ./cvg1-iomem.sh
                pci=$1
                pci_errno=$2
                driver_error=pci_probe_failed
                bar_reason
                driver_error=${driver_error}_none_reg_probe_not_called_errno_${pci_errno}_PCI_RESERVATION_UNCONFIRMED
                append_iomem "$3" 2>/dev/null
                echo "CVG1 FAIL $driver_error"
            """
            result = subprocess.run(['busybox', 'sh', '-c', program, 'fixture', pci, errno, root/'map'],
                                    cwd=Path(__file__).parent, capture_output=True, timeout=3, check=True)
            code = self.stage.replace('EBUSY', errno) + ('_IOMEM_' + expected if expected else '')
            self.assertEqual(result.stderr, b'')
            self.assertEqual(result.stdout, ('CVG1 FAIL ' + code + '\n').encode())
            if expected:
                self.assertEqual(images.driver_failure(result.stdout), code)

    def test_nested_windows_and_adjacent_ahci(self):
        self.check(self.windows + self.own + self.adjacent, 'EXACT')
        self.check(self.windows + self.adjacent, 'NOT_VISIBLE')
        self.check('febf7000-febf7fff : reserved\n' + self.own + self.adjacent, 'EXACT')

    def test_foreign_inclusive_bounds(self):
        for interval in ('febf8000-febfbfff', 'febf7000-febf8000', 'febfbfff-febfcfff',
                         'febf9000-febf9fff', 'febf0000-febfffff'):
            self.check(self.windows + interval + ' : 0000:00:02.0\n', 'FOREIGN')
        self.check(self.windows + self.own + '      febf8000-febf8fff : reserved\n', 'FOREIGN')

    def test_hidden_and_indeterminate(self):
        self.check(None, 'NOT_VISIBLE')
        self.check('', 'NOT_VISIBLE')
        self.check('00000000-00000000 : 0000:00:06.0\n', 'NOT_VISIBLE')
        for line in ('secret', 'febf8000-febfbfff : secret', 'febf9000-febfbfff : 0000:00:06.0',
                     'febfbfff-febf8000 : reserved', self.own.strip()):
            self.check(self.own + line + '\n', 'UNKNOWN')

    def test_only_exact_slot_and_busy(self):
        self.check(self.own, '', slot='0000:00:06.1')
        self.check(self.own, '', errno='EINVAL')

    def test_failure_pipeline_with_synthetic_sysfs_and_log(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for directory in ('module/virtio_pci', 'bus/pci/drivers/virtio-pci',
                              'bus/virtio/drivers/corevm_cvg1', 'module/corevm_cvg1/parameters'):
                (root/directory).mkdir(parents=True)
            pci = root/'bus/pci/devices/0000:00:06.0'
            pci.mkdir(parents=True)
            (pci/'vendor').write_text('0x1af4\n')
            (pci/'device').write_text('0x1050\n')
            (pci/'resource').write_text('0x00000000febf8000 0x00000000febfbfff 0x0000000000040200\n')
            (root/'module/corevm_cvg1/parameters/probe_code').write_text('0\n')
            (root/'map').write_text(self.windows + self.own + self.adjacent)
            program = """
                fake_bb() {
                    if [ "$1" = dmesg ]; then
                        echo "virtio-pci: probe of 0000:00:06.0 failed with error -16"
                    else
                        busybox "$@"
                    fi
                }
                bb=fake_bb
                for script in driver probe pci reservation bar child iomem; do
                    . ./cvg1-$script.sh
                done
                check_driver "$1" "$1/dev" && exit 1
                pci_with_reservation
                bar_reason
                child_reason
                probe_reason "$1"
                append_pci_errno
                append_reservation
                append_iomem "$1/map"
                echo "CVG1 FAIL $driver_error"
            """
            result = subprocess.run(['busybox', 'sh', '-c', program, 'fixture', root],
                                    cwd=Path(__file__).parent, capture_output=True, timeout=3, check=True)
            self.assertEqual(result.stderr, b'')
            self.assertEqual(images.driver_failure(result.stdout), self.stage + '_IOMEM_EXACT')

    def test_no_untrusted_suffix(self):
        for bad in (self.stage + '_IOMEM_secret', self.stage + '_IOMEM_EXACT_extra',
                    self.stage.replace('assigned', 'unknown') + '_IOMEM_EXACT',
                    self.stage.replace('EBUSY', 'EINVAL') + '_IOMEM_EXACT'):
            self.assertIsNone(images.driver_failure(('CVG1 FAIL ' + bad + '\n').encode()))
