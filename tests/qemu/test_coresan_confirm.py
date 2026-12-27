"""Synthetic documents and private shell fixtures only."""
import base64
from copy import deepcopy
from dataclasses import replace
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock

import coresan as san
from coresan_confirm import confirm_once
from coresan_slots import expected_pair
from test_coresan_slots import fixture, uid


class ConfirmOnce(unittest.TestCase):
    def setUp(self):
        args = fixture()
        self.source = args.pop('source')
        self.pair = args.pop('confirmed')
        args.pop('verified')
        self.args = args
        for i, path in enumerate(('probe.raw', 'second.raw')):
            disk = args['disks'][i]
            fid = san.file_id(disk.volume, path)
            data = (b'ab', b'cd')[i]*24
            args['disks'][i] = replace(disk, rel_path=path, file_id=fid, data=data)
            manifest = self.pair[i]['manifest']
            manifest['request'].update(rel_path=path, file_id=fid)
            manifest.update(size_bytes=4141, manifest_sha256=san.manifest_hash(fid, disk.version, data))
        self.raw = san.canonical(self.pair).encode()
        self.guest = SimpleNamespace(index=0, name='node1', node=self.source,
                                     root='/var/tmp/coresan.abcdefgh', run=Mock())

    def read(self, raw):
        self.guest.run.return_value = base64.b64encode(raw).decode()
        return confirm_once(self.guest, **self.args)

    def test_complete_ordered_pair(self):
        confirmed = self.read(self.raw.ljust(8192))
        self.assertEqual(self.pair, confirmed)
        self.guest.run.assert_called_once()
        result = expected_pair(source=self.source, **self.args, confirmed=confirmed,
                               verified=deepcopy(self.pair))
        self.assertEqual([x['slot'] for x in result], [0, 2])

    def test_preflight_before_gate(self):
        bad = [self.args['disks'][::-1], self.args['disks'][:1]]
        a, b = self.args['disks']
        for fields in (dict(volume=uid()), dict(data=a.data), dict(flush_id=a.flush_id), dict(slot=True)):
            bad.append([a, replace(b, **fields)])
        for disks in bad:
            with self.assertRaises(RuntimeError):
                confirm_once(self.guest, **dict(self.args, disks=disks))
        self.guest.index = 1
        with self.assertRaises(RuntimeError):
            self.read(self.raw)
        self.guest.run.assert_not_called()

    def test_exactly_one_bounded_document(self):
        for raw in (b'', b'{}', b'null', self.raw[:-1], self.raw + b'{}', self.raw + self.raw,
                    self.raw.ljust(8193), self.raw+b'private', b'\xff',
                    self.raw.replace(b'"format":1', b'"format":1,"format":1', 1),
                    self.raw.replace(b'"format":1', b'"format":true', 1)):
            with self.assertRaisesRegex(RuntimeError, '^Invalid CoreSAN CONFIRM response pair$'):
                self.read(raw)
        for text in ('!', 'frame '+base64.b64encode(self.raw).decode(), 'A'*12000):
            self.guest.run.return_value = text
            with self.assertRaises(RuntimeError):
                confirm_once(self.guest, **self.args)

    def test_no_partial_or_reordered_result(self):
        for entries in (self.pair[::-1], self.pair[:1], self.pair*2, [self.pair[0], None]):
            with self.assertRaises(RuntimeError):
                self.read(san.canonical(entries).encode())
        for field in ('checkpoint_id', 'source_node', 'target_node', 'volume_id', 'file_id', 'rel_path',
                      'flush_id', 'receipt_id', 'manifest_sha256', 'size_bytes', 'version', 'writer_epoch'):
            entries = deepcopy(self.pair)
            for record in (entries[1], entries[1]['manifest'], entries[1]['manifest']['request']):
                if field in record:
                    record[field] = entries[0][field] if field == 'receipt_id' else uid()
                    break
            with self.subTest(field=field), self.assertRaises(RuntimeError):
                self.read(san.canonical(entries).encode())

    def test_real_gate_once_without_release(self):
        for mode in ('ok', 'stale', 'aborted', 'exit', 'oversize', 'timeout', 'link', 'bad'):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory(dir=Path(__file__).parent) as tmp:
                root = Path(tmp)
                (root/'ready.json').touch()
                (root/'reply').write_bytes(dict(oversize=self.raw.ljust(8193), bad=b'[]').get(mode, self.raw))
                if mode == 'stale':
                    (root/'confirmed.json').write_bytes(self.raw)
                if mode == 'aborted':
                    (root/'pair.abort').touch()

                def run(cmd, timeout):
                    self.assertLess(len(cmd.encode())+256, 4096)
                    self.assertEqual(timeout, 26)
                    # Replace the wait with a synthetic writer that observes the gate.
                    publish = dict(timeout=':', link='ln -s reply confirmed.json',
                                   exit='touch pair.exit').get(mode, 'mv reply confirmed.json')
                    script = cmd.replace('sleep .1', f'test -d confirm.go || exit 1; {publish}')
                    proc = subprocess.run(['bash', '-c', script], cwd=root, capture_output=True, timeout=3)
                    if proc.returncode:
                        raise RuntimeError('Private guest command failed')
                    return proc.stdout.decode()

                self.guest.run = run
                if mode == 'ok':
                    self.assertEqual(confirm_once(self.guest, **self.args), self.pair)
                else:
                    with self.assertRaises(RuntimeError):
                        confirm_once(self.guest, **self.args)
                self.assertEqual((root/'confirm.go').is_dir(), mode not in ('stale', 'aborted'))
                if mode not in ('stale', 'aborted'):
                    (root/'confirmed.json').unlink(missing_ok=True)
                    with self.assertRaises(RuntimeError):
                        confirm_once(self.guest, **self.args)
                self.assertFalse((root/'release').exists())
