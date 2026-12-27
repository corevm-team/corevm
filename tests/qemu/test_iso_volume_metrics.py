"""Full synthetic CoreSAN JSONL streams. No guests, API calls or lab locks."""
from copy import deepcopy
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest

import iso_metrics as m


VOLUMES = ['aaaaaaaa-0000-4000-8000-000000000001', 'bbbbbbbb-0000-4000-8000-000000000001']
FILES = [2040367665733755826, 4361755795312695679]
AGENT, SAN = 'a'*64, 'b'*64
MODE = 'restart_target_volumes'


def record(path, multi=True):
    args = SimpleNamespace(coresan=True, coresan_pair=True, coresan_volumes=VOLUMES if multi else None,
                           restart_target=True, accel='kvm', interrupt_link=False, metrics=path,
                           no_slirp=False, diagnose_network=False)
    a, b = 'node1', 'node2'
    receipts = [dict(index=i) for i in (0, 2)]
    payloads, manifests = ['1'*64, '2'*64], ['3'*64, '4'*64]

    def step(name, node=None, ok=0, created=0, peer=None):
        with m.phase(name, node, peer=peer):
            for code in [200]*ok + [201]*created:
                m.http_status(code)

    def combined(values):
        return hashlib.sha256(bytes.fromhex(''.join(values))).hexdigest()

    with m.measurements(args):
        step('lock')
        step('setup')
        with m.phase('coresan_payload'):
            m.agent_payload(SAN, AGENT)
        for node in (a, b):
            step('launch', node)
        for node in (a, b):
            step('coresan_start', node, 1)
        step('coresan_join', ok=4, created=2)
        count = 2 if multi else 1
        for node in (a, b):
            step('coresan_volume', node, count, count)
        step('coresan_empty_source', a, 1)
        step('pair_prepare', a, 1)
        with m.phase('uds_source', a):
            m.agent_input('5'*64)
        with m.phase('open_proof', a):
            m.pair_opens([dict(session_id=k, flush_id='first'+k) for k in 'ab'], 'old')
            if multi:
                m.pair_identities(VOLUMES, FILES)
            m.http_status(200)
            m.http_status(200)
        for suffix in ('', '_slot2'):
            step('replication_confirm'+suffix, a, 1, peer=b)
            step('replication_verify'+suffix, b, 2)
        with m.phase('source_drain', a):
            m.pair_opens([dict(session_id=k, flush_id='last'+k) for k in 'ab'], 'new')
            m.http_status(200)
            m.http_status(200)
        with m.phase('agent_confirm', a, peer=b):
            m.pair_receipts(receipts)
        with m.phase('new_checkpoint', a, peer=b):
            m.pair_receipts(receipts)
            for _ in range(4):
                m.http_status(200)
        with m.phase('uds_close', a):
            m.agent_input('5'*64, 'AGENT_PAIR_SOURCE_VOLUMES_V1_OK slots=2' if multi
                          else 'AGENT_PAIR_SOURCE_OK slots=2')
        step('target_shutdown', b)
        step('target_restart', b, 1)
        step('restart_quorum', b, 4)
        with m.phase('reject_superseded', b):
            m.http_status(409)
            m.http_status(409)
        with m.phase('restart_verify', b):
            m.pair_receipts(receipts)
            m.agent_input('6'*64)
            m.pair_digests(payloads, manifests)
            m.http_status(200)
            m.http_status(200)
        with m.phase('uds_target', b):
            m.agent_input('6'*64, 'AGENT_PAIR_TARGET_VOLUMES_V1_OK slots=2' if multi
                          else 'AGENT_PAIR_TARGET_LOCAL_IDENTITY_V1_OK slots=2')
            m.pair_digests(payloads, manifests)
            if multi:
                m.pair_identities(VOLUMES, FILES)
            m.evidence(combined(payloads), combined(manifests))
        step('coresan_stop', b)
        step('coresan_stop', a)
        step('cleanup')
    return [json.loads(line) for line in path.read_text().splitlines()]


