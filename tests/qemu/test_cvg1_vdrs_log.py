import unittest

from cvg1_vdrs_log import account

# Synthetic single session in the GPU socket fixture's format.
PIN = dict(vm=1, vm_generation=42, pool_bytes=32800, exit_code=0)
LINES = [
    f'vgpu_vdrs seq={i} event={event} vm=1 vm_generation=42 generation=1 active={active} '
    f'runnable={ready} gpu_ns={ns} used_bytes={used} pool_used_bytes={used} pool_bytes=32800\n'.encode()
    for i, (event, active, ready, ns, used) in enumerate([
        ('open', 1, 0, 0, 0), ('dispatch', 1, 1, 0, 32800), ('complete', 1, 0, 10, 0),
        ('dispatch', 1, 1, 10, 32800), ('complete', 1, 1, 25, 0),
        ('dispatch', 1, 1, 25, 32800), ('complete', 1, 0, 40, 0), ('finish', 0, 0, 40, 0)
    ], 1)]
LINES.append(b'vgpu_delivery vm=1 generation=1 delivered=3 credit_waits=1 reason=eof vm_generation=42\n')
LOG = b''.join(LINES)


class Accounting(unittest.TestCase):
    def test_delivery_after_finish(self):
        self.assertEqual(account(LOG, **PIN), (10, 15, 15))
        with self.assertRaises(ValueError):
            account(b''.join(LINES[:7] + LINES[7:][::-1]), **PIN)

    def test_external_pins(self):
        for key in PIN:
            with self.assertRaises(ValueError):
                account(LOG, **{**PIN, key: PIN[key]+1})

    def test_complete_stream(self):
        for line in LINES:
            for replacement in (b'', line+line):
                with self.assertRaises(ValueError):
                    account(LOG.replace(line, replacement), **PIN)

    def test_contradictions(self):
        for old, new in [(b'gpu_ns=25', b'gpu_ns=9'), (b'delivered=3', b'delivered=2'),
                         (b'active=0', b'active=1'), (b'pool_used_bytes=0', b'pool_used_bytes=1'),
                         (b'event=finish', b'event=complete'), (b'vm_generation=42', b'vm_generation=43'),
                         (b'used_bytes=32800', b'used_bytes=0'), (b'gpu_ns=40', b'percent=25')]:
            with self.assertRaises(ValueError):
                account(LOG.replace(old, new), **PIN)

    def test_static(self):
        static = b'vgpu_release percent=25 limit_bytes=16777216 gpu_ns=6528\n'
        for data in (static, LOG + static, LOG[:-1]):
            with self.assertRaises(ValueError):
                account(data, **PIN)
