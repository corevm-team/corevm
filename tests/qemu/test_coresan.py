"""Contract checks only. No replacement storage, network or VM."""
from contextlib import ExitStack, redirect_stdout
import copy
import hashlib
import io
import json
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch
import uuid

import coresan as san
import iso_metrics


class Replication(unittest.TestCase):
    def setUp(self):
        self.log = io.StringIO()
        self.enterContext(redirect_stdout(self.log))
        self.volume = str(uuid.uuid4())
        self.a, self.b = self.guests = [
            SimpleNamespace(index=i, name=san.NODES[i], node=str(uuid.uuid4()), vm=Mock(),
                            root='/var/tmp/coresan.abcdefgh', run=Mock()) for i in range(2)]
        self.payload = b'across-boundary' + b'a' * 32
        self.events = []
        self.proof = dict(format=1, transport='coresan-uds', client_pid=123,
                          node_id=self.a.node, volume_id=self.volume,
                          rel_path='probe.raw', file_id=str(san.file_id(self.volume)), version=1,
                          writer_epoch=9, session_id=str(uuid.uuid4()), local_instance_id=str(uuid.uuid4()),
                          flush_id=str(uuid.uuid4()))
        self.change = self.verified_change = lambda body: None
        self.source_bytes = self.target_bytes = self.payload
        self.a.io = Mock(side_effect=self.write)
        self.b.io = Mock(side_effect=self.read)
        self.a.api = self.source
        self.b.api = self.target
        self.a.release = Mock(side_effect=lambda: self.events.append('close'))
        self.enterContext(patch.object(san.secrets, 'token_hex', side_effect=lambda n: 'a' * (2*n)))

    def write(self, volume, data):
        self.assertEqual((volume, data), (self.volume, self.payload))
        self.events.append('write')
        return 123, self.source_bytes

    def read(self, volume):
        self.assertEqual(volume, self.volume)
        self.events.append('read')
        return 222, self.target_bytes

    def source(self, path, body=None, retry=False):
        if body is None:
            self.assertEqual(path, san.API + 'open-disks/' + self.volume + '/' + str(san.file_id(self.volume)))
            iso_metrics.http_status(200)
            self.events.append('open-proof')
            return copy.deepcopy(self.proof)
        self.assertEqual(path, san.API + 'confirm')
        self.assertTrue(retry)
        self.events.append('confirm')
        if self.events.count('confirm') == 1:
            iso_metrics.http_status(409)
            self.request = body.copy()
            return None
        iso_metrics.http_status(200)
        self.assertEqual(body, self.request)
        self.assertIs(type(body['file_id']), int)
        manifest = dict(format=1, request=body.copy(), version=1, writer_epoch=9,
                        flush_id=self.proof['flush_id'], size_bytes=4140, chunk_size=4096,
                        chunk_count=2, manifest_sha256=san.manifest_hash(body['file_id'], 1, self.payload))
        receipt = dict(manifest=manifest, receipt_id=str(uuid.uuid4()), target_epoch=0, target_tick=0)
        self.change(receipt)
        return receipt

    def target(self, path, receipt):
        self.assertEqual(path, san.API+'verify')
        iso_metrics.http_status(200)
        self.events.append('verify')
        result = copy.deepcopy(receipt)
        self.verified_change(result)
        return result

    def exercise(self):
        with patch.object(san.time, 'sleep'):
            san.replicate(self.guests, self.volume)

    def test_confirm_verify_close_then_read(self):
        self.exercise()
        self.assertEqual(self.events, ['write', 'open-proof', 'confirm', 'confirm', 'verify',
                                       'open-proof', 'close', 'read'])
        self.assertIn(hashlib.sha256(self.payload).hexdigest(), self.log.getvalue())
        self.assertNotIn(self.proof['session_id'], self.log.getvalue())

    def test_identity_conflicts_block_target_open(self):
        for key, bad in [('transport', 'file'), ('version', True), ('node_id', self.b.node),
                         ('volume_id', 'other'), ('file_id', int(self.proof['file_id'])),
                         ('client_pid', 124), ('rel_path', 'other'), ('session_id', ''),
                         ('writer_epoch', -1), ('local_instance_id', 'unknown')]:
            with self.subTest(key=key), patch.dict(self.proof, {key: bad}):
                with self.assertRaises((ValueError, RuntimeError)):
                    self.exercise()
        self.b.io.assert_not_called()
        self.assertEqual(self.a.release.call_count, 10)

    def test_manifest_binds_checkpoint_and_exact_bytes(self):
        for change in [dict(chunk_count=1), dict(size_bytes=4141), dict(version=2),
                       dict(writer_epoch=0), dict(flush_id=str(uuid.uuid4())),
                       dict(manifest_sha256='0'*64), dict(format=True),
                       dict(request=dict(checkpoint_id='other'))]:
            self.events.clear()
            self.change = lambda r: r['manifest'].update(change)
            with self.subTest(change=change), self.assertRaises(RuntimeError):
                self.exercise()
            self.assertNotIn('verify', self.events)
            self.assertEqual(self.events[-1], 'close')
        self.b.io.assert_not_called()

    def test_lost_or_changed_receipt_never_opens_target(self):
        for change in [dict(target_tick=1), dict(receipt_id=str(uuid.uuid4())), dict(extra=1)]:
            self.events.clear()
            self.verified_change = lambda r: r.update(change)
            with self.assertRaisesRegex(RuntimeError, 'receipt'):
                self.exercise()
        self.events.clear()
        self.b.api = Mock(side_effect=TimeoutError)
        with self.assertRaises(TimeoutError):
            self.exercise()
        self.b.io.assert_not_called()
        self.assertEqual(self.events[-1], 'close')

    def test_flush_changed_between_confirm_and_close(self):
        self.verified_change = lambda r: self.proof.update(flush_id=str(uuid.uuid4()))
        with self.assertRaisesRegex(RuntimeError, 'FLUSH changed'):
            self.exercise()
        self.b.io.assert_not_called()

    def test_target_corruption(self):
        self.target_bytes = bytes(47)
        with self.assertRaisesRegex(RuntimeError, 'Target readback'):
            self.exercise()
        self.assertNotIn('verified', self.log.getvalue())

    def test_qmp_restores_on_down_command_or_probe_failure(self):
        for responses in ([TimeoutError(), {}], [{}, {}]):
            send = Mock(side_effect=responses)
            self.a.run.side_effect = ['HTTP=200RC=0', 'HTTP=200RC=0', 'HTTP=200RC=0']
            with patch.object(san, 'quorum') as quorum, self.assertRaises((TimeoutError, RuntimeError)):
                san.interrupt_link(self.guests, send)
            self.assertEqual([c.kwargs['up'] for c in send.call_args_list], [False, True])
            quorum.assert_called_once()

    def test_http_failure_does_not_prove_disconnection(self):
        def probe(script):
            subprocess.run(['bash', '-n'], input=script, text=True, check=True)
            return 'HTTP=503RC=0' if '= 0 && break' in script else 'HTTP=200RC=0'
        self.a.run.side_effect = probe
        command = Mock()
        with patch.object(san, 'quorum') as quorum, self.assertRaises(RuntimeError):
            san.interrupt_link(self.guests, command)
        self.assertEqual([c.kwargs['up'] for c in command.call_args_list], [False, True])
        quorum.assert_called_once()

    def test_exactly_one_private_link(self):
        for i in (0, 1):
            args = san.network(Path('fixture'), i)
            self.assertIn('addr.type=unix,addr.path=fixture/san-lan', args[1])
            self.assertIn('server=off' if i else 'server=on', args[1])
            self.assertIn('id=sanport', args[3])
            self.assertEqual(len(args), 4)

    def test_guest_commands_parse_without_execution(self):
        def command(console, script, timeout):
            subprocess.run(['bash', '-n'], input=f'( {script} ); echo LAB-END-$?', text=True, check=True)
            if 'mktemp' in script:
                return '/var/tmp/coresan.abcdefgh'
            if 'cat io.out' in script:
                return f'IO {san.file_id(self.volume)} 123 {self.payload.hex()}'
            return ''
        guest = san.Guest(0, Mock(), Mock(), command)
        with ExitStack() as stack, patch.object(guest, 'api', return_value=dict(
                running=True, hostname='node1', node_id=self.a.node)):
            guest.start('f'*64, stack)
            self.assertEqual(guest.io(self.volume, self.payload), (123, self.payload))
            guest.release()

    def record(self, link=False, stop_error=False):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.path = root / 'simulated.jsonl'
        args = SimpleNamespace(coresan=True, accel='kvm', interrupt_link=link, metrics=self.path,
                               no_slirp=False, diagnose_network=False)
        with iso_metrics.measurements(args):
            for name in ('lock', 'setup'):
                with iso_metrics.phase(name):
                    pass
            with iso_metrics.GuestStack():
                with iso_metrics.phase('coresan_payload'):
                    iso_metrics.identify(Path(__file__), 'san_sha256')
                for name in ('launch', 'coresan_start', 'coresan_join', 'coresan_volume'):
                    for node in ([None] if name == 'coresan_join' else san.NODES):
                        with iso_metrics.phase(name, node):
                            for code in {'coresan_start': [200], 'coresan_volume': [200, 201],
                                         'coresan_join': [201, 201] + [200]*4}.get(name, []):
                                iso_metrics.http_status(code)
                with iso_metrics.phase('coresan_empty_source', 'node1'):
                    iso_metrics.http_status(200)
                try:
                    self.exercise()
                    if link:
                        def quorum(guests):
                            for guest in guests:
                                iso_metrics.http_status(200)
                                iso_metrics.http_status(200)
                        with patch.object(san, 'quorum', quorum), patch.object(san.time, 'sleep'):
                            san.interrupt_link(self.guests, Mock())
                finally:
                    with iso_metrics.phase('coresan_stop', 'node2'):
                        if stop_error:
                            raise RuntimeError('private-service-output')
                    with iso_metrics.phase('coresan_stop', 'node1'):
                        pass

    def rows(self):
        return [json.loads(row) for row in self.path.read_text().splitlines()]

    def rejected(self, phase, node, **kwargs):
        with self.assertRaises((RuntimeError, OSError)):
            self.record(**kwargs)
        rows = self.rows()
        self.assertEqual(rows[-1]['status'], 'failed')
        error = rows[-1]['failure']
        self.assertEqual((error['phase'], error['node']), (phase, node))
        self.assertTrue(all(row['migration'] == row['ha'] == 'blocked' for row in rows))
        self.assertNotIn('private-', self.path.read_text())
        self.assertEqual(rows[-2]['phase'], 'cleanup')
        if phase not in ('link_restore', 'coresan_stop'):
            self.assertTrue(all(row['replication'] == 'unverified' for row in rows))
        with self.assertRaises(ValueError):
            iso_metrics.verify(rows)
        rows[-1].update(status='passed', failure=None)
        with self.assertRaises(ValueError):
            iso_metrics.verify(rows)

    def test_wrong_volume_file(self):
        self.proof['volume_id'] = str(uuid.uuid4())
        self.rejected('open_proof', 'node1')
        self.a.release.assert_called_once()
        self.b.io.assert_not_called()

    def test_replica_mismatch_file(self):
        self.target_bytes = bytes(47)
        self.rejected('uds_target', 'node2')

    def test_unreachable_socket_file(self):
        self.a.io.side_effect = ConnectionRefusedError('private-uds')
        self.rejected('uds_source', 'node1')
        self.b.io.assert_not_called()

    def test_missing_close_file(self):
        self.a.release.side_effect = TimeoutError('private-close')
        self.rejected('uds_close', 'node1')
        self.b.io.assert_not_called()

    def test_service_abort_file(self):
        self.rejected('coresan_stop', 'node2', stop_error=True)

    def test_link_recovery_failure_file(self):
        self.a.run.side_effect = ['HTTP=200RC=0'] + ['HTTP=000RC=28'] * 7
        self.rejected('link_restore', 'node1', link=True)

    def test_qmp_late_response_and_event(self):
        stream = self.a.vm
        stream.readline.side_effect = [b'{"event":"NIC_RX_FILTER_CHANGED"}',
                                       b'{"id":"san-down","return":{}}', b'{"id":"san-up","return":{}}']
        san.set_link(stream, True)
        self.assertEqual(json.loads(stream.write.call_args.args[0]),
                         dict(id='san-up', execute='set_link', arguments=dict(name='sanport', up=True)))
        stream.readline.side_effect = [b'{"id":"san-down","error":{}}']
        with self.assertRaises(RuntimeError):
            san.set_link(stream, False)

    def test_duplicate_json_keys_and_missing_confirm_response(self):
        for parse in (san.unique, iso_metrics.unique_fields):
            with self.assertRaises((RuntimeError, ValueError)):
                json.loads('{"migration":"passed","migration":"blocked"}', object_pairs_hook=parse)
        self.record()
        rows = self.rows()
        self.assertEqual(iso_metrics.verify(rows)['replication'], 'verified')
        confirm = next(row for row in rows if row.get('phase') == 'replication_confirm')
        for change in ({'409': 1}, {'200': True}, {'200': 1, '503': 1}):
            with patch.dict(confirm, http=change), self.assertRaises(ValueError):
                iso_metrics.verify(rows)

    def test_replication_never_authorizes_migration(self):
        self.a.run.side_effect = ['HTTP=200RC=0', 'HTTP=000RC=28', 'HTTP=200RC=0']
        self.record(link=True)
        rows = self.rows()
        self.assertEqual(iso_metrics.verify(rows)['replication'], 'verified')
        for change in (dict(migration='passed'), dict(ha='passed'), dict(replication='unverified'),
                       dict(interrupt_link=False), dict(payload_sha256='0'*64)):
            with patch.dict(rows[-1], change), self.assertRaises(ValueError):
                iso_metrics.verify(rows)
        down = next(r for r in rows if r.get('phase') == 'link_down')
        for change in (dict(carrier=1), dict(peer_http=503), dict(carrier=False)):
            with patch.dict(down, change), self.assertRaises(ValueError):
                iso_metrics.verify(rows)
        for i in range(len(rows)):
            with self.subTest(index=i), self.assertRaises(ValueError):
                iso_metrics.verify(rows[:i]+rows[i+1:])
            with patch.dict(rows[i], migration='passed'), self.assertRaises(ValueError):
                iso_metrics.verify(rows)
        for i in range(1, len(rows)-2):
            changed = rows.copy()
            changed[i], changed[i+1] = changed[i+1], changed[i]
            with self.assertRaises(ValueError):
                iso_metrics.verify(changed)