class VolumeMetrics(unittest.TestCase):
    def setUp(self):
        self.path = Path(self.enterContext(tempfile.TemporaryDirectory())) / 'run.jsonl'
        self.rows = record(self.path)

    def test_api_round_trip(self):
        result = m.verify(self.rows, require_scenario=MODE, require_volumes=VOLUMES, require_accel='kvm')
        m.check_pair_hashes(self.rows, AGENT, SAN)
        for value in VOLUMES + FILES:
            self.assertNotIn(str(value), self.path.read_text())
        for pins in (None, VOLUMES[::-1], VOLUMES[:1], VOLUMES[:1]*2, [VOLUMES[0].upper(), VOLUMES[1]]):
            with self.subTest(pins=pins), self.assertRaises(ValueError):
                m.verify(self.rows, require_volumes=pins)
        self.assertEqual(result['scenario'], MODE)

    def test_consistent_wrong_digests_and_placement(self):
        for key in ('file_id_digests', 'volume_digests'):
            for phases in (['open_proof'], ['uds_target'], ['open_proof', 'uds_target']):
                rows = deepcopy(self.rows)
                for row in rows:
                    if row.get('phase') in phases:
                        row[key].reverse()
                with self.assertRaises(ValueError):
                    m.verify(rows, require_volumes=VOLUMES)
            rows = deepcopy(self.rows)
            rows[-1][key] = ['7'*64, '8'*64]
            with self.assertRaises(ValueError):
                m.verify(rows, require_volumes=VOLUMES)

    def test_phase_guards(self):
        for phase, changes in [('uds_close', dict(agent_marker='AGENT_PAIR_SOURCE_OK slots=2')),
                               ('uds_target', dict(agent_marker='AGENT_PAIR_TARGET_LOCAL_IDENTITY_V1_OK slots=2')),
                               ('open_proof', dict(slots=[2, 0])), ('pair_prepare', dict(http={'200': 2})),
                               ('new_checkpoint', dict(http={'200': 3})), ('source_drain', dict(flush_digests=[])),
                               ('agent_confirm', dict(receipt_digests=[])), ('restart_verify', dict(slot_payloads=[]))]:
            rows = deepcopy(self.rows)
            next(r for r in rows if r.get('phase') == phase).update(changes)
            with self.subTest(phase=phase), self.assertRaises(ValueError):
                m.verify(rows, require_volumes=VOLUMES)
        for node in ('node1', 'node2'):
            for code in ('200', '201'):
                for count in (1, 3):
                    rows = deepcopy(self.rows)
                    row = next(r for r in rows if r.get('phase') == 'coresan_volume' and r['node'] == node)
                    row['http'][code] = count
                    with self.subTest(node=node, code=code, count=count), self.assertRaises(ValueError):
                        m.verify(rows, require_volumes=VOLUMES)

    def test_old_scenario(self):
        rows = record(self.path.with_name('old.jsonl'), multi=False)
        m.verify(rows, require_scenario='restart_target_local_identity')
        with self.assertRaises(ValueError):
            m.verify(rows, require_volumes=VOLUMES)
        for key in ('volume_digests', 'file_id_digests'):
            changed = deepcopy(rows)
            next(r for r in changed if r.get('phase') == 'uds_target')[key] = ['1'*64, '2'*64]
            with self.assertRaises(ValueError):
                m.verify(changed)

    def test_cli(self):
        cmd = [sys.executable, '-B', m.__file__, str(self.path), '--require-scenario', MODE]
        pins = ['--require-volumes', *VOLUMES]
        for extra, code in [(pins + ['--require-pair-sha256', AGENT, SAN], 0),
                            (pins + ['--require-pair-sha256', SAN, AGENT], 2),
                            ([], 2), (pins[:2], 2), (pins*2, 2), (['--require-volumes', *VOLUMES[::-1]], 2)]:
            run = subprocess.run(cmd + extra, capture_output=True, text=True, timeout=10)
            self.assertEqual(run.returncode, code, run.stderr)
            if code:
                self.assertEqual(run.stdout, '')

    def test_writer_rejects_invalid_or_repeated_observations(self):
        args = SimpleNamespace(coresan=True, coresan_pair=False, coresan_volumes=VOLUMES,
                               interrupt_link=False, metrics=self.path.with_name('writer.jsonl'),
                               accel='kvm', no_slirp=False, diagnose_network=False)
        with self.assertRaises(ValueError):
            m.Run(args, None)
        args.coresan_pair = True
        with m.measurements(args):
            with m.phase('restart_verify', 'node2'), self.assertRaises(ValueError):
                m.pair_identities(VOLUMES, FILES)
            with m.phase('open_proof', 'node1'):
                for bad in ([1], [1, 1], [True, 2], [1, 0], [1, -2], [1, '2'], [1, 2**63]):
                    with self.subTest(bad=bad), self.assertRaises(ValueError):
                        m.pair_identities(VOLUMES, bad)
                m.pair_identities(VOLUMES, FILES)
                with self.assertRaises(ValueError):
                    m.pair_identities(VOLUMES, FILES)
