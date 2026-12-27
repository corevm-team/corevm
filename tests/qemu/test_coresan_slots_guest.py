"""Private, synthetic shell fixtures. No guest, network, devices or lab reservation."""
from copy import deepcopy
import hashlib
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import Mock
from uuid import uuid4

import coresan as san
import coresan_slots as pair
import lab


def uid():
    return str(uuid4())


# The shell fixture stands in for the test executable, including its PID.
PROGRAM = r'''
set -eu
test "$1" = --exact
test "${3} ${4} ${5}" = '--ignored --nocapture --test-threads=1'
test -f pair.json
echo private >&2
case "$2" in
  agent::open_guest::guest_coresan_pair_source)
    role=SOURCE
    if test "$(cat mode)" = early; then exit 19; fi
    sed "s/PID_TOKEN/$$/g" records >ready.tmp
    mv ready.tmp ready.json
    for i in {1..100}; do test ! -f release || break; sleep .05; done
    test -f release ;;
  agent::open_guest::guest_coresan_pair_target) role=TARGET_LOCAL_IDENTITY_V1 ;;
  *) exit 99 ;;
esac
printf '\nrunning 1 test\ntest %s ... \n' "$2"
marker="AGENT_PAIR_${role}_OK slots=2"
case "$(cat mode)" in
  old) marker='AGENT_PAIR_TARGET_OK slots=2' ;;
  mixed) echo 'AGENT_PAIR_TARGET_OK slots=2' ;;
  duplicate) echo "$marker" ;;
  stderr) echo "$marker" >&2 ;;
  truncated) marker="${marker%?}" ;;
  missing) marker='' ;;
esac
echo "$marker"
echo ok
printf 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 8 filtered out; finished in 0.02s\n'
if test "$(cat mode)" = failed; then exit 17; fi
'''


class Fixture(san.Guest):
    def __init__(self, path, index, obj, mode):
        super().__init__(index, None, self, lab.shell)
        self.root = '/var/tmp/coresan.abcdefgh'
        self.path = path
        self.node = obj[('source', 'target')[index]]
        self.mode = mode
        for name, text in [('header', 'private'), ('mode', mode), ('service', 'service'), ('fixture', PROGRAM)]:
            (path/name).write_text(text)
        self.hashes = tuple(hashlib.sha256((path/name).read_bytes()).hexdigest() for name in ('service', 'fixture'))
        self.parts = 0

    def run(self, cmd, timeout=15):
        if '\n' in cmd:
            raise AssertionError('Multiline serial command')
        if '>>pair.part' in cmd:
            self.parts += 1
            if self.parts == 2 and self.mode == 'lost':
                return ''
        if 'ln -T' in cmd and self.mode == 'corrupt':
            p = self.path/'pair.part'
            p.write_bytes(b'!' + p.read_bytes()[1:])
        return super().run(cmd, timeout)

    def recv(self, size):
        chunk, self.response = self.response[:37], self.response[37:]
        return chunk

    def sendall(self, line):
        if len(line) >= 4096:
            raise AssertionError('Oversized serial command')
        cmd = line.decode().removesuffix('\r').replace('cd ' + self.root, 'cd .')
        cmd = (cmd.replace('/lab/ld-linux-x86-64.so.2 --library-path /lab /lab/agent-tests', 'bash fixture')
               .replace('/lab/vmm-san', 'service').replace('/lab/agent-tests', 'fixture')
               .replace('</dev/null', '<header'))
        if '/lab/' in cmd or '/dev/' in cmd or '/var/tmp/' in cmd:
            raise AssertionError('Unexpected fixture command')
        result = subprocess.run(['bash', '-c', cmd], cwd=self.path, capture_output=True,
                                timeout=6, text=True)
        if result.stderr or 'private' in result.stdout:
            raise AssertionError('Unexpected serial output')
        if result.returncode:
            raise AssertionError('Bad serial framing')
        self.response = result.stdout.encode()


