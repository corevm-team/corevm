"""Offline verifier tests. No guests or storage services."""
from copy import deepcopy
import hashlib
import unittest
from unittest.mock import patch

import iso_metrics
import lab


class PairEvidence(unittest.TestCase):
    def test_drain_keeps_sessions_and_renews_all_flushes(self):
        rows = [dict(phase=name, session_digests=['1'*64, '2'*64],
                     flush_digests=[x*64 for x in flushes], checkpoint_digest=checkpoint*64)
                for name, flushes, checkpoint in [('open_proof', '34', '5'), ('source_drain', '67', '8')]]

        def verify(events):
            iso_metrics.verify_drain(events, lambda phase, node: next(r for r in events if r['phase'] == phase))

        verify(rows)
        for key, value in [('flush_digests', ['6'*64, '3'*64]), ('flush_digests', ['6'*64]*2),
                           ('session_digests', ['2'*64, '1'*64]), ('session_digests', ['1'*64, '9'*64]),
                           ('checkpoint_digest', '5'*64), ('checkpoint_digest', None)]:
            with self.subTest(key=key, value=value), self.assertRaises(ValueError):
                verify([rows[0], dict(rows[1], **{key: value})])

    def test_pair_requires_both_agent_and_restart_before_lock(self):
        for args in ([], ['--coresan', 'san'], ['--coresan', 'san', '--restart-target'],
                     ['--coresan', 'san', '--coresan-agent', 'agent']):
            with self.subTest(args=args), patch('sys.argv', ['lab', '--coresan-pair', *args]), \
                    patch('sys.stderr'), patch.dict(lab.qemu, cluster_lock=None), self.assertRaises(SystemExit) as exc:
                lab.main()
            self.assertEqual(exc.exception.code, 2)

    def test_both_agents_must_complete_the_same_two_slots(self):
        disk = dict(slots=[0, 2], slot_payloads=['a'*64, 'b'*64], slot_manifests=['c'*64, 'd'*64])
        result = {key: hashlib.sha256(bytes.fromhex(''.join(disk[fields]))).hexdigest()
                  for key, fields in [('manifest_sha256', 'slot_manifests'), ('payload_sha256', 'slot_payloads')]}
        rows = [dict(phase='uds_source', node='node1', agent_input_sha256='1'*64),
                dict(phase='uds_close', node='node1', agent_input_sha256='1'*64,
                     agent_marker='AGENT_PAIR_SOURCE_OK slots=2'),
                dict(phase='restart_verify', node='node2', agent_input_sha256='2'*64, **disk),
                dict(phase='uds_target', node='node2', agent_input_sha256='2'*64,
                     agent_marker='AGENT_PAIR_TARGET_OK slots=2', **disk),
                result]

        def verify(events):
            def require(phase, node, peer=None):
                return next(r for r in events if r['phase'] == phase and r['node'] == node and r.get('peer') == peer)
            iso_metrics.verify_pair(events, require)

        verify(rows)
        for index, bad in [
            (0, dict(agent_marker='AGENT_PAIR_SOURCE_OK slots=2')),
            (1, dict(agent_marker='AGENT_PAIR_TARGET_OK slots=2')),
            (1, dict(agent_input_sha256='f'*64)),
            (2, dict(agent_input_sha256='3'*64)),
            (2, dict(slots=[False, 2])),
            (3, dict(slots=[2, 0])),
            (3, dict(slot_payloads=['a'*64, 'a'*64])),
            (3, dict(slot_manifests=disk['slot_manifests'][::-1])),
            (3, dict(agent_marker='AGENT_VERIFY_OK slots=1')),
            (4, dict(payload_sha256=disk['slot_payloads'][0])),
            (4, dict(manifest_sha256=disk['slot_manifests'][1])),
        ]:
            with self.subTest(index=index, keys=list(bad)), self.assertRaises(ValueError):
                altered = deepcopy(rows)
                altered[index].update(bad)
                verify(altered)

        # Older host-confirmed runs cannot count as source-agent confirmations.
        pair = ['5'*64, '6'*64]
        rows[1:1] = [dict(phase=name, node='node1', peer='node2', receipt_digests=pair)
                     for name in ('agent_confirm', 'new_checkpoint')]
        rows[4]['receipt_digests'] = pair
        with self.assertRaises(ValueError):
            verify(rows)
        result['scenario'] = 'restart_target_local_identity'
        with self.assertRaises(ValueError):
            verify(rows)  # Relabelling an old run cannot prove a local measurement.
        rows[5]['agent_marker'] = 'AGENT_PAIR_TARGET_LOCAL_IDENTITY_V1_OK slots=2'
        verify(rows)
        result['scenario'] = 'restart_target_drain'
        with self.assertRaises(ValueError):
            verify(rows)
        rows[5]['agent_marker'] = 'AGENT_PAIR_TARGET_OK slots=2'
        verify(rows)
        result['scenario'] = 'restart_target_confirm'
        verify(rows)
        for index in (1, 2, 4):
            for bad in (None, pair[:1], pair[::-1], pair[:1]*2, ['7'*64, pair[1]]):
                with self.subTest(index=index, receipts=bad), self.assertRaises(ValueError):
                    altered = deepcopy(rows)
                    altered[index]['receipt_digests'] = bad
                    verify(altered)
