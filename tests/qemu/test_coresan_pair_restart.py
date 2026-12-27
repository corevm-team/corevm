"""Post-CLOSE regression with real VERIFY response parsing and no live I/O."""
import base64
from contextlib import redirect_stdout
import io
from unittest import TestCase
from unittest.mock import Mock, patch
from uuid import uuid4

import coresan_pair as pair


class PairRestart(TestCase):
    def exercise(self, fault, error, *, empty=False):
        san = pair.san
        source = Mock(node=str(uuid4()))
        source.name = 'node1'
        target = san.Guest(1, Mock(), None, None)
        target.node, target.io = str(uuid4()), Mock()
        volume = str(uuid4())
        events = []
        proofs = [dict(version=1, writer_epoch=3, flush_id=str(uuid4())) for _ in range(2)]
        source.api.side_effect = [None, *proofs, *proofs]
        old = [dict(receipt_id=str(uuid4())) for _ in range(2)]
        current = []

        def confirm(guest, *, target, checkpoint, disks):
            for d in disks:
                request = dict(source_node=guest.node, target_node=target, checkpoint_id=checkpoint,
                               volume_id=volume, file_id=d.file_id, rel_path=d.rel_path)
                manifest = dict(format=1, request=request, version=d.version, writer_epoch=d.writer_epoch,
                                flush_id=d.flush_id, size_bytes=4141, chunk_size=4096, chunk_count=2,
                                manifest_sha256=san.manifest_hash(d.file_id, d.version, d.data))
                current.append(dict(receipt_id=str(uuid4()), target_epoch=1, target_tick=2, manifest=manifest))
            return current

        def run(command, timeout=15):
            if 'test -S /run/vmm-san/' in command:
                if 'restart' in events:
                    label = 'pre_open' if 'quorum' in events else 'socket'
                    events.append(label)
                    if label == fault:
                        raise RuntimeError('Invalid pair socket')
                return ''
            if 'guest_coresan_pair_target' in command:
                events.append(fault)
                if fault == 'process_error':
                    raise RuntimeError('Private guest command failed')
                return 'AGENT_PAIR_TARGET_OK slots=2' if fault == 'legacy_marker' else ''
            self.assertIn('/api/replication/v1/verify', command)
            receipt, = [r for r in old + current if r['receipt_id'] in command]
            group = 'old' if receipt in old else 'current'
            label = group + str(2 * (old if group == 'old' else current).index(receipt))
            if 'restart' in events:
                events.append(label)
            status = 409 if receipt in old else 200
            if label == fault and 'restart' in events:
                status = 200 if group == 'old' else 409
            body = san.canonical(receipt).encode() if status == 200 else b'missing or superseded receipt'
            if empty and label == fault and 'restart' in events:
                return 'CODE=200 DATA='
            return f'CODE={status} DATA=' + base64.b64encode(body).decode()

        target.run = Mock(side_effect=run)
        target.restart = Mock(side_effect=lambda: events.append('restart'))
        output = io.StringIO()
        with patch.object(pair.slots, 'start_source', return_value=proofs), \
                patch.object(san, 'confirm_generation', side_effect=old), \
                patch.object(pair, 'drain_once', side_effect=lambda a, e, disks, obs: (disks, obs)), \
                patch.object(pair, 'confirm_once', side_effect=confirm), \
                patch.object(pair.slots, 'finish_source', side_effect=lambda a: events.append('close')), \
                patch.object(san, 'quorum', side_effect=lambda guests: events.append('quorum')), \
                patch.object(pair.slots, '_prepare'), patch.object(pair, 'pair_digests') as digests, \
                patch.object(pair.slots, 'check_target', wraps=pair.slots.check_target) as check, \
                patch.object(pair, 'agent_input') as inputs, patch.object(pair, 'evidence') as success, \
                redirect_stdout(output), self.assertRaisesRegex(RuntimeError, error):
            pair.replicate_pair([source, target], volume, ('a'*64, 'b'*64))

        order = ['close', 'restart', 'socket', 'quorum', 'old0', 'old2', 'current0', 'current2', 'pre_open']
        reached_agent = fault in ('process_error', 'legacy_marker', 'empty_marker')
        if reached_agent:
            self.assertEqual(events, order + [fault])
            check.assert_called_once()
            digests.assert_called_once()  # restart_verify only, no target success
        else:
            self.assertEqual(events, order[:order.index(fault)+1])
            check.assert_not_called()
        target.io.assert_not_called()
        markers = [(), ('AGENT_PAIR_SOURCE_OK slots=2',)]
        if fault == 'pre_open' or reached_agent:
            markers.append(())  # target input hash only, never a success marker
        self.assertEqual([c.args[1:] for c in inputs.call_args_list], markers)
        success.assert_not_called()
        self.assertEqual(output.getvalue(), '')

    def test_second_superseded_receipt_still_accepted(self):
        self.exercise('old2', 'Missing explicit CoreSAN rejection')

    def test_second_current_receipt_lost_after_restart(self):
        self.exercise('current2', 'Unexpected CoreSAN response status')

    def test_second_current_receipt_empty_despite_http_success(self):
        self.exercise('current2', 'Changed CoreSAN verification', empty=True)

    def test_bad_socket_after_restart(self):
        self.exercise('socket', 'Invalid pair socket')

    def test_bad_socket_before_target_agent(self):
        self.exercise('pre_open', 'Invalid pair socket')

    def test_target_process_failure_never_publishes_success(self):
        self.exercise('process_error', 'Private guest command failed')

    def test_target_success_without_inspect_marker_never_publishes_success(self):
        for fault in ('legacy_marker', 'empty_marker'):
            with self.subTest(fault=fault):
                self.exercise(fault, 'Missing CoreSAN pair marker')