class PairGuest(unittest.TestCase):
    def setUp(self):
        self.obj = dict(source=uid(), target=uid(), volume=uid(), checkpoint=uid(), data=['ab'*24, 'cd'*24])
        self.records, disks, receipts = [], [], []
        for i, path in enumerate(('probe.raw', 'second.raw')):
            vol = self.obj['volume']
            fid = pair._file_id(vol, path)
            payload = self.obj['data'][i].encode()
            proof = dict(format=1, transport='coresan-uds', node_id=self.obj['source'], client_pid=1234567890,
                         local_instance_id=uid(), session_id=uid(), flush_id=uid(), volume_id=vol,
                         rel_path=path, file_id=str(fid), version=1, writer_epoch=1)
            self.records.append(proof)
            disks.append(pair.LabDisk(2*i, vol, path, fid, payload, 1, 1, proof['flush_id']))
            req = dict(source_node=self.obj['source'], target_node=self.obj['target'],
                       checkpoint_id=self.obj['checkpoint'], volume_id=vol, rel_path=path, file_id=fid)
            manifest = dict(format=1, request=req, version=1, writer_epoch=1, flush_id=proof['flush_id'],
                            size_bytes=4141, chunk_size=4096, chunk_count=2,
                            manifest_sha256=san.manifest_hash(fid, 1, payload))
            receipts.append(dict(receipt_id=uid(), target_epoch=2, target_tick=3, manifest=manifest))
        self.slots = pair.expected_pair(source=self.obj['source'], target=self.obj['target'],
                                        checkpoint=self.obj['checkpoint'], disks=disks,
                                        confirmed=receipts, verified=deepcopy(receipts))
        self.source = san.canonical(self.obj).encode()
        self.target = san.canonical(dict(self.obj, slots=self.slots)).encode()

    def guest(self, index, mode='ok'):
        folder = tempfile.TemporaryDirectory(dir=Path(__file__).parent)
        self.addCleanup(folder.cleanup)
        guest = Fixture(Path(folder.name), index, self.obj, mode)
        (guest.path/'records').write_text(san.canonical(self.records).replace('"client_pid":1234567890', '"client_pid":PID_TOKEN'))
        return guest

    def test_source_ready_release_then_target(self):
        a = self.guest(0)
        opened = pair.start_source(a, a.hashes, self.source)
        try:
            self.assertFalse((a.path/'release').exists())
            for record in self.records:
                record['client_pid'] = int((a.path/'pair.pid').read_text())
            self.assertEqual(opened, self.records)
            pair.finish_source(a)
        finally:
            pair.abort_source(a)
        self.assertEqual((a.path/'pair.exit').read_text().strip(), '0')
        b = self.guest(1)
        pair.check_target(b, b.hashes, self.target)
        self.assertGreater(b.parts, 1)
        self.assertEqual((b.path/'pair.json').read_bytes(), self.target)

    def test_hashes_on_both_nodes_before_upload(self):
        for index, call, doc in ((0, pair.start_source, self.source), (1, pair.check_target, self.target)):
            for name in ('service', 'fixture'):
                guest = self.guest(index)
                (guest.path/name).write_text('changed')
                with self.assertRaises(RuntimeError):
                    call(guest, guest.hashes, doc)
                self.assertEqual(guest.parts, 0)
                self.assertFalse((guest.path/'pair.out').exists())

    def test_lost_or_corrupted_part_never_starts(self):
        for mode in ('lost', 'corrupt'):
            guest = self.guest(1, mode)
            with self.assertRaises(RuntimeError):
                pair.check_target(guest, guest.hashes, self.target)
            self.assertGreater(guest.parts, 1)
            self.assertFalse((guest.path/'pair.json').exists())
            self.assertFalse((guest.path/'pair.out').exists())

    def test_size_bound_no_overwrite(self):
        guest = self.guest(1)
        with self.assertRaises(RuntimeError):
            pair.check_target(guest, guest.hashes, self.target.ljust(32769))
        pair.check_target(guest, guest.hashes, self.target.ljust(32768))
        with self.assertRaises(RuntimeError):
            pair.check_target(guest, guest.hashes, self.target)
        self.assertEqual((guest.path/'pair.json').read_bytes(), self.target.ljust(32768))

    def test_both_roles_require_exact_marker_and_status(self):
        for mode in ('old', 'mixed', 'duplicate', 'truncated', 'missing', 'stderr', 'failed'):
            with self.subTest(mode=mode):
                a, b = self.guest(0, mode), self.guest(1, mode)
                pair.start_source(a, a.hashes, self.source)
                with self.assertRaises(RuntimeError):
                    pair.finish_source(a)
                self.assertTrue((a.path/'pair.exit').is_file())
                with self.assertRaises(RuntimeError):
                    pair.check_target(b, b.hashes, self.target)

    def test_early_failure_and_external_abort(self):
        failed = self.guest(0, 'early')
        with self.assertRaises(RuntimeError):
            pair.start_source(failed, failed.hashes, self.source)
        self.assertEqual((failed.path/'pair.exit').read_text().strip(), '19')
        a = self.guest(0)
        pair.start_source(a, a.hashes, self.source)
        pair.abort_source(a)
        pair.abort_source(a)
        self.assertEqual((a.path/'pair.exit').read_text().strip(), '137')
        self.assertFalse((a.path/'release').exists())

    def test_bad_ready_aborts_owned_child(self):
        for key in ('client_pid', 'rel_path', 'flush_id', 'session_id'):
            guest = self.guest(0)
            records = deepcopy(self.records)
            records[1][key] = 1 if key == 'client_pid' else records[0][key]
            (guest.path/'records').write_text(san.canonical(records).replace('"client_pid":1234567890', '"client_pid":PID_TOKEN'))
            with self.assertRaisesRegex(RuntimeError, 'Invalid CoreSAN pair readiness'):
                pair.start_source(guest, guest.hashes, self.source)
            self.assertEqual((guest.path/'pair.exit').read_text().strip(), '137')
            self.assertFalse((guest.path/'release').exists())

    def test_individually_valid_second_volume_rejected_before_upload(self):
        # Keep VM order and both payloads. Rebuild the entire second binding
        # so the sole disagreement with the guest contract is the volume.
        other = uid()
        self.assertNotEqual(other, self.obj['volume'])
        disks, confirmed = [], []
        for i, volume in enumerate((self.obj['volume'], other)):
            path = ('probe.raw', 'second.raw')[i]
            fid = pair._file_id(volume, path)
            data = self.obj['data'][i].encode()
            proof = self.records[i]
            disks.append(pair.LabDisk(2*i, volume, path, fid, data, proof['version'],
                                      proof['writer_epoch'], proof['flush_id']))
            receipt = deepcopy(self.slots[i]['receipt'])
            manifest = receipt['manifest']
            manifest['request'].update(volume_id=volume, file_id=fid)
            manifest['manifest_sha256'] = san.manifest_hash(fid, proof['version'], data)
            confirmed.append(receipt)

        slots = pair.expected_pair(source=self.obj['source'], target=self.obj['target'],
                                   checkpoint=self.obj['checkpoint'], disks=disks,
                                   confirmed=confirmed, verified=deepcopy(confirmed))
        self.assertEqual(slots[0], self.slots[0])
        self.assertEqual(slots[1]['volume'], other)
        guest = self.guest(1)
        guest.run = Mock(side_effect=AssertionError('Unexpected guest command'))
        document = san.canonical(dict(self.obj, slots=slots)).encode()
        with self.assertRaisesRegex(RuntimeError, '^Invalid CoreSAN pair document$'):
            pair.check_target(guest, guest.hashes, document)
        guest.run.assert_not_called()

    def test_wrong_document_or_role(self):
        guest = self.guest(1)
        bad = deepcopy(self.slots)
        bad[1]['receipt']['manifest']['request']['file_id'] = bad[0]['file_id']
        for obj in (self.obj, dict(self.obj, slots=self.slots[::-1]), dict(self.obj, slots=bad),
                    dict(self.obj, slots=self.slots, data=self.obj['data'][::-1]),
                    dict(self.obj, slots=self.slots, data=['ab'*24]*2)):
            with self.assertRaises(RuntimeError):
                pair.check_target(guest, guest.hashes, san.canonical(obj).encode())
        with self.assertRaises(RuntimeError):
            pair.start_source(guest, guest.hashes, self.source)
        self.assertEqual(guest.parts, 0)
