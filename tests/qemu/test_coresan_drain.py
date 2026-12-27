"""Synthetic source OPEN snapshots. No cluster, files or live credentials."""
from copy import deepcopy
from dataclasses import replace
import unittest

from coresan_drain import after_drain
from coresan_slots import expected_pair
from test_coresan_slots import fixture, uid


class DrainPair(unittest.TestCase):
    def setUp(self):
        self.lab = fixture()
        self.before = [
            dict(format=1, transport='coresan-uds', client_pid=123, node_id=self.lab['source'],
                 volume_id=d.volume, rel_path=d.rel_path, file_id=str(d.file_id),
                 version=d.version, writer_epoch=d.writer_epoch, flush_id=d.flush_id,
                 session_id=uid(), local_instance_id=uid()) for d in self.lab['disks']]
        self.after = [dict(p, flush_id=uid()) for p in self.before]
        self.args = dict(source=self.lab['source'], pid=123, disks=self.lab['disks'],
                         before=self.before, after=self.after)

    def test_only_new_pins_match_updated_receipts(self):
        original = deepcopy(self.args)
        pins = after_drain(**self.args)
        self.assertEqual(self.args, original)
        self.assertEqual(pins, [replace(d, flush_id=p['flush_id'])
                                for d, p in zip(self.lab['disks'], self.after)])
        with self.assertRaises(RuntimeError):
            expected_pair(**dict(self.lab, disks=pins))
        for replies in (self.lab['confirmed'], self.lab['verified']):
            for reply, pin in zip(replies, pins):
                reply['manifest']['flush_id'] = pin.flush_id
        self.assertEqual([x['slot'] for x in expected_pair(**dict(self.lab, disks=pins))], [0, 2])

    def test_nondecreasing_version(self):
        self.after[1]['version'] += 1
        self.assertEqual(after_drain(**self.args)[1].version, self.after[1]['version'])
        self.after[1]['version'] -= 2
        with self.assertRaises(RuntimeError):
            after_drain(**self.args)

    def test_changed_session_instance_pid_or_writer(self):
        for key, value in [('session_id', uid()), ('local_instance_id', uid()),
                           ('client_pid', 124), ('writer_epoch', 11), ('node_id', uid())]:
            with self.subTest(key=key), self.assertRaises(RuntimeError):
                after_drain(**dict(self.args, after=[self.after[0], dict(self.after[1], **{key: value})]))

    def test_stale_cross_slot_or_duplicate_flush(self):
        for old in (self.before[1], self.before[0], self.after[0]):
            with self.assertRaises(RuntimeError):
                self.after[1]['flush_id'] = old['flush_id']
                after_drain(**self.args)

    def test_swapped_before_after_or_both(self):
        for keys in [('before',), ('after',), ('before', 'after')]:
            with self.subTest(keys=keys), self.assertRaises(RuntimeError):
                after_drain(**dict(self.args, **{k: self.args[k][::-1] for k in keys}))

    def test_jointly_changed_source_evidence(self):
        for row in (self.before[1], self.after[1]):
            row['file_id'] = self.before[0]['file_id']
        with self.assertRaises(RuntimeError):
            after_drain(**self.args)
