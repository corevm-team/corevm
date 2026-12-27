"""Contract checks only. No replacement storage, network or VM."""
from contextlib import ExitStack, redirect_stdout
import base64
import copy
import hashlib
import io
import json
from pathlib import Path
import subprocess
import sys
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
        if not retry:
            self.assertNotEqual(body['checkpoint_id'], self.request['checkpoint_id'])
            self.assertEqual(body, dict(self.request, checkpoint_id=body['checkpoint_id']))
            self.request = body.copy()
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

    def record(self, link=False, stop_error=False, before_put=False, restart=False, series=False, agent=False):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.path = root / 'simulated.jsonl'
        args = SimpleNamespace(coresan=True, coresan_agent=agent, generations=series, interrupt_before_put=before_put, restart_target=restart, accel='kvm', interrupt_link=link, metrics=self.path,
                               no_slirp=False, diagnose_network=False)
        with iso_metrics.measurements(args):
            for name in ('lock', 'setup'):
                with iso_metrics.phase(name):
                    pass
            with iso_metrics.GuestStack():
                with iso_metrics.phase('coresan_payload'):
                    hashes = ('a'*64, 'b'*64) if agent else None
                    if hashes:
                        iso_metrics.agent_payload(*hashes)
                    else:
                        iso_metrics.identify(Path(__file__), 'san_sha256')
                for name in ('launch', 'coresan_start', 'coresan_join', 'coresan_volume'):
                    for node in ([None] if name == 'coresan_join' else san.NODES):
                        with iso_metrics.phase(name, node):
                            for code in {'coresan_start': [200], 'coresan_volume': [200, 201],
                                         'coresan_join': [201, 201] + [200]*4}.get(name, []):
                                iso_metrics.http_status(code)
                with iso_metrics.phase('coresan_empty_source', 'node1'):
                    iso_metrics.http_status(200)
                def quorum(guests):
                    for guest in guests:
                        iso_metrics.http_status(200)
                        iso_metrics.http_status(200)
                try:
                    with patch.object(san, 'quorum', quorum), patch.object(san.time, 'sleep'):
                        san.replicate(self.guests, self.volume, before_put, restart, series, hashes)
                        if link:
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


    def setup_outage(self, change=lambda rows: None, premature=False):
        self.a.run.side_effect = ['HTTP=200RC=0', 'HTTP=000RC=7', 'HTTP=200RC=0']

        def send(stream, up):
            self.assertIs(stream, self.a.vm)
            self.events.append('up' if up else 'down')
        self.enterContext(patch.object(san, 'set_link', send))

        def api(path, body=None, retry=False, expected=200, reasons=()):
            if path == 'peers':
                iso_metrics.http_status(200)
                return [dict(node_id=self.b.node, address=san.BASE[1], status='offline')]
            if path == f'volumes/{self.volume}/chunk-map':
                iso_metrics.http_status(200)
                state = 'synced' if 'up' in self.events else 'stale'
                self.events.append(state)
                rows = [dict(node_id=node, chunk_index=i, sha256=digest, rel_path=san.DISK,
                             file_id=san.file_id(self.volume), state=status)
                        for node, status in [(self.a.node, 'synced'), (self.b.node, state)]
                        for i, digest in enumerate(san.chunk_hashes(self.payload))]
                change(rows)
                return dict(volume_id=self.volume, used_bytes=4140, chunk_size_bytes=4096, chunks=rows)
            if expected == 409:
                self.assertEqual(path, san.API + 'confirm')
                self.events.append('outage-confirm')
                self.denied = body.copy()
                iso_metrics.http_status(200 if premature else 409)
                return {'receipt_id': 'unexpected'} if premature else None
            if body is not None:
                self.assertEqual(body, self.denied)
            return self.source(path, body, retry)
        self.a.api = api

    def test_before_put_requires_same_checkpoint_and_stale_then_synced(self):
        self.setup_outage()
        self.record(before_put=True)
        self.assertEqual(self.events, ['down', 'write', 'open-proof', 'stale', 'outage-confirm',
                         'stale', 'up', 'open-proof', 'confirm', 'confirm', 'verify', 'open-proof',
                         'close', 'synced', 'read'])
        rows = self.rows()
        self.assertEqual(iso_metrics.verify(rows)['scenario'], 'before_put')
        for name, change in [('pending_before', dict(chunks=1)), ('pending_after', dict(replica_state='synced')),
                             ('transfer_synced', dict(replica_state='stale')),
                             ('confirm_rejected', dict(http={'200': 1})), ('peer_offline', dict(http={})),
                             ('recovered_flush', dict(scenario='baseline'))]:
            row = next(r for r in rows if r.get('phase') == name)
            with self.subTest(name=name), patch.dict(row, change), self.assertRaises(ValueError):
                iso_metrics.verify(rows)

    def test_premature_receipt_restores_link_and_closes_without_read(self):
        self.setup_outage(premature=True)
        self.rejected('confirm_rejected', 'node1', before_put=True)
        self.assertEqual(self.events[-2:], ['up', 'close'])
        self.b.io.assert_not_called()

    def test_pending_replica_must_survive_rejection(self):
        def lose(rows):
            if 'outage-confirm' in self.events:
                rows.pop()
        self.setup_outage(lose)
        self.rejected('pending_after', 'node1', before_put=True)
        self.assertEqual(self.events[-2:], ['up', 'close'])

    def test_wrong_pending_checksum_rejected(self):
        self.setup_outage(lambda rows: rows[-1].update(sha256='0'*64))
        self.rejected('pending_before', 'node1', before_put=True)
        self.assertEqual(self.events[-2:], ['up', 'close'])

    def test_recovery_requires_original_flush(self):
        def replace(rows):
            if 'outage-confirm' in self.events:
                self.proof['flush_id'] = str(uuid.uuid4())
        self.setup_outage(replace)
        self.rejected('recovered_flush', 'node1', before_put=True)
        self.b.io.assert_not_called()

    def test_outage_http_requires_explicit_offline_reason(self):
        guest = san.Guest(0, Mock(), Mock(), Mock())
        for status, msg, ok in [(409, 'peer offline or address changed', True),
                                (409, 'cluster quorum unavailable', True),
                                (409, 'invalid disk or node binding', False),
                                (503, 'generation verification unavailable', False),
                                (200, '{}', False)]:
            guest.run = Mock(return_value=f'CODE={status} DATA=' + base64.b64encode(msg.encode()).decode())
            with self.subTest(status=status, msg=msg):
                if ok:
                    self.assertIsNone(guest.api('confirm', {}, expected=409, reasons=(b'peer offline or address changed', b'cluster quorum unavailable')))
                else:
                    with self.assertRaises(RuntimeError):
                        guest.api('confirm', {}, expected=409, reasons=(b'peer offline or address changed', b'cluster quorum unavailable'))

    def setup_restart(self, accept=None):
        receipts = []
        def verify(path, receipt, expected=200, reasons=()):
            if expected == 200:
                receipts.append(copy.deepcopy(receipt))
                if 'restart' in self.events:
                    self.assertEqual(receipt, receipts[1])
                return self.target(path, receipt)
            self.assertIn('restart', self.events)
            self.assertEqual(path, san.API+'verify')
            if receipt == receipts[0]:
                case = 'superseded'
                self.assertEqual(reasons, (b'missing or superseded receipt',))
            else:
                case = 'other_volume'
                self.assertEqual(reasons, (b'invalid disk or node binding',))
                clone = copy.deepcopy(receipt)
                request = clone['manifest']['request']
                self.assertNotEqual(request['volume_id'], self.volume)
                request['volume_id'] = self.volume
                self.assertEqual(clone, receipts[1])
            self.events.append(case)
            iso_metrics.http_status(200 if case == accept else 409)
            return receipt if case == accept else None
        self.b.api = verify
        daemon = san.Guest(1, Mock(), Mock(), Mock())
        daemon.node, daemon.running = self.b.node, True
        daemon.run = Mock()
        def status(path):
            self.assertEqual(path, 'status')
            self.events.append('restart')
            iso_metrics.http_status(200)
            return dict(running=True, hostname='node2', node_id=self.b.node)
        daemon.api = status
        self.b.restart = daemon.restart
        return daemon

    def test_restart_rechecks_original_receipt_before_target_open(self):
        daemon = self.setup_restart()
        self.record(restart=True)
        self.assertEqual(iso_metrics.verify(self.rows())['scenario'], 'restart_target')
        self.assertEqual(self.events[-6:], ['close', 'restart', 'superseded', 'other_volume', 'verify', 'read'])
        self.assertIn('kill -INT', daemon.run.call_args_list[0].args[0])
        self.assertIn('previous.pid', daemon.run.call_args_list[-1].args[0])
        with self.assertRaises(ValueError):
            iso_metrics.verify([r for r in self.rows() if r.get('phase') != 'restart_verify'])

    def agent_guest(self, marker='AGENT_VERIFY_OK slots=1'):
        self.setup_restart()

        def run(script, timeout=15):
            if script.startswith('sha256sum '):
                return 'a'*64 + '  /lab/vmm-san\r\n' + 'b'*64 + '  /lab/agent-tests'
            if 'base64 -d' in script:
                self.document = base64.b64decode(script.split('printf %s ')[1].split()[0])
                self.assertIn(hashlib.sha256(self.document).hexdigest(), script)
                self.assertLess(len(script), 3500)
                return ''
            self.assertIn('/lab/agent-tests --exact agent::open_guest::guest_coresan_verify '
                          '--ignored --nocapture --test-threads=1', script)
            self.events.append('agent')
            return marker
        self.b.run.side_effect = run

    def test_restart_agent_binds_replacement_before_read(self):
        self.agent_guest()
        self.record(restart=True, agent=True)
        self.assertEqual(self.events[-6:], ['restart', 'superseded', 'other_volume', 'verify', 'agent', 'read'])
        obj = json.loads(self.document)
        self.assertEqual(obj.pop('receipt')['manifest']['request'], self.request)
        self.assertEqual(obj, dict(source=self.a.node, target=self.b.node, volume=self.volume,
                                   checkpoint=self.request['checkpoint_id'], file_id=san.file_id(self.volume),
                                   size_bytes=4140))
        rows = self.rows()
        self.assertNotIn(self.volume, self.path.read_text())
        result = iso_metrics.verify(rows, require_scenario='restart_target_agent')
        self.assertEqual((result['san_sha256'], result['agent_sha256']), ('a'*64, 'b'*64))
        self.assertEqual(result['ha'], result['migration'])
        i = next(i for i, row in enumerate(rows) if row.get('phase') == 'agent_verify')
        for change in (dict(node='node1'), dict(agent_marker='AGENT_VERIFY_OK slots=2'),
                       dict(agent_sha256='e'*64), dict(san_sha256='d'*64), dict(agent_input_sha256='f'*64)):
            with self.assertRaises(ValueError):
                iso_metrics.verify(rows[:i]+[dict(rows[i], **change)]+rows[i+1:])
        for altered in (rows[:i]+rows[i+1:], rows[:i]+[rows[i+1], rows[i]]+rows[i+2:]):
            with self.assertRaises(ValueError):
                iso_metrics.verify(altered)
        with self.assertRaises(ValueError):
            iso_metrics.verify(rows, require_scenario='restart_target')

    def test_restart_agent_serial_failure_blocks_target(self):
        self.agent_guest('AGENT_VERIFY_OK slots=1\nprivate-secret')
        self.rejected('agent_verify', 'node2', restart=True, agent=True)
        self.b.io.assert_not_called()

    def test_restart_agent_requires_actual_binary_pair(self):
        self.agent_guest()
        self.b.run.side_effect = None
        self.b.run.return_value = '0'*64 + '  /lab/vmm-san'
        self.rejected('agent_verify', 'node2', restart=True, agent=True)
        self.b.io.assert_not_called()

    def test_restart_rejects_replaced_node(self):
        daemon = self.setup_restart()
        daemon.api = Mock(return_value=dict(running=True, hostname='node2', node_id=str(uuid.uuid4())))
        self.rejected('target_restart', 'node2', restart=True)
        self.b.io.assert_not_called()

    def test_restart_rejects_reissued_receipt(self):
        self.setup_restart()
        def replace(receipt):
            if 'restart' in self.events:
                receipt['receipt_id'] = str(uuid.uuid4())
        self.verified_change = replace
        self.rejected('restart_verify', 'node2', restart=True)
        self.b.io.assert_not_called()

    def test_restart_blocks_success_when_old_receipt_accepted(self):
        self.setup_restart('superseded')
        self.rejected('reject_superseded', 'node2', restart=True)
        self.b.io.assert_not_called()

    def test_restart_blocks_success_when_foreign_receipt_accepted(self):
        self.setup_restart('other_volume')
        self.rejected('reject_other_volume', 'node2', restart=True)
        self.b.io.assert_not_called()

    def test_verifier_cli_cannot_substitute_another_scenario_or_accelerator(self):
        self.setup_outage()
        self.record(before_put=True)
        for scenario, accel, valid in [('before_put', 'kvm', True), ('before_put', 'tcg', False),
                                       ('after_close', 'kvm', False), ('restart_target', 'kvm', False)]:
            check = subprocess.run([sys.executable, '-B', iso_metrics.__file__, '--require-scenario',
                                    scenario, '--require-accel', accel, self.path], capture_output=True)
            self.assertEqual(check.returncode == 0, valid)
            self.assertEqual(b'replication verified' in check.stdout, valid)

    def test_scenario_switches_are_exclusive(self):
        lab = Path(__file__).with_name('lab.py')
        for other in ('--interrupt-link', '--restart-target'):
            check = subprocess.run([sys.executable, '-B', lab, '--coresan', 'unused', '--interrupt-before-put',
                                    other, '--help'], capture_output=True)
            self.assertNotEqual(check.returncode, 0)
            self.assertIn(b'not allowed', check.stderr)

    def setup_series(self, *, change=None, stale_accepted=False):
        data = self.payload
        receipts = []

        def advance(volume, version, payload):
            nonlocal data
            self.assertEqual(volume, self.volume)
            self.assertEqual(len(payload), {2: 79, 3: 143}[version])
            data = payload
            self.proof.update(version=version, flush_id=str(uuid.uuid4()))
            if change:
                change(self.proof)
            return 123, payload

        def source(path, body=None, retry=False):
            if body is None:
                return self.source(path)
            self.assertTrue(retry)
            self.assertEqual(path, san.API+'confirm')
            iso_metrics.http_status(200)
            version = self.proof['version']
            manifest = dict(format=1, request=body.copy(), version=version, writer_epoch=9,
                            flush_id=self.proof['flush_id'], size_bytes=4093+len(data), chunk_size=4096,
                            chunk_count=2, manifest_sha256=san.manifest_hash(body['file_id'], version, data))
            receipt = dict(manifest=manifest, receipt_id=str(uuid.uuid4()), target_epoch=0, target_tick=0)
            receipts.append(copy.deepcopy(receipt))
            return receipt

        def verify(path, receipt, expected=200, reasons=()):
            self.assertEqual(path, san.API+'verify')
            if receipt == receipts[-1]:
                self.assertEqual(expected, 200)
                return self.target(path, receipt)
            self.assertIn(receipt, receipts[:-1])
            self.assertEqual((expected, reasons), (409, (b'missing or superseded receipt',)))
            self.events.append(('rejected', receipt['manifest']['version']))
            iso_metrics.http_status(200 if stale_accepted else 409)
            return receipt if stale_accepted else None

        def target_read(volume, series):
            self.assertEqual(volume, self.volume)
            self.assertTrue(series)
            self.assertEqual(self.events[-1], 'close')
            return 222, data

        self.a.advance = Mock(side_effect=advance)
        self.a.api = source
        self.b.api = verify
        self.b.io = Mock(side_effect=target_read)

    def test_three_generations_on_one_session(self):
        self.setup_series()
        self.record(series=True)
        rows = self.rows()
        iso_metrics.verify(rows, require_scenario='generations')
        self.assertEqual([r['write_bytes'] for r in rows if 'version' in r], [47, 79, 143])
        self.assertEqual([e[1] for e in self.events if isinstance(e, tuple)], [1, 1, 2])
        self.a.io.assert_called_once()
        self.assertEqual(self.a.advance.call_count, 2)
        self.a.release.assert_called_once()
        self.b.io.assert_called_once()
        for phase, change in [('replication_verify_2', dict(write_bytes=47)),
                              ('replication_verify_3', dict(write_sha256='0'*64)),
                              ('reject_previous_3', dict(http={'409': 1}))]:
            row = next(r for r in rows if r.get('phase') == phase)
            with self.subTest(phase=phase), patch.dict(row, change), self.assertRaises(ValueError):
                iso_metrics.verify(rows)

    def test_changed_writer_session_blocks_generation(self):
        self.setup_series(change=lambda proof: proof.update(session_id=str(uuid.uuid4())))
        self.rejected('uds_source_2', 'node1', series=True)
        self.a.release.assert_called_once()
        self.b.io.assert_not_called()

    def test_reused_flush_blocks_generation(self):
        old = self.proof['flush_id']
        self.setup_series(change=lambda proof: proof.update(flush_id=old))
        self.rejected('uds_source_2', 'node1', series=True)
        self.b.io.assert_not_called()

    def test_superseded_generation_cannot_still_verify(self):
        self.setup_series(stale_accepted=True)
        self.rejected('reject_previous_2', 'node2', series=True)
        self.b.io.assert_not_called()

    def test_serial_generation_protocol(self):
        def command(console, script, timeout):
            subprocess.run(['bash', '-n'], input=f'( {script} ); echo LAB-END-$?', text=True, check=True)
            return f'IO {san.file_id(self.volume)} 123 {data.hex()}'
        guest = san.Guest(0, Mock(), Mock(), command)
        guest.root = '/var/tmp/coresan.abcdefgh'
        for version, data in [(2, b'2'*79), (3, b'3'*143)]:
            self.assertEqual(guest.advance(self.volume, version, data), (123, data))

    def test_generation_log_rejects_duplicate_missing_readback_or_wrong_length(self):
        self.setup_series()
        self.record(series=True)
        rows = self.rows()
        iso_metrics.verify(rows, require_scenario='generations')
        second = next(r for r in rows if r.get('phase') == 'replication_verify_2')
        for change in (dict(version=1), dict(version=3), dict(write_bytes=78), dict(write_bytes=79.0)):
            with self.subTest(change=change), patch.dict(second, change), self.assertRaises(ValueError):
                iso_metrics.verify(rows, require_scenario='generations')
        close = next(r for r in rows if r.get('phase') == 'uds_close')
        with patch.dict(close, version=2), self.assertRaises(ValueError):
            iso_metrics.verify(rows, require_scenario='generations')
        for broken in (rows[:rows.index(second)] + [second] + rows[rows.index(second):],
                       [r for r in rows if r.get('phase') != 'uds_target'],
                       [r for r in rows if r.get('phase') != 'replication_verify_2']):
            with self.assertRaises(ValueError):
                iso_metrics.verify(broken, require_scenario='generations')
