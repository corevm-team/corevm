"""Offline two-volume contract, including internally consistent wrong evidence."""
from copy import deepcopy
from dataclasses import replace
import unittest
from unittest.mock import patch

import coresan as san
from coresan_volumes import Binding, VolumePair
from test_coresan_slots import fixture

A = 'aaaaaaaa-0000-4000-8000-000000000001'
B = 'bbbbbbbb-0000-4000-8000-000000000001'


def evidence(volumes=(A, B), paths=('probe.raw', 'second.raw'), lengths=(48, 48)):
    args = fixture()
    for i, (volume, path, length) in enumerate(zip(volumes, paths, lengths)):
        disk = replace(args['disks'][i], volume=volume, rel_path=path, data=bytes([97+i])*length,
                       file_id=san.file_id(volume, path))
        args['disks'][i] = disk
        manifest = args['confirmed'][i]['manifest']
        manifest['request'].update(volume_id=volume, rel_path=path, file_id=disk.file_id)
        manifest.update(size_bytes=4093+length,
                        manifest_sha256=san.manifest_hash(disk.file_id, disk.version, disk.data))
    args['verified'] = deepcopy(args['confirmed'])
    return args


class VolumeContract(unittest.TestCase):
    def test_pinned_before_responses(self):
        volumes = [A, B]
        pair = VolumePair(volumes)
        volumes.reverse()
        self.assertEqual(pair.bindings, (Binding(0, A, 'probe.raw', 2040367665733755826, 4141),
                                         Binding(2, B, 'second.raw', 4361755795312695679, 4141)))
        slots = pair.checked_pair(**evidence())
        self.assertEqual([(s['slot'], s['volume'], s['size_bytes']) for s in slots],
                         [(0, A, 4141), (2, B, 4141)])

    def test_invalid_inventory(self):
        for bad in ([A], [A, B, A], (A, B), [A, A], [A, B.upper()], [A, B.replace('-', '')],
                    [A, '00000000-0000-0000-0000-000000000000'], [A, None], ['bad', B]):
            with self.subTest(bad=bad), self.assertRaises(RuntimeError):
                VolumePair(bad)
        with patch.object(san, 'file_id', return_value=7), self.assertRaises(RuntimeError):
            VolumePair([A, B])

    def test_consistent_wrong_source_and_replies(self):
        pair = VolumePair([A, B])
        for args in (evidence((B, A)), evidence((A, A)), evidence((A, B.replace('b', 'c'))),
                     evidence(paths=('second.raw', 'probe.raw')), evidence(lengths=(48, 47))):
            with self.assertRaisesRegex(RuntimeError, 'pinned CoreSAN inventory'):
                pair.checked_pair(**args)

    def test_incomplete_or_reordered(self):
        pair = VolumePair([A, B])
        for key in ('disks', 'confirmed', 'verified'):
            for indices in ((0,), (0, 0), (1, 0), (0, 1, 1)):
                args = evidence()
                args[key] = [args[key][i] for i in indices]
                with self.subTest(key=key, indices=indices), self.assertRaises(RuntimeError):
                    pair.checked_pair(**args)

    def test_wrong_second_file_despite_agreeing_replies(self):
        args = evidence()
        for key in ('confirmed', 'verified'):
            args[key][1]['manifest']['request']['file_id'] = args['disks'][0].file_id
        with self.assertRaises(RuntimeError):
            VolumePair([A, B]).checked_pair(**args)


class OpenEvidence(unittest.TestCase):
    def test_target_requires_actual_ordered_open_ids(self):
        import base64
        from unittest.mock import Mock
        from coresan_slots import opened_identities

        inventory = VolumePair([A, B])
        guest = Mock(index=1, root='/var/tmp/coresan.abcdefgh')
        guest.name = 'node2'
        expected = [[d.volume, d.file_id] for d in inventory.bindings]
        first, second = expected
        guest.run.return_value = base64.b64encode(san.canonical(expected).encode()).decode()
        self.assertEqual(opened_identities(guest, inventory),
                         ([A, B], [first[1], second[1]]))
        for bad in ([], [first], expected[::-1], [first, first], [first, [B, first[1]]],
                    [first, [A, second[1]]], [first, [B, str(second[1])]]):
            guest.run.return_value = base64.b64encode(san.canonical(bad).encode()).decode()
            with self.subTest(bad=bad), self.assertRaises(RuntimeError):
                opened_identities(guest, inventory)
