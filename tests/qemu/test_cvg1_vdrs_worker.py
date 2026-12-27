"""Full dedicated worker stderr, including the launch record."""
import unittest

from cvg1_vdrs_log import worker_account
from test_cvg1_vdrs_log import LOG, PIN


class WorkerLog(unittest.TestCase):
    def test_header_binding(self):
        pins = dict(PIN, adapter='pci:0000:01:00.0')
        header = b'Vulkan adapter=pci:0000:01:00.0 sessions=1 pool_bytes=32800\n'
        self.assertEqual(worker_account(header + LOG, **pins), (10, 15, 15))
        for bad in (b'', header * 2, header.replace(b'sessions=1', b'sessions=2'),
                    header.replace(b'32800', b'65536'), header.replace(b'01:', b'02:'),
                    header.replace(b'sessions=1', b'sessions=1 percent=25'),
                    header + b'vgpu_release percent=25 limit_bytes=16777216\n'):
            with self.subTest(header=bad), self.assertRaises(ValueError):
                worker_account(bad + LOG, **pins)
