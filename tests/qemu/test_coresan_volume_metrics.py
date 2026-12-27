"""No archived run is needed for the proposed digest fields."""
from copy import deepcopy
import hashlib
import unittest

from coresan_volume_metrics import verify_volume_digests


def digest(value):
    return hashlib.sha256(value.encode('ascii')).hexdigest()


class VolumeDigests(unittest.TestCase):
    def setUp(self):
        self.volumes = [digest(c*8+'-0000-4000-8000-000000000001') for c in 'ab']
        self.files = [digest('2040367665733755826'), digest('4361755795312695679')]
        self.rows = [dict(event='phase', status='passed', phase=phase, node=node, slots=[0, 2],
                          volume_digests=self.volumes.copy(), file_id_digests=self.files.copy())
                     for phase, node in [('open_proof', 'node1'), ('uds_target', 'node2')]]

    def check(self, rows):
        verify_volume_digests(rows, volumes=self.volumes, files=self.files)

    def test_exact(self):
        self.check([self.rows[0], dict(phase='restart_quorum'), self.rows[1]])

    def test_missing_duplicate_reordered_or_misplaced(self):
        a, b = self.rows
        for rows in ([a], [b], [b, a], [a, a, b], [a, b, b], [a, dict(a, phase='other'), b]):
            with self.assertRaises(ValueError):
                self.check(rows)

    def test_bad_either_side_or_both(self):
        for key in ('slots', 'volume_digests', 'file_id_digests'):
            a, b = self.rows[0][key]
            for bad in (None, [a], [a, a], [b, a], [a, b, a], [a, digest('other')], [False, 2]):
                for sides in ((0,), (1,), (0, 1)):
                    rows = deepcopy(self.rows)
                    for i in sides:
                        if bad is None:
                            del rows[i][key]
                        else:
                            rows[i][key] = bad
                    with self.subTest(key=key, sides=sides, bad=bad), self.assertRaises(ValueError):
                        self.check(rows)

    def test_matching_but_ambiguous_pins(self):
        for pins in (self.volumes, self.files):
            before = pins.copy()
            for bad in ([pins[0]]*2, ['x'*64, pins[1]], self.volumes[:1]+self.files[1:]):
                pins[:] = bad
                for row in self.rows:
                    row.update(volume_digests=self.volumes.copy(), file_id_digests=self.files.copy())
                with self.assertRaises(ValueError):
                    self.check(self.rows)
                pins[:] = before
