"""No device access. Only newc metadata and synthetic guest serial captures."""
import subprocess
import unittest

import cvg1_initramfs as cvg


class Cvg1(unittest.TestCase):
    def test_newc(self):
        archive = cvg.newc({'init': b'fixture', 'guest/test': b'data'})
        self.assertEqual(archive, cvg.newc({'guest/test': b'data', 'init': b'fixture'}))
        self.assertEqual(len(archive) % 512, 0)
        names = subprocess.check_output(['cpio', '--quiet', '-it'], input=archive).splitlines()
        self.assertEqual(names, b'bin dev proc sys lib lib64 guest dev/console dev/null guest/test init'.split())

    def test_serial(self):
        begin = 'CVG1 BEGIN 6.1.0-50-amd64'
        first = 'CVG1 verified frame=0 bytes=16384'
        second = 'CVG1 verified frame=1 bytes=16384'
        end = 'CVG1 PASS'
        good = [begin, first, second, end]
        for sep in ('\n', '\r\n'):
            cvg.check_serial((sep.join(['Linux boot', *good]) + sep).encode())
        for lines in (good[:-1], good[1:], good * 2, [begin, first, end],
                      [*good, 'Kernel panic'], ['x' * 8193, *good],
                      [begin, second, first, end], [begin, first, first, end],
                      [begin, first, second[:-1], end], ['CVG1', 'serial probe passed'],
                      ['CVG1 unavailable reason=MissingFeature', *good],
                      [begin, first, 'CVG1 unavailable reason=WorkerUnavailable', second, end],
                      [*good, 'CVG1 FAIL guest-test'], [begin, first, 'noise', second, end]):
            with self.subTest(lines=lines), self.assertRaises(ValueError):
                cvg.check_serial(('\n'.join(lines) + '\n').encode())
        with self.assertRaises(ValueError):
            cvg.check_serial('\n'.join(good).encode())


