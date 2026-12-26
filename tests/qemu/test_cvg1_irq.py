"""One synthetic dmesg snapshot only. No kernel log or driver access."""
from pathlib import Path
import subprocess
import tempfile
import unittest

import cvg1_initramfs as images


class IrqLog(unittest.TestCase):
    slot = '0000:00:06.0'
    failure = f'virtio-pci {slot}: PCI INT A: failed to register GSI'
    probe = f'virtio-pci: probe of {slot} failed with error -16'
    modern = f'virtio-pci {slot}: probe with driver virtio-pci failed with error -16'

    def check(self, *rows, expected='UNCONFIRMED'):
        result = subprocess.run(['busybox', 'awk', '-f', Path(__file__).with_name('cvg1-irq.awk')],
                                input=('\n'.join(rows)+'\n').encode(), capture_output=True, timeout=3, check=True)
        self.assertEqual(result.stderr, b'')
        self.assertEqual(result.stdout, (expected+'\n').encode())

    def test_exact_slot_order_and_pin(self):
        for probe in (self.probe, self.modern):
            self.check('<4>[    1.012345] '+self.failure, 'unrelated secret', '[ 2.123456] '+probe,
                       expected='GSI_FAILED')
            self.check(probe, self.failure)
            self.check(self.failure, self.failure, probe)
            self.check(self.failure, probe, probe)
            self.check(self.failure, probe.replace('-16', '-12'))
            self.check(self.failure, probe + '0')
            self.check(probe)

    def test_no_inference_from_unrelated_irq_evidence(self):
        for other in ('06.1', '06x0', '06.00', '02.0'):
            self.check(self.failure.replace('06.0', other), self.probe)
        for msg in (self.failure.replace('INT A', 'INT B'), self.failure + ' secret',
                    self.failure.replace('virtio-pci', 'pci'), 'IRQ 9 already in use',
                    'genirq: Flags mismatch irq 9', 'prefix '+self.failure,
                    self.failure.replace('failed to register GSI', 'no GSI')):
            self.check(msg, self.probe)
        self.check(self.failure, self.failure.replace('failed to register GSI', 'no GSI'), self.probe)

    def test_one_snapshot_and_enable_only(self):
        script = """
            . ./cvg1-pci.sh
            . ./cvg1-irq.sh
            . ./cvg1-phase.sh
            fake_bb() {
                case "$1" in
                    dmesg) echo read >> "$sys/calls"; printf '%s\\n' "$log" ;;
                    awk) busybox "$@" ;;
                    *) exit 2 ;;
                esac
            }
            sys=$1
            pci=$sys/0000:00:06.0
            phase_result=$2
            log=$3
            bb=fake_bb
            driver_error=pci_driver
            pci_with_irq
            append_pci_errno
            append_phase
            append_irq
            echo "CVG1 FAIL $driver_error"
        """
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for path in ('module/virtio_pci', 'bus/pci/drivers/virtio-pci', self.slot):
                (root/path).mkdir(parents=True)
            log = self.failure + '\n' + self.probe
            for phase, rows, suffix in [('ENABLE', log, '_IRQ_GSI_FAILED'),
                                        ('ENABLE', self.probe, '_IRQ_UNCONFIRMED'),
                                        ('UNKNOWN', log, ''), ('REGISTER', log, '')]:
                (root/'calls').write_text('')
                result = subprocess.run(['busybox', 'sh', '-c', script, 'fixture', root, phase, rows],
                                        cwd=Path(__file__).parent, capture_output=True, timeout=3, check=True)
                self.assertEqual((root/'calls').read_text(), 'read\n')
                self.assertEqual(result.stderr, b'')
                expected = 'pci_probe_failed_errno_EBUSY_PHASE_' + phase + suffix
                self.assertEqual(result.stdout, ('CVG1 FAIL '+expected+'\n').encode())
                self.assertEqual(images.driver_failure(result.stdout, images.IRQ_DRIVER), expected)
                if suffix:
                    self.assertIsNone(images.driver_failure(result.stdout, images.PID1_DRIVER))
        for bad in ('REGISTER_IRQ_GSI_FAILED', 'ENABLE_IRQ_secret', 'ENABLE_IRQ_GSI_FAILED_extra'):
            record = 'CVG1 FAIL pci_probe_failed_errno_EBUSY_PHASE_' + bad + '\n'
            self.assertIsNone(images.driver_failure(record.encode(), images.IRQ_DRIVER))
