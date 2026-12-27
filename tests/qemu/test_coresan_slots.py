"""Synthetic source and target evidence only. No guest or live API."""
from copy import deepcopy
from dataclasses import replace
import hashlib
import unittest
from uuid import uuid4

import coresan as san
from coresan_slots import LabDisk, expected_pair


def uid():
    return str(uuid4())


def fixture():
    source, target, checkpoint = uid(), uid(), uid()
    volume = '00000000-0000-4000-8000-000000000001'
    disks = [LabDisk(0, volume, 'disk-a.raw', 5623594418815069503, b'first', 1, 7, uid()),
             LabDisk(2, volume, 'disk-b.raw', 5542226808023623848, b'second', 3, 9, uid())]
    confirmed = []
    for disk in disks:
        request = dict(source_node=source, target_node=target, checkpoint_id=checkpoint,
                       volume_id=volume, file_id=disk.file_id, rel_path=disk.rel_path)
        manifest = dict(format=1, request=request, flush_id=disk.flush_id, version=disk.version,
                        writer_epoch=disk.writer_epoch, chunk_size=4096, chunk_count=2,
                        size_bytes=4093 + len(disk.data),
                        manifest_sha256=san.manifest_hash(disk.file_id, disk.version, disk.data))
        confirmed.append(dict(receipt_id=uid(), target_epoch=4, target_tick=11, manifest=manifest))
    return dict(source=source, target=target, checkpoint=checkpoint, disks=disks,
                confirmed=confirmed, verified=deepcopy(confirmed))


class CoreSanSlots(unittest.TestCase):
    def test_sparse_order_and_detached_inputs(self):
        args = fixture()
        original = deepcopy(args)
        result = expected_pair(**args)
        self.assertEqual(args, original)
        self.assertEqual([item['slot'] for item in result], [0, 2])
        for item, disk, receipt in zip(result, args['disks'], args['confirmed']):
            self.assertEqual(item, dict(slot=disk.slot, source=args['source'], target=args['target'],
                                        checkpoint=args['checkpoint'], volume=disk.volume,
                                        file_id=disk.file_id, rel_path=disk.rel_path,
                                        size_bytes=4093 + len(disk.data), receipt=receipt))
        result[1]['receipt']['manifest'].clear()
        self.assertEqual(args, original)
        self.assertEqual(result[0]['receipt'], original['confirmed'][0])

    def test_missing_extra_or_swapped(self):
        for key in ('disks', 'confirmed', 'verified'):
            for indices in ((0,), (0, 1, 1), (1, 0)):
                with self.subTest(key=key, indices=indices), self.assertRaises(RuntimeError):
                    args = fixture()
                    args[key] = [args[key][i] for i in indices]
                    expected_pair(**args)
        args = fixture()
        for key in ('confirmed', 'verified'):
            args[key].reverse()
        with self.assertRaises(RuntimeError):
            expected_pair(**args)

    def test_matching_target_responses_with_wrong_second_binding(self):
        for field, value in dict(source_node=uid(), target_node=uid(), checkpoint_id=uid(),
                                 volume_id=uid(), file_id=4, rel_path='disk-a.raw',
                                 version=2, writer_epoch=10, flush_id=uid(), size_bytes=4098,
                                 manifest_sha256='0'*64, chunk_count=1, format=True).items():
            args = fixture()
            for key in ('confirmed', 'verified'):
                manifest = args[key][1]['manifest']
                record = manifest['request'] if field in manifest['request'] else manifest
                record[field] = value
            with self.subTest(field=field), self.assertRaises(RuntimeError):
                expected_pair(**args)

    def test_current_source_independent_of_receipt(self):
        for change in (dict(slot=1), dict(slot=2.0), dict(file_id=1), dict(rel_path='../disk-b.raw'),
                       dict(data=b'other!'), dict(data=b'abc'), dict(data=bytes(4100)),
                       dict(flush_id=uid()), dict(writer_epoch=0), dict(version=True)):
            args = fixture()
            args['disks'][1] = replace(args['disks'][1], **change)
            with self.subTest(field=list(change)), self.assertRaises(RuntimeError):
                expected_pair(**args)

    def test_second_target_confirmation_changed_or_incomplete(self):
        for key in ('receipt_id', 'target_tick', 'target_epoch', 'manifest'):
            args = fixture()
            del args['confirmed'][1][key]
            with self.subTest(missing=key), self.assertRaises(RuntimeError):
                expected_pair(**args)
        for key, value in [('receipt_id', uid()), ('target_tick', 12), ('target_epoch', 5)]:
            args = fixture()
            args['verified'][1][key] = value
            with self.subTest(changed=key), self.assertRaises(RuntimeError):
                expected_pair(**args)

    def test_same_path_rejected_even_for_distinct_volumes_and_ids(self):
        args = fixture()
        a, b = args['disks']
        volume = uid()
        digest = hashlib.sha256(f'{volume}/{a.rel_path}'.encode()).digest()
        fid = int.from_bytes(digest[:8], 'little') & ((1 << 63) - 1)
        args['disks'][1] = replace(b, volume=volume, rel_path=a.rel_path, file_id=fid)
        manifest = args['confirmed'][1]['manifest']
        manifest['request'].update(volume_id=volume, rel_path=a.rel_path, file_id=fid)
        manifest['manifest_sha256'] = san.manifest_hash(fid, b.version, b.data)
        args['verified'] = deepcopy(args['confirmed'])
        with self.assertRaisesRegex(RuntimeError, 'Duplicate CoreSAN evidence'):
            expected_pair(**args)

    def test_reuse_rejected_even_with_matching_source_and_target(self):
        for reuse in ('flush', 'receipt', 'image'):
            args = fixture()
            a, b = args['disks']
            first, second = args['confirmed']
            if reuse == 'flush':
                args['disks'][1] = replace(b, flush_id=a.flush_id)
                second['manifest']['flush_id'] = a.flush_id
            elif reuse == 'receipt':
                second['receipt_id'] = first['receipt_id']
            else:
                args['disks'][1] = replace(a, slot=2, flush_id=b.flush_id)
                second['manifest'] = dict(first['manifest'], flush_id=b.flush_id)
            args['verified'] = deepcopy(args['confirmed'])
            with self.subTest(reuse=reuse), self.assertRaises(RuntimeError):
                expected_pair(**args)