class DriverBinding(unittest.TestCase):
    def setUp(self):
        import tempfile
        from pathlib import Path
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.pci = self.root/'bus/pci/devices/0000:00:02.0'
        self.virtio = self.pci/'virtio7'
        self.virtio.mkdir(parents=True)
        for key, value in [('vendor', '0x1af4'), ('device', '0x1050')]:
            (self.pci/key).write_text(value+'\n')
        for path, target in [(self.pci, 'pci/drivers/virtio-pci'), (self.virtio, 'virtio/drivers/corevm_cvg1')]:
            driver = self.root/'bus'/target
            driver.mkdir(parents=True)
            (path/'driver').symlink_to(driver)
        self.node = self.root/'cvg1-virtio7'
        self.node.symlink_to('/dev/null')
        self.script = Path(__file__).with_name('cvg1-driver.sh')

    def check(self, expected=None, *, diagnostic=None):
        probe = 'cvg1-probe-pid1.sh' if diagnostic == cvg.PID1_DRIVER else 'cvg1-probe.sh'
        cmd = ('bb=busybox; . "$1"; . "$2"; '
               'check_driver "$3" "$3" 2>/dev/null || { probe_reason "$3"; '
               'echo "CVG1 FAIL $driver_error"; exit 1; }')
        result = subprocess.run(['busybox', 'sh', '-c', cmd, 'fixture', self.script.resolve(),
                                 self.script.with_name(probe).resolve(), self.root],
                                capture_output=True)
        self.assertEqual(result.returncode, int(expected is not None))
        self.assertEqual(result.stderr, b'')
        self.assertEqual(result.stdout, f'CVG1 FAIL {expected}\n'.encode() if expected else b'')
        self.assertEqual(cvg.driver_failure(result.stdout, diagnostic), expected)

    def test_driver_links_and_node(self):
        self.check()
        for path, code in ((self.pci, 'pci_driver'), (self.virtio, 'virtio_driver')):
            link = path/'driver'
            target = link.readlink()
            link.unlink()
            self.check(code)
            link.symlink_to(self.root)
            self.check(code)
            link.unlink()
            link.symlink_to(target)
        self.node.unlink()
        self.check('device_node')
        self.node.touch()
        self.check('device_node')

    def test_missing_and_unreadable(self):
        self.virtio.rename(self.pci/'absent')
        self.check('virtio_missing')
        (self.pci/'device').write_text('0x0000\n')
        self.check('pci_missing')
        (self.pci/'device').unlink()
        self.check('pci_unreadable')
        self.pci.rename(self.root/'gone')
        self.check('pci_missing')

    def test_ambiguous_binding_or_competing_module(self):
        extra = self.pci/'virtio8'
        extra.mkdir()
        self.check('virtio_ambiguous')
        extra.rmdir()
        other = self.pci.parent/'0000:00:03.0'
        other.symlink_to(self.pci)
        self.check('pci_ambiguous')
        other.unlink()
        (self.root/'module/virtio_gpu').mkdir(parents=True)
        self.check('virtio_gpu_conflict')

    def test_probe_codes_never_override_failed_binding(self):
        attr = self.root/'module/corevm_cvg1/parameters/probe_code'
        attr.parent.mkdir(parents=True)
        attr.write_text('12\n')
        self.check()
        (self.virtio/'driver').unlink()
        for value, code in zip([0, 1, 2, *range(10,18), *range(20,27), 30, 'secret'],
                               cvg.PROBE_CODES, strict=True):
            with self.subTest(value=value):
                attr.write_text(f'{value}\n')
                self.check('virtio_driver_probe_' + code)
        attr.unlink()
        self.check('virtio_driver')

    def test_pid1_probe_codes_and_reset(self):
        attr = self.root/'module/corevm_cvg1/parameters/probe_code'
        attr.parent.mkdir(parents=True)
        attr.write_text('24\n')
        self.check(diagnostic=cvg.PID1_DRIVER)
        (self.virtio/'driver').unlink()
        values = [0, 1, 2, *range(10,18), *range(20,27), 30, 'secret']
        for value, code in zip(values, ('no_result', *cvg.PROBE_CODES[1:]), strict=True):
            with self.subTest(value=value):
                attr.write_text(f'{value}\n')
                self.check('virtio_driver_probe_' + code, diagnostic=cvg.PID1_DRIVER)
        for malformed in ('24', '24\nsecret\n', '12\n30', ''):
            attr.write_text(malformed)
            self.check('virtio_driver_probe_unknown', diagnostic=cvg.PID1_DRIVER)
        attr.unlink()
        self.check('virtio_driver_probe_unavailable', diagnostic=cvg.PID1_DRIVER)
        prefix = b'CVG1 FAIL pci_probe_failed_bar_assigned_none_reg_probe_'
        suffix = b'_errno_EBUSY_PHASE_ENABLE\n'
        new = prefix + b'no_result' + suffix
        old = prefix + b'not_called' + suffix
        self.assertIsNone(cvg.driver_failure(old, cvg.PID1_DRIVER))
        self.assertIsNone(cvg.driver_failure(new, cvg.PHASE_DRIVER))
        self.assertEqual(cvg.driver_failure(new, cvg.PID1_DRIVER),
                         'pci_probe_failed_bar_assigned_none_reg_probe_no_result_errno_EBUSY_PHASE_ENABLE')

    def test_no_raw_or_ambiguous_diagnostics(self):
        one = b'CVG1 FAIL pci_driver\r\n'
        for data in (one+one, one[:-1], b'CVG1 FAIL pci_driver secret\n',
                     b'CVG1 FAIL secret\n', one + b'CVG1 PASS\n'):
            self.assertIsNone(cvg.driver_failure(data))

    def test_pci_failure_refinement(self):
        # Only synthetic messages, never read the host kernel log.
        def verify(stage, message=''):
            cmd = """
                . "$1"; . "$2"; . "$3"
                fixture_bb() {
                    if [ "$1" = dmesg ]; then echo "$message"; else busybox "$@"; fi
                }
                bb=fixture_bb
                message=$5
                check_driver "$4" "$4" 2>/dev/null || {
                    pci_reason; probe_reason "$4"; echo "CVG1 FAIL $driver_error"; exit 1
                }
            """
            result = subprocess.run(['busybox', 'sh', '-c', cmd, 'fixture', self.script.resolve(),
                                     self.script.with_name('cvg1-probe.sh').resolve(),
                                     self.script.with_name('cvg1-pci.sh').resolve(), self.root, message],
                                    capture_output=True)
            self.assertEqual(result.returncode, 1)
            self.assertEqual(result.stderr, b'')
            code = stage + '_probe_not_called'
            self.assertEqual(result.stdout, f'CVG1 FAIL {code}\n'.encode())
            self.assertEqual(cvg.driver_failure(result.stdout), code)

        attr = self.root/'module/corevm_cvg1/parameters/probe_code'
        attr.parent.mkdir(parents=True)
        attr.write_text('0\n')
        link = self.pci/'driver'
        target = link.readlink()
        link.unlink()
        verify('pci_module_missing')
        (self.root/'module/virtio_pci').mkdir()
        target.rmdir()
        verify('pci_unregistered')
        target.mkdir()
        verify('pci_unbound')
        verify('pci_unbound', 'virtio-pci: probe of 0000:00:02.1 failed with error -22')
        verify('pci_probe_failed', 'virtio-pci: probe of 0000:00:02.0 failed with error -22')
        verify('pci_probe_failed', 'virtio-pci 0000:00:02.0: probe with driver virtio-pci failed with error -5')
        link.symlink_to(self.root/'gone')
        verify('pci_link_broken')
        link.unlink()
        link.symlink_to(self.root)
        verify('pci_other_driver')

    def test_bar0_after_failed_binding(self):
        def row(*values):
            return ' '.join(f'0x{x:016x}' for x in values) + '\n'

        resource = self.pci/'resource'
        good = row(0xfeb00000, 0xfeb03fff, 0x40200)
        cases = [(None, 'unknown'), ('secret\n', 'unknown'), (good.rstrip(), 'unknown'),
                 (good.replace('feb', 'xxz'), 'unknown'), (row(0, 0, 0) + good, 'missing'),
                 (row(0, 16383, 512), 'unassigned'),
                 (row(0xfeb00000, 0xfeb03fff, 0x20000200), 'unassigned'),
                 (row(0xfeb00000, 0xfeb03fff, 0x10000200), 'unassigned'),
                 (row(0xfeb00000, 0xfeb03fff, 256), 'invalid'),
                 (row(0xfeb00000, 0xfeb00fff, 512), 'invalid'),
                 (row(1, 16384, 512), 'invalid'), (good, 'assigned')]
        cmd = """. "$1"; pci=$2; driver_error=$3; bar_reason 2>/dev/null
                 echo "CVG1 FAIL ${driver_error}_probe_not_called" """
        for data, state in cases:
            if data is not None:
                resource.write_text(data)
            for stage in ('pci_probe_failed', 'pci_unbound', 'pci_module_missing', 'pci_unregistered'):
                code = stage if stage in ('pci_module_missing', 'pci_unregistered') else stage + '_bar_' + state
                code += '_probe_not_called'
                result = subprocess.run(['busybox', 'sh', '-c', cmd, 'fixture',
                                         self.script.with_name('cvg1-bar.sh').resolve(), self.pci, stage],
                                        capture_output=True, check=True)
                self.assertEqual(result.stderr, b'')
                self.assertEqual(result.stdout, f'CVG1 FAIL {code}\n'.encode())
                self.assertEqual(cvg.driver_failure(result.stdout), code)

    def test_loader_failure_never_reports_probe_or_payload(self):
        init = cvg.quiet_loader(self.script.with_name('cvg1-init.sh').read_bytes()).decode()
        loop = init[init.index('for module in '):init.index('# DRIVER_CHECK')]
        cmd = """
            bb=fixture
            bad=$1
            fixture() {
                if [ "$2" = "./$bad.ko" ]; then echo secret; echo private >&2; return 1; fi
                return 0
            }
            fail() { echo "CVG1 FAIL $1"; exit 1; }
        """ + loop
        for code in cvg.LOAD_CODES:
            result = subprocess.run(['busybox', 'sh', '-c', cmd, 'fixture', code.removeprefix('load_')],
                                    capture_output=True)
            self.assertEqual(result.returncode, 1)
            self.assertEqual(result.stderr, b'')
            self.assertEqual(result.stdout, f'CVG1 FAIL {code}\n'.encode())
            self.assertEqual(cvg.driver_failure(result.stdout), code)
            self.assertIsNone(cvg.driver_failure(result.stdout.rstrip() + b'_probe_not_called\n'))

    def test_child_snapshot_after_pci_probe_failure(self):
        # BusyBox sees only a synthetic slot and a fixed fixture instead of dmesg.
        scripts = ''.join(self.script.with_name('cvg1-' + part + '.sh').read_text()
                          for part in ('driver', 'probe', 'pci', 'bar', 'child'))
        command = scripts + """
            fixture_bb() {
                if [ "$1" = dmesg ]; then
                    echo 'virtio-pci: probe of 0000:00:02.0 failed with error -22 secret'
                else
                    busybox "$@"
                fi
            }
            bb=fixture_bb
            check_driver "$1" "$1" 2>/dev/null || {
                pci_reason 2>/dev/null
                bar_reason 2>/dev/null
                child_reason 2>/dev/null
                probe_reason "$1" 2>/dev/null
                echo "CVG1 FAIL $driver_error"
                exit 1
            }
        """

        def check(stage):
            result = subprocess.run(['busybox', 'sh', '-c', command, 'fixture', self.root],
                                    capture_output=True)
            code = stage + '_probe_not_called'
            self.assertEqual(result.returncode, 1)
            self.assertEqual(result.stderr, b'')
            self.assertEqual(result.stdout, f'CVG1 FAIL {code}\n'.encode())
            self.assertEqual(cvg.driver_failure(result.stdout), code)

        attr = self.root/'module/corevm_cvg1/parameters/probe_code'
        attr.parent.mkdir(parents=True)
        attr.write_text('0\n')
        (self.root/'module/virtio_pci').mkdir()
        (self.pci/'resource').write_text('0x00000000feb00000 0x00000000feb03fff 0x0000000000040200\n')
        link = self.pci/'driver'
        target = link.readlink()
        link.unlink()
        (self.virtio/'driver').unlink()
        gpu = self.virtio/'device'
        stage = 'pci_probe_failed_bar_assigned_'
        check(stage + 'unknown_reg')
        gpu.write_text('secret\n')
        check(stage + 'unknown_reg')
        gpu.write_text('0x1100\n')
        check(stage + 'other_reg')
        gpu.write_text('0x0010\n')
        check(stage + 'gpu_reg')
        extra = self.pci/'virtio8'
        extra.mkdir()
        check(stage + 'many_reg')
        extra.rmdir()
        registration = self.root/'bus/virtio/drivers/corevm_cvg1'
        registration.rmdir()
        check(stage + 'gpu_noreg')
        registration.parent.rmdir()
        check(stage + 'gpu_regunknown')
        registration.mkdir(parents=True)
        # With PCI binding restored, the earlier failure must disappear.
        link.symlink_to(target)
        check('virtio_driver_gpu_reg')
        self.virtio.rename(self.root/'virtio7')
        check('virtio_missing_none_reg')
        link.unlink()
        check(stage + 'none_reg')
        self.assertIsNone(cvg.driver_failure(b'CVG1 FAIL pci_probe_failed_bar_assigned_secret_reg\n'))
