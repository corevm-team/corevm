"""Simulate the complete ISO entry point, including cleanup and its JSONL output."""
from contextlib import nullcontext, redirect_stdout, redirect_stderr
import hashlib
import io
import json
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

import lab
import iso_metrics
import test_network_check
import test_shared_storage


class IsoMetrics(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.iso = root / 'secret-iso-name.iso'
        self.iso.write_bytes(b'fixture')
        self.report = root / 'metrics.jsonl'
        self.out = io.StringIO()
        self.enterContext(redirect_stdout(self.out))
        self.enterContext(redirect_stderr(self.out))
        self.args = ['lab.py', '--iso', str(self.iso), '--metrics', str(self.report)]
        self.enterContext(patch.object(sys, 'argv', self.args))
        self.node = Mock(side_effect=self.launch)
        self.enterContext(patch.dict(lab.qemu, node=self.node, cluster_lock=nullcontext))
        self.enterContext(patch.object(subprocess, 'run'))
        self.enterContext(patch.object(lab.probe_link, 'connect', return_value=nullcontext()))
        self.cleanup_error = False
        self.vms = []
        self.replies = []
        for name in lab.NAMES[:2]:
            self.replies.extend([(200, dict(mode='standalone', hostname=name)),
                                 (200, dict(access_token='secret-server-token'))])
        self.replies.extend([
            (200, dict(mode='cluster', hostname='secret-ignored')),
            (200, dict(access_token='secret-controller-token')), (200, dict(id='cluster')),
            (200, dict(id='secret-host-1')), (200, dict(id='secret-host-2')),
            (200, [dict(id='secret-host-1', status='online'), dict(id='secret-host-2', status='online')]),
            (200, dict(id='vm')), (409, dict(error='not on shared storage secret-response')),
            (200, dict(vm=dict(host_id='secret-host-1')))])
        for name in lab.NAMES[:2]:
            self.replies.append((200, dict(mode='managed', hostname=name, cluster_url='http://10.77.0.13:9443')))
        self.enterContext(patch.object(lab, 'request_unix', side_effect=self.replies))

    def launch(self, stack, disk, accel, name, options, **kwargs):
        vm = Mock()
        vm.proc.wait.return_value = 0
        vm.proc.poll.return_value = None
        self.vms.append(vm)
        if self.cleanup_error and name == 'Appliance · controller':
            stack.callback(Mock(side_effect=OSError('secret-cleanup-error')))
        console = Mock()
        console.index = lab.NAMES.index(name.split(' · ')[-1])
        return vm, console

    def records(self):
        data = self.report.read_text()
        self.assertNotIn('secret-', data + self.out.getvalue())
        self.assertNotIn('password', data + self.out.getvalue())
        self.assertNotIn('Bearer', data + self.out.getvalue())
        self.assertEqual(stat.S_IMODE(self.report.stat().st_mode), 0o600)
        lines = [json.loads(line) for line in data.splitlines()]
        self.assertEqual(len({row['run'] for row in lines}), 1)
        self.assertEqual(lines[0]['event'], 'start')
        self.assertEqual(lines[-1]['event'], 'result')
        return lines

    def test_regular_acceptance(self):
        lab.cli()
        records = self.records()
        result = records[-1]
        self.assertEqual(result['iso_sha256'], hashlib.sha256(b'fixture').hexdigest())
        self.assertEqual(result['status'], 'passed')
        self.assertIsNone(result['failure'])
        self.assertEqual(result['boot'], 'disk')
        rows = {(r['phase'], r['node']): r for r in records[1:-1]}
        for node in lab.NAMES:
            for name in ['install', 'launch', 'api_ready']:
                row = rows[name, node]
                self.assertEqual(row['status'], 'passed')
                self.assertGreaterEqual(row['duration_ms'], 0)
                self.assertLessEqual(row['offset_ms'] + row['duration_ms'], result['duration_ms'])
            self.assertEqual(rows['api_ready', node]['offset_ms'], rows['launch', node]['offset_ms'])
        for node in lab.NAMES[:2]:
            for name in ['server_login', 'register', 'managed_identity']:
                self.assertEqual(rows[name, node]['http'], {'200': 1})
        self.assertEqual(rows['local_migration_guard', None]['http'], {'409': 1, '200': 1})
        self.assertEqual(records[-2]['phase'], 'cleanup')
        for vm in self.vms[3:]:
            vm.preview.finish.assert_called_once_with(True, 'Cluster-Anbindung geprüft')

    def test_verifier_rejects_truncation_missing_or_mixed_phases(self):
        lab.cli()
        records = self.records()
        self.assertEqual(iso_metrics.verify(records), records[-1])
        for bad in [records[:-1], [records[0], records[-1]], records[:3] + records[2:],
                    [r for r in records if r.get('phase') != 'register'],
                    [records[0], dict(records[1], run='other'), *records[2:]]]:
            with self.assertRaises(ValueError):
                iso_metrics.verify(bad)

    def test_registration_failure_survives_cleanup(self):
        self.replies[8] = (502, dict(error='Authorization: Bearer secret-response'))
        self.cleanup_error = True
        with self.assertRaises(SystemExit) as caught:
            lab.cli()
        self.assertNotIn('secret-', str(caught.exception))
        rows = self.records()
        self.assertEqual(rows[-2]['status'], 'failed')
        self.assertEqual(rows[-1]['failure'], dict(phase='register', node='node2',
                                                    error='check_failed', http={'502': 1}))
        self.assertEqual(rows[-1]['status'], 'failed')

    def test_untrusted_managed_url(self):
        self.replies[-1][1]['cluster_url'] = 'http://user:secret-password@host'
        with self.assertRaises(SystemExit):
            lab.cli()
        self.assertEqual(self.records()[-1]['failure']['phase'], 'managed_identity')

    def test_untrusted_probe_name(self):
        self.replies[0][1]['hostname'] = 'secret-bad-host'
        with self.assertRaises(SystemExit):
            lab.cli()
        self.assertEqual(self.records()[-1]['failure'], dict(phase='api_ready', node='node1',
                                                            error='check_failed', http={'200': 1}))

    def test_interruption_preserves_signal_exit(self):
        self.node.side_effect = SystemExit(143)
        with self.assertRaises(SystemExit) as caught:
            lab.cli()
        self.assertEqual(caught.exception.code, 143)
        self.assertEqual(self.records()[-1]['failure'], dict(phase='install', node='node1',
                                                            error='interrupted'))

    def test_serial_nfs_acceptance_and_missing_handoff(self):
        # Reuse the two offline guest models. Exercise the actual phase
        # boundaries of the lab, guest network checks and storage checks.
        self.args.extend(['--no-slirp', '--shared-nfs'])
        network = test_network_check.NetworkDiagnosis()
        storage = test_shared_storage.StoppedMigration()
        for fixture in (network, storage):
            self.addCleanup(fixture.doCleanups)
            fixture.setUp()
        api = iter(self.replies[5:13])
        real_migrate = lab.shared_storage.migrate

        def migrate():
            real_migrate(storage.api, storage.guest, lab.IPS, 'c', storage.hosts, {})

        def serial(console, command, *args, **kwargs):
            if 'exec 3<>' in command:
                status, response = next(api)
                return f'HTTP/1.0 {status} fixture\r\n\r\n{json.dumps(response)}'
            if 'STATUS=' in command:
                return json.dumps(self.replies[13+console.index][1]) + '\nSTATUS=200'
            if '--max-time 2 ' in command:
                return 'HTTP=200'
            if 'lab-local.raw' in command:
                return ''
            return network.guest(console.index, command)

        with patch.object(lab.shutil, 'which', return_value='fixture'), \
                patch.dict(lab.qemu, expect=Mock()), \
                patch.object(lab.shared_storage, 'serial_boot', return_value=[]), \
                patch.object(lab.shared_storage, 'migrate', side_effect=lambda *a: migrate()), \
                patch.object(lab, 'shell', side_effect=serial):
            lab.cli()
        records = self.records()
        self.assertTrue(iso_metrics.verify(records)['shared_nfs'])
        self.assertTrue(storage.moved)
        self.assertEqual(len(network.calls), 8)
        with self.assertRaisesRegex(ValueError, 'cold_handoff'):
            iso_metrics.verify([r for r in records if r.get('phase') != 'cold_handoff'])

    def test_serial_nfs_failure_is_attributed_to_controller(self):
        self.args.extend(['--no-slirp', '--shared-nfs'])
        api = iter(self.replies[5:13])

        def serial(console, command, *args, **kwargs):
            if 'exec 3<>' in command:
                status, response = next(api)
                return f'HTTP/1.0 {status} fixture\r\n\r\n{json.dumps(response)}'
            if 'exportfs' in command:
                raise RuntimeError('secret-terminal-output')
            return ''

        with patch.object(lab.shutil, 'which', return_value='fixture'), \
                patch.dict(lab.qemu, expect=Mock()), \
                patch.object(lab.shared_storage, 'serial_boot', return_value=[]), \
                patch.object(lab.network_check, 'diagnose'), patch.object(lab, 'shell', side_effect=serial):
            with self.assertRaises(SystemExit):
                lab.cli()
        rows = self.records()
        self.assertEqual(rows[-1]['boot'], 'serial_kernel')
        self.assertTrue(rows[-1]['shared_nfs'])
        self.assertFalse(rows[-1]['slirp'])
        self.assertEqual(rows[-1]['failure'], dict(phase='nfs_export', node='controller', error='check_failed'))
        self.assertEqual(rows[-2]['phase'], 'cleanup')
        lab.request_unix.assert_not_called()

    def test_timeout_without_output_file(self):
        del self.args[-2:]
        self.node.side_effect = subprocess.TimeoutExpired('secret-command', 7)
        with self.assertRaises(SystemExit):
            lab.cli()
        lines = self.out.getvalue().splitlines()
        self.assertNotIn('secret-', self.out.getvalue())
        self.assertTrue(lines[-1].startswith('ISO_METRIC '))
        self.assertEqual(json.loads(lines[-1].split(' ', 1)[1])['failure'],
                         dict(phase='install', node='node1', error='timeout'))

    def test_output_is_exclusive_before_any_boot(self):
        self.report.write_text('keep')
        with self.assertRaisesRegex(SystemExit, 'already exists'):
            lab.cli()
        self.assertEqual(self.report.read_text(), 'keep')
        self.node.assert_not_called()

    def test_busy_before_any_boot(self):
        with patch.dict(lab.qemu, cluster_lock=Mock(side_effect=SystemExit('Labor belegt'))):
            with self.assertRaisesRegex(SystemExit, 'Labor belegt'):
                lab.cli()
        self.node.assert_not_called()
        self.assertEqual(self.records()[-1]['failure'], dict(phase='lock', node=None, error='busy'))

    def test_cleanup_failure_cannot_pass(self):
        self.cleanup_error = True
        with self.assertRaises(SystemExit):
            lab.cli()
        result = self.records()[-1]
        self.assertEqual(result['status'], 'failed')
        self.assertEqual(result['failure'], dict(phase='cleanup', node=None, error='io'))
