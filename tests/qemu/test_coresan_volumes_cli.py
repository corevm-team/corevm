"""Argument parsing only. No metrics stream or lab reservation."""
import unittest
from unittest.mock import Mock, patch

import lab


class VolumeArguments(unittest.TestCase):
    def test_invalid_volumes_stop_before_measurements_and_lock(self):
        base = ['lab', '--coresan', 'san', '--restart-target', '--coresan-agent', 'agent']
        a, b = ('aaaaaaaa-0000-4000-8000-000000000001', 'bbbbbbbb-0000-4000-8000-000000000001')
        pair = ['--coresan-pair']
        option = ['--coresan-volumes', a, b]
        for extra in (pair + option[:1], pair + option[:2], pair + option + [a],
                      pair + option * 2, option, pair + option[:2] + [a]):
            lock = Mock(side_effect=AssertionError('unexpected reservation'))
            with self.subTest(extra=extra), patch('sys.argv', base + extra), patch('sys.stderr'), \
                    patch.dict(lab.qemu, cluster_lock=lock), \
                    patch.object(lab.iso_metrics, 'measurements', side_effect=AssertionError('unexpected run')) as run:
                with self.assertRaises(SystemExit) as exc:
                    lab.main()
                self.assertEqual(exc.exception.code, 2)
                run.assert_not_called()
                lock.assert_not_called()
