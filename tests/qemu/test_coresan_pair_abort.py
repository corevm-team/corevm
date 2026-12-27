"""Orchestrator failures while both source OPENs must still be held. No guests."""
from unittest import TestCase
from unittest.mock import Mock, patch
from uuid import uuid4

import coresan_pair as pair


class PairAbort(TestCase):
    def exercise(self, failure):
        source, target = Mock(node=str(uuid4())), Mock(node=str(uuid4()))
        source.name, target.name = 'node1', 'node2'
        volume = str(uuid4())
        paths = ('probe.raw', 'second.raw')
        endpoints = [pair.san.API + f'open-disks/{volume}/{pair.san.file_id(volume, p)}' for p in paths]
        proofs = [dict(version=1, writer_epoch=3, flush_id=str(uuid4()), client_pid=123,
                       session_id=str(uuid4()), local_instance_id=str(uuid4()), node_id=source.node,
                       format=1, transport='coresan-uds', rel_path=p, volume_id=volume,
                       file_id=str(pair.san.file_id(volume, p))) for p in paths]
        drained = [dict(proof, flush_id=str(uuid4())) for proof in proofs]
        replies = [dict(receipt_id=str(uuid4())) for _ in paths]
        events = []
        injected = RuntimeError(failure)

        def source_api(endpoint, body=None):
            if endpoint == 'file-meta/sync':
                return
            i = endpoints.index(endpoint)
            stage = 'recheck' if 'confirm_once' in events else 'drain' if 'open2' in events else 'open'
            label = stage + str(2*i)
            events.append(label)
            if label == 'drain2' == failure:
                raise injected
            if label == failure:
                # The last GET succeeds but identifies a different FLUSH.
                return dict(proofs[i], flush_id=str(uuid4()))
            return dict(proofs[i] if stage == 'open' else drained[i])

        def confirm(guest, *, target, checkpoint, disks):
            events.append('confirm_once')
            self.assertIs(guest, source)
            self.assertEqual([d.slot for d in disks], [0, 2])
            self.assertEqual([d.flush_id for d in disks], [p['flush_id'] for p in drained])
            if failure == 'confirm_once':
                raise injected
            return replies

        def verify(endpoint, receipt):
            self.assertEqual(endpoint, pair.san.API + 'verify')
            label = 'verify' + str(2*replies.index(receipt))
            events.append(label)
            if label == failure:
                raise injected
            return dict(receipt)

        source.api.side_effect, target.api.side_effect = source_api, verify
        with patch.object(pair.san, 'confirm_generation', side_effect=[
                dict(receipt_id=str(uuid4())), dict(receipt_id=str(uuid4()))]) as prior, \
                patch.object(pair.slots, 'start_source', return_value=proofs) as start, \
                patch.object(pair, 'confirm_once', side_effect=confirm) as gate, \
                patch.object(pair.slots, 'abort_source', side_effect=lambda g: events.append('abort')) as abort, \
                patch.object(pair.slots, 'finish_source') as finish, \
                patch.object(pair.slots, 'check_target') as check, \
                patch.object(pair.slots, 'expected_pair') as pins:
            with self.assertRaises(RuntimeError) as caught:
                pair.replicate_pair([source, target], volume, ('a'*64, 'b'*64))

        if failure == 'recheck2':
            self.assertEqual(str(caught.exception), 'Source changed during pair confirmation')
        else:
            self.assertIs(caught.exception, injected)
        start.assert_called_once()
        self.assertEqual(prior.call_count, 2)
        if failure == 'drain2':
            gate.assert_not_called()
        else:
            gate.assert_called_once()
            self.assertEqual(gate.call_args.kwargs['target'], target.node)
        order = ['open0', 'open2', 'drain0', 'drain2', 'confirm_once', 'verify0', 'recheck0', 'verify2', 'recheck2']
        self.assertEqual(events, order[:order.index(failure)+1] + ['abort'])
        abort.assert_called_once_with(source)
        finish.assert_not_called()
        pins.assert_not_called()
        target.restart.assert_not_called()
        check.assert_not_called()
        for guest in (source, target):
            guest.io.assert_not_called()
            self.assertIn('test -S /run/vmm-san/', guest.run.call_args_list[0].args[0])
        target.run.assert_called_once()
        self.assertEqual(source.run.call_count, 2)
        self.assertIn('mkdir drain.go', source.run.call_args.args[0])

    def test_second_open_after_drain_fails(self):
        self.exercise('drain2')

    def test_confirm_once_fails(self):
        self.exercise('confirm_once')

    def test_first_verify_fails(self):
        self.exercise('verify0')

    def test_second_verify_fails(self):
        self.exercise('verify2')

    def test_last_open_changed_after_both_verifies(self):
        self.exercise('recheck2')
