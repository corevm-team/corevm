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
            (200, dict(id='vm')), (409, dict(error='CoreSAN Disk(0): expected /vmm/san/<volume>/<file> secret-response')),
            (200, dict(vm=dict(host_id='secret-host-1')))])
        for name in lab.NAMES[:2]:
            self.replies.append((200, dict(mode='managed', hostname=name, cluster_url='http://10.77.0.13:9443')))
        self.enterContext(patch.object(lab, 'request_unix', side_effect=self.replies))

    def launch(self, stack, disk, accel, name, options, **kwargs):
        vm = Mock()
        vm.proc.wait.return_value = 0
        vm.proc.poll.return_value = None
        self.vms.append(vm)
        vm.preview.key = f"{len(self.vms):032x}"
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
        with self.assertRaises(ValueError):
            iso_metrics.verify(records, require_scenario='iso_serial')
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
        for vm in self.vms[:3]:
            vm.preview.step.assert_called_with('Installation bestanden · Cluster-Anbindung geprüft · Testgäste beendet')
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
        self.vms[5].preview.finish.assert_called_once_with(False, 'Registrierung fehlgeschlagen')
        self.assertNotIn('secret-', str(self.vms[5].preview.mock_calls))
        self.assertEqual(rows[-1]['failure'], dict(phase='register', node='node2',
                                                    error='check_failed', http={'502': 1}))
        self.assertEqual(rows[-1]['status'], 'failed')

        self.assertEqual(iso_metrics.controller_failure_summary(rows), dict(
            failed_node='node2', last_successful_coresan=None, host_reboot='not_started', cleanup='failed'))

    def test_registration_abort_reports_last_coresan_before_requested_reboot(self):
        self.replies[8] = (502, dict(error='secret-response'))
        with self.assertRaises(SystemExit):
            self.serial_run(reboot=True)
        rows = self.records()
        result = rows[-1]
        self.assertIs(result['reboot_host'], True)
        expected = dict(failed_node='node2', last_successful_coresan=dict(phase='coresan_boot', node='controller'),
                        host_reboot='not_started', cleanup='passed')
        self.assertEqual(result['registration_progress'], expected)
        self.assertEqual(iso_metrics.controller_failure_summary(rows), expected)
        with self.assertRaises(ValueError):
            iso_metrics.verify(rows)
        result.pop('registration_progress')
        self.assertEqual(iso_metrics.controller_failure_summary(rows), expected)
        with patch.dict(result, registration_progress={'secret': 'forged'}):
            self.assertIsNone(iso_metrics.controller_failure_summary(rows))
        boot = next(row for row in rows if row.get('phase') == 'coresan_boot')
        for change in (dict(run='foreign'), dict(iso_sha256='foreign'),
                       dict(status='failed'), dict(phase='host_reboot')):
            with patch.dict(boot, change):
                self.assertIsNone(iso_metrics.controller_failure_summary(rows))
        self.assertIsNone(iso_metrics.controller_failure_summary(rows[:-2]+rows[-1:]))

    def test_first_host_registration_interrupted(self):
        self.replies[7] = KeyboardInterrupt()
        with self.assertRaises(KeyboardInterrupt):
            self.serial_run(reboot=True)
        rows = self.records()
        self.assertEqual(rows[-1]['failure']['error'], 'interrupted')
        self.assertEqual(iso_metrics.controller_failure_summary(rows)['failed_node'], 'node1')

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
        for vm in self.vms[:3]:
            vm.preview.step.assert_called_with('Installation bestanden · Gesamttest fehlgeschlagen · Bereinigung unbestätigt')

    @staticmethod
    def host_log(second):
        return [dict(id=f'secret-host-{i+1}', cluster_id='cluster', hostname=f'node{i+1}',
                     address=f'http://10.77.0.{11+i}:8443', status='online', connection_state='connected',
                     san_enabled=True, san_node_id=f'11223344-1122-4334-8112-12345678901{i}',
                     last_heartbeat=f'2026-12-26 20:00:{second:02d}') for i in range(2)]

    def serial_run(self, duplicate=False, reboot=False, boot_error=None, change=None, reboot_error=None, same_boot=False, reboot_ticks=(12, 13, 14), reboot_error_node=0, disconnect=None):
        self.args.append('--diagnose-network')
        boot_ids = iter(['11223344-1122-4334-8112-123456789011', '11223344-1122-4334-8112-123456789012'])
        self.enterContext(patch.object(lab.time, 'sleep'))
        if reboot:
            self.args.append('--reboot-host')
            self.replies[-2:-2] = [(200, self.host_log(t)) for t in reboot_ticks]
            if '--check-san-inventory' in self.args:
                self.replies.insert(-2, (200, []))
        logs = []
        for tick in range(45 if change else 2):
            rows = self.host_log(10 + tick)
            if change:
                change(rows)
            logs.append((200, rows[::-1]))
        self.replies[9:10] = logs

        seen_first_boot = False

        def serial(console, command, **kwargs):
            nonlocal seen_first_boot
            if disconnect == 'node2' and command.startswith('python3 -IB') and console.index == 1:
                raise lab.SerialFrameError('secret-link')
            if disconnect == 'reboot' and command.endswith('/boot_id'):
                raise lab.SerialFrameError('secret-link')
            if disconnect == 'local_disk' and command.startswith('set -C;'):
                raise lab.SerialFrameError('secret-link')
            if command.startswith('/opt/vmm/check-guest-ovmf'):
                self.assertNotIn('--stage', command)
                self.assertEqual(command.split('sha256sum ')[1].split(), list(iso_metrics.OVMF['files']))
                return self.firmware_reply()
            if command.startswith("grep '^BUILD_TIMESTAMP="):
                return 'BUILD_TIMESTAMP="' + getattr(self, 'installed', '20261226T204942Z') + '"'
            if '127.0.0.1:7443/api/status' in command:
                index = console.index
                self.assertIn(index, (0, 1))
                return json.dumps(dict(running=True, hostname=lab.NAMES[index],
                                       node_id=f'11223344-1122-4334-8112-12345678901{index}',
                                       volumes=[])) + '\nSTATUS=200'
            if command.endswith('/boot_id'):
                return '11223344-1122-4334-8112-123456789011' if same_boot else next(boot_ids)
            if command.startswith('python3 -IB'):
                index = console.index
                role = 'Cluster' if index == 2 else 'Server'
                self.assertTrue(kwargs['probe'])
                self.assertTrue(command.endswith(f'{role} {lab.NAMES[index]}'))
                if index == reboot_error_node and reboot_error and seen_first_boot:
                    return reboot_error
                if index == 2:
                    seen_first_boot = True
                if index == 0 and boot_error:
                    return boot_error
                return 'SAN-BOOT 11223344-1122-4334-8112-12345678901' + str(0 if duplicate else index)
            return ''

        def network(*args, **kwargs):
            for name in lab.NAMES:
                for other in lab.NAMES:
                    if name != other:
                        with iso_metrics.phase('guest_http', name, peer=other):
                            pass
                if name != 'controller':
                    with iso_metrics.phase('guest_login', 'controller', peer=name):
                        pass

        with patch.object(lab.shared_storage, 'serial_boot', return_value=[]), \
                patch.dict(lab.qemu, expect=Mock()), patch.object(lab, 'shell', side_effect=serial), \
                patch.object(lab.network_check, 'diagnose', network):
            lab.cli()

    def test_installed_coresan_boot_required_for_all_enabled_roles(self):
        self.serial_run()
        rows = self.records()
        self.assertEqual(iso_metrics.verify(rows, require_scenario='iso_serial')['boot'], 'serial_kernel')
        self.assertNotIn('11223344-', self.report.read_text())
        checks = [r for r in rows if r.get('phase') == 'coresan_boot']
        self.assertEqual([r['role'] for r in checks], ['Server', 'Server', 'Cluster'])
        for change in (dict(node_sha256=checks[0]['node_sha256']), dict(role='Server'), dict(volumes=1),
                       dict(persistence='missing'), dict(unit='inactive'), dict(management_uds='missing'),
                       dict(disk_uds='listening')):
            with patch.dict(checks[2], change), self.assertRaises(ValueError):
                iso_metrics.verify(rows)
        with self.assertRaises(ValueError):
            iso_metrics.verify([r for r in rows if r is not checks[2]])

    def test_duplicate_boot_identity_stops_before_registration(self):
        with self.assertRaises(SystemExit):
            self.serial_run(duplicate=True)
        rows = self.records()
        self.assertEqual(rows[-1]['failure']['phase'], 'coresan_boot')
        self.assertEqual(rows[-1]['failure']['node'], 'node2')
        self.assertEqual(rows[-1]['failure']['error'], 'san_node_id_duplicate')
        self.assertNotIn('register', [r.get('phase') for r in rows])

    def test_reboot_reorders_controller_rows_by_host_id(self):
        real = lab.registered_heartbeat

        def reversed_after(api, *args, **kwargs):
            if kwargs.get('before') and kwargs.get('fresh', True):
                return real(lambda route: api(route)[::-1], *args, **kwargs)
            return real(api, *args, **kwargs)

        with patch.object(lab, 'registered_heartbeat', side_effect=reversed_after):
            self.serial_run(reboot=True)
        rows = self.records()
        iso_metrics.verify(rows, require_scenario='iso_reboot')
        after = next(row for row in rows if row.get('phase') == 'registered_after')
        expected = [r['stored_node_sha256'] for r in rows if r.get('phase') in
                    ('coresan_reboot', 'coresan_recheck') and r.get('node') != 'controller']
        self.assertEqual(after['registered_sha256'], expected)
        with patch.dict(after, registered_sha256=expected[::-1]), self.assertRaises(ValueError):
            iso_metrics.verify(rows, require_scenario='iso_reboot')

    def test_reboot_rejects_swapped_identities_for_unchanged_host_ids(self):
        hosts = self.host_log(14)
        ids = [row['id'] for row in hosts]
        identities = [row['san_node_id'] for row in hosts]
        hosts[0]['san_node_id'], hosts[1]['san_node_id'] = identities[::-1]
        api = Mock(return_value=hosts[::-1])
        with self.assertRaises(iso_metrics.RegistrationError) as failure:
            lab.registered_heartbeat(api, 'cluster', ids, identities, before=[lab.datetime(2026, 12, 26, 20, 0, 12)] * 2)
        self.assertEqual(failure.exception.args, ('san_node_id_changed', 'node1'))
        api.assert_called_once_with('hosts')

    def test_serial_disconnect_during_second_identity(self):
        with self.assertRaises(SystemExit):
            self.serial_run(reboot=True, disconnect='node2')
        rows = self.records()
        self.assertEqual(rows[-1]['failure'], dict(phase='coresan_boot', node='node2',
                          error='san_serial_frame_invalid', last_coresan_node='node1'))
        self.vms[5].preview.finish.assert_called_once_with(
            False, 'Serielle Prüfung fehlgeschlagen · CoreSAN zuletzt bestätigt auf node1')
        self.assertNotIn('secret-', self.report.read_text())

    def test_disconnect_after_heartbeat_keeps_reboot_diagnosis(self):
        with self.assertRaises(SystemExit):
            self.serial_run(reboot=True, disconnect='reboot')
        self.assertEqual(self.records()[-1]['failure'], dict(phase='host_reboot', node='node1',
                          error='serial_frame_invalid'))
        self.vms[4].preview.finish.assert_called_once_with(False, 'Neustart nicht bestätigt')

    def test_serial_disconnect_before_first_heartbeat(self):
        with self.assertRaises(SystemExit):
            self.serial_run(reboot=True, disconnect='local_disk')
        rows = self.records()
        self.assertEqual(rows[-2]['status'], 'passed')
        self.assertEqual(rows[-1]['status'], 'failed')
        self.assertEqual(rows[-2]['phase'], 'cleanup')
        self.assertEqual(rows[-1]['failure'], dict(phase='local_disk', node='node1',
                          error='serial_frame_invalid', last_coresan_node='controller'))
        self.vms[4].preview.finish.assert_called_once_with(
            False, 'Serielle Prüfung fehlgeschlagen · CoreSAN zuletzt bestätigt auf controller')
        self.assertNotIn('secret-', self.report.read_text())
        self.assertNotIn('secret-', str(self.vms[4].preview.mock_calls))
        self.assertFalse(any(r.get('phase') == 'heartbeats' for r in rows))
        with self.assertRaises(ValueError):
            iso_metrics.verify(rows, require_scenario='iso_reboot')

    def test_registered_host_reboot_retains_identity_and_registration(self):
        with patch.object(lab.time, 'sleep'):
            self.serial_run(reboot=True)
        rows = self.records()
        iso_metrics.verify(rows, require_scenario='iso_reboot')
        self.assertEqual(len(self.vms), 6)
        self.assertEqual(sum(r.get('phase') == 'register' for r in rows), 2)
        after = next(r for r in rows if r.get('phase') == 'coresan_reboot')
        with patch.dict(after, node_sha256='0'*64), self.assertRaises(ValueError):
            iso_metrics.verify(rows)
        with self.assertRaises(ValueError):
            iso_metrics.verify([r for r in rows if r.get('phase') != 'registered_after'])

    def test_recheck_all_stored_ids_after_single_reboot(self):
        self.serial_run(reboot=True)
        rows = self.records()
        initial = [r for r in rows if r.get('phase') == 'coresan_boot']
        later = [r for r in rows if r.get('phase') in ('coresan_reboot', 'coresan_recheck')]
        self.assertEqual([r['node'] for r in later], list(lab.NAMES))
        self.assertEqual(len({r['stored_node_sha256'] for r in initial}), 3)
        for before, after in zip(initial, later):
            self.assertEqual(before['node_sha256'], after['stored_node_sha256'])
            for row in (before, after):
                with patch.dict(row, stored_node_sha256='0'*64), self.assertRaises(ValueError):
                    iso_metrics.verify(rows)
            with self.assertRaises(ValueError):
                iso_metrics.verify([r for r in rows if r is not after])

    def assert_diagnostic(self, code, node, stage='heartbeats'):
        rows = self.records()
        result = rows[-1]
        self.assertEqual(result['status'], 'failed')
        error = result['failure']
        self.assertEqual((error['error'], error['node'], error['phase']), (code, node, stage))
        self.assertEqual(iso_metrics.registration_diagnostic(rows), f'CoreSAN {stage} / {node} / {code}')
        self.assertEqual(rows[-2]['phase'], 'cleanup')
        failed = next(row for row in rows if row.get('phase') == stage and row['status'] == 'failed')
        self.assertEqual((failed['error'], failed['node']), (code, node))
        self.assertNotIn('11223344-', self.report.read_text())
        if stage == 'registered_after':
            for name in ('local_provision', 'host_reboot', 'coresan_reboot'):
                self.assertEqual([r['status'] for r in rows if r.get('phase') == name], ['passed'])
            self.assertFalse(any(row.get('phase') == 'management' for row in rows))
        else:
            self.assertFalse(any(row.get('phase') in ('local_provision', 'host_reboot') for row in rows))
        with self.assertRaises(ValueError):
            iso_metrics.verify(rows)

    def test_missing_service_precedes_server_timeout(self):
        with self.assertRaises(SystemExit):
            self.serial_run(reboot=True, boot_error='SAN-FAIL unit')
        self.assert_diagnostic('san_service_missing', 'node1', 'coresan_boot')
        self.assertFalse(any(r.get('phase') == 'services' for r in self.records()))

    def test_failed_probe_does_not_confirm_controller(self):
        with self.assertRaises(SystemExit):
            self.serial_run(boot_error='SAN-FAIL node_id')
        self.assert_diagnostic('san_node_id_invalid', 'node1', 'coresan_boot')
        rows = self.records()
        self.assertEqual(iso_metrics.boot_failure_summary(rows), dict(
            node1='failed', node2='untested', controller='untested', registration='skipped', cleanup='passed'))
        for row in rows:
            row.pop('probe_protocol')
        self.assertEqual(iso_metrics.boot_failure_summary(rows)['cause'], 'legacy_probe_or_uuid')
        rows.pop(-2)
        self.assertEqual(iso_metrics.boot_failure_summary(rows)['cleanup'], 'untested')
        rows[0]['run'] = 'foreign'
        self.assertIsNone(iso_metrics.boot_failure_summary(rows))

    def test_short_uuid_is_probe_failure(self):
        with self.assertRaises(SystemExit):
            self.serial_run(boot_error='SAN-BOOT 11223344-1122-4334-8112-12345678901')
        self.assert_diagnostic('san_boot_probe_failed', 'node1', 'coresan_boot')

    def test_preboot_responses_cannot_prove_reconnect(self):
        # The previous code accepted 11 -> 12 although both preceded reboot.
        with self.assertRaises(SystemExit):
            self.serial_run(reboot=True, reboot_ticks=[12, 11] + [12] * 44)
        self.assert_diagnostic('san_heartbeat_stale', 'node1', 'registered_after')

    def test_interrupt_between_recheck_and_registration(self):
        check = lab.check_appliance_san

        def stop_after_recheck(*args, **kwargs):
            identities = check(*args, **kwargs)
            if kwargs.get('previous') is not None:
                raise KeyboardInterrupt
            return identities

        with patch.object(lab, 'check_appliance_san', side_effect=stop_after_recheck), self.assertRaises(KeyboardInterrupt):
            self.serial_run(reboot=True)
        rows = self.records()
        result = rows[-1]
        self.assertEqual(result['failure']['error'], 'interrupted')
        self.assertFalse(any(row.get('phase') == 'registered_after' for row in rows))
        expected = dict(host_reboot='passed', registered_after='unobserved', cleanup='passed',
                        last_successful_coresan=dict(phase='coresan_recheck', node='controller'))
        self.assertEqual(iso_metrics.controller_failure_summary(rows), expected)
        self.assertEqual(result.pop('registration_progress'), expected)
        self.assertEqual(iso_metrics.controller_failure_summary(rows), expected)
        with self.assertRaises(ValueError):
            iso_metrics.verify(rows, require_scenario='iso_reboot')
        for change in (dict(status='failed'), dict(run='foreign'), dict(node='node2')):
            with patch.dict(rows[-3], change):
                self.assertIsNone(iso_metrics.controller_failure_summary(rows))
        with patch.dict(result['failure'], error='timeout'):
            self.assertIsNone(iso_metrics.controller_failure_summary(rows))
        self.assertIsNone(iso_metrics.controller_failure_summary(rows[:-3] + rows[-2:]))

    def test_interrupted_registration_after_successful_recheck(self):
        real = lab.registered_heartbeat
        def interrupt(*args, **kwargs):
            if kwargs.get('before') and kwargs.get('fresh', True):
                raise KeyboardInterrupt
            return real(*args, **kwargs)
        with patch.object(lab, 'registered_heartbeat', side_effect=interrupt), self.assertRaises(KeyboardInterrupt):
            self.serial_run(reboot=True)
        rows = self.records()
        result = rows[-1]
        self.assertEqual(result['failure']['error'], 'interrupted')
        expected = dict(failed_node='node1', failed_phase='registered_after', host_reboot='passed',
                        last_successful_coresan=dict(phase='coresan_recheck', node='controller'), cleanup='passed')
        self.assertEqual(result['registration_progress'], expected)
        self.assertEqual(iso_metrics.controller_failure_summary(rows), expected)
        with self.assertRaises(ValueError):
            iso_metrics.verify(rows)
        result.pop('registration_progress')
        self.assertEqual(iso_metrics.controller_failure_summary(rows), expected)
        # A consistent failure label cannot move the actual reboot to a different host.
        with patch.dict(result['failure'], node='node2'), patch.dict(rows[-3], node='node2'):
            self.assertIsNone(iso_metrics.controller_failure_summary(rows))
        for check in [r for r in rows if r.get('phase') == 'coresan_recheck']:
            for change in (dict(status='failed'), dict(run='foreign')):
                with patch.dict(check, change):
                    self.assertIsNone(iso_metrics.controller_failure_summary(rows))
        self.assertIsNone(iso_metrics.controller_failure_summary(rows[:-3] + rows[-2:]))

    def test_cached_samples_then_real_update(self):
        self.serial_run(reboot=True, reboot_ticks=[12, 11, 12, 13])
        rows = self.records()
        iso_metrics.verify(rows, require_scenario='iso_reboot')
        after = next(r for r in rows if r.get('phase') == 'registered_after')
        self.assertEqual(after['http'], {'200': 3})
        for change in (dict(heartbeat=after['first_after_boot']), dict(first_after_boot=[]),
                       dict(first_after_boot=['2026-12-26T20:00:11'] * 2)):
            with patch.dict(after, change), self.assertRaises(ValueError):
                iso_metrics.verify(rows)

    def test_fixed_probe_failure_codes(self):
        for label, code in [('imports', 'san_probe_import_failed'), ('api', 'san_status_api_failed'),
                            ('db_read', 'san_database_unreadable'), ('header', 'san_database_invalid')]:
            with self.subTest(label=label), self.assertRaises(iso_metrics.RegistrationError) as err:
                lab.boot_identity('SAN-FAIL ' + label, 'node1', [])
            self.assertEqual(err.exception.code, code)

    def test_status_timeout_is_not_an_identity_failure(self):
        with self.assertRaises(SystemExit):
            self.serial_run(boot_error='SAN-FAIL api_timeout')
        self.assert_diagnostic('san_status_timeout', 'node1', 'coresan_boot')
        self.vms[4].preview.finish.assert_called_once_with(
            False, 'CoreSAN aktiv · Zeitlimit der Statusabfrage erreicht')

    def test_stored_id_mismatch_stops_before_registration(self):
        with self.assertRaises(SystemExit):
            self.serial_run(boot_error='SAN-FAIL stored_id')
        self.assert_diagnostic('san_stored_id_mismatch', 'node1', 'coresan_boot')
        self.assertFalse(any(row.get('phase') == 'register' for row in self.records()))

    def test_missing_guest_identity(self):
        with self.assertRaises(SystemExit) as failure:
            self.serial_run(boot_error='SAN-FAIL missing_id')
        self.assertEqual(str(failure.exception), 'CoreSAN coresan_boot / node1 / san_node_id_missing. Check the phase log.')
        self.assert_diagnostic('san_node_id_missing', 'node1', 'coresan_boot')

    def test_invalid_identity_after_reboot(self):
        with self.assertRaises(SystemExit) as failure:
            self.serial_run(reboot=True, reboot_error='SAN-FAIL node_id')
        self.check_identity_summary(failure, 'coresan_reboot', 'node1', 'san_node_id_invalid', 4)

    def test_stored_identity_recheck_on_controller(self):
        with self.assertRaises(SystemExit) as failure:
            self.serial_run(reboot=True, reboot_error='SAN-FAIL stored_id', reboot_error_node=2)
        self.check_identity_summary(failure, 'coresan_recheck', 'controller', 'san_stored_id_mismatch', 3)

    def check_identity_summary(self, failure, stage, node, code, preview):
        label = f'CoreSAN {stage} / {node} / {code}'
        self.assertEqual(str(failure.exception), label + '. Check the phase log.')
        self.assertEqual(iso_metrics.registration_diagnostic(self.records()), label)
        self.vms[preview].preview.finish.assert_called_once_with(False, label)

    def test_untrusted_probe_diagnostic_is_not_logged(self):
        with self.assertRaises(SystemExit) as failure:
            self.serial_run(boot_error='SAN-FAIL unit secret-credential')
        self.assertEqual(str(failure.exception), 'CoreSAN coresan_boot / node1 / san_boot_probe_failed. Check the phase log.')
        self.assert_diagnostic('san_boot_probe_failed', 'node1', 'coresan_boot')

    def test_controller_not_reporting_running_service(self):
        with self.assertRaises(SystemExit):
            self.serial_run(change=lambda hosts: hosts[1].update(san_enabled=False, san_node_id=''))
        self.assert_diagnostic('san_not_reported', 'node2')

    def test_controller_missing_id(self):
        with self.assertRaises(SystemExit):
            self.serial_run(change=lambda hosts: hosts[1].pop('san_node_id'))
        self.assert_diagnostic('san_node_id_missing', 'node2')

    def test_controller_duplicated_id(self):
        with self.assertRaises(SystemExit):
            self.serial_run(change=lambda hosts: hosts[1].update(san_node_id=hosts[0]['san_node_id']))
        self.assert_diagnostic('san_node_id_duplicate', 'node2')

    def test_controller_replaced_id(self):
        with self.assertRaises(SystemExit):
            self.serial_run(change=lambda hosts: hosts[0].update(san_node_id='secret-wrong-id'))
        self.assert_diagnostic('san_node_id_changed', 'node1')

    def test_stale_heartbeat_before_reboot(self):
        with self.assertRaises(SystemExit):
            self.serial_run(reboot=True, change=lambda hosts: hosts[1].update(last_heartbeat='2026-12-26 20:00:10'))
        self.assert_diagnostic('san_heartbeat_stale', 'node2')

    def test_missing_heartbeat(self):
        with self.assertRaises(SystemExit):
            self.serial_run(change=lambda hosts: hosts[0].update(last_heartbeat=None))
        self.assert_diagnostic('san_heartbeat_missing', 'node1')

    def test_registration_evidence_cannot_be_substituted(self):
        self.serial_run(reboot=True)
        rows = self.records()
        for name in ('heartbeats', 'registered_before', 'registered_after'):
            row = next(r for r in rows if r.get('phase') == name)
            for change in (dict(registered_sha256=row['registered_sha256'][::-1]), dict(http={'200': 0})):
                with patch.dict(row, change), self.assertRaises(ValueError):
                    iso_metrics.verify(rows)

    def test_bad_log_cannot_inject_diagnostic(self):
        with self.assertRaises(SystemExit):
            self.serial_run(boot_error='SAN-FAIL missing_id')
        rows = self.records()
        for change in (dict(error='secret-error'), dict(node='secret-host'),
                       dict(phase='secret-phase'), dict(error='san_heartbeat_stale')):
            with patch.dict(rows[-1]['failure'], change):
                self.assertIsNone(iso_metrics.registration_diagnostic(rows))

    def test_after_reboot_stale_second_host_is_identified(self):
        rows = self.host_log(11)
        responses = [rows, self.host_log(12)]
        responses[1][1]['last_heartbeat'] = rows[1]['last_heartbeat']
        api = Mock(side_effect=responses[:1] + responses[1:]*44)
        with patch.object(lab.time, 'sleep'), self.assertRaises(iso_metrics.RegistrationError) as failure:
            lab.registered_heartbeat(api, 'cluster', [h['id'] for h in rows], [h['san_node_id'] for h in rows])
        self.assertEqual(failure.exception.args, ('san_heartbeat_stale', 'node2'))

    def test_delayed_first_registration_can_recover(self):
        def change(rows):
            if rows[0]['last_heartbeat'].endswith(':10'):
                rows[0].update(san_enabled=False, san_node_id='')
        logs = [self.host_log(t) for t in (10, 11, 12)]
        change(logs[0])
        api = Mock(side_effect=logs)
        with patch.object(lab.time, 'sleep'):
            lab.registered_heartbeat(api, 'cluster', [h['id'] for h in logs[1]],
                                     [h['san_node_id'] for h in logs[1]])
        self.assertEqual(api.call_count, 3)

    def test_existing_image_without_marker_contract(self):
        with patch.object(lab.shared_storage, 'check_first_boot_marker') as inspect:
            self.serial_run(reboot=True)
        inspect.assert_not_called()
        rows = self.records()
        iso_metrics.verify(rows, require_scenario='iso_reboot')
        self.assertNotIn('require_first_boot_marker', rows[-1])
        for flag in ('require_first_boot_marker', 'require_iso_sha256', 'check_san_inventory'):
            with self.subTest(flag=flag), self.assertRaises(ValueError):
                iso_metrics.verify(rows, **{flag: True})

    def test_marker_lifecycle_and_tampered_logs(self):
        self.args.append('--require-first-boot-marker')
        with patch.object(lab.shared_storage, 'check_first_boot_marker') as inspect:
            self.serial_run(reboot=True)
        self.assertEqual(inspect.call_count, 3)
        rows = self.records()
        iso_metrics.verify(rows, require_first_boot_marker=True, require_scenario='iso_reboot')
        checks = [r for r in rows if 'first_boot_marker' in r]
        self.assertEqual([r['first_boot_marker'] for r in checks], ['sole_empty_file']*3 + ['absent']*6)
        for row in checks:
            with self.subTest(stage=row['phase'], host=row['node']):
                with self.assertRaises(ValueError):
                    iso_metrics.verify([r for r in rows if r is not row])
                with patch.dict(row, first_boot_marker='present'), self.assertRaises(ValueError):
                    iso_metrics.verify(rows)
                with patch.dict(row, require_first_boot_marker=False), self.assertRaises(ValueError):
                    iso_metrics.verify(rows)
        bad = rows.copy()
        idx = bad.index(checks[0])
        bad[idx], bad[idx-1] = bad[idx-1], bad[idx]
        with self.assertRaises(ValueError):
            iso_metrics.verify(bad)

    def test_marker_missing_on_install_stops_before_launch(self):
        self.args.append('--require-first-boot-marker')
        with patch.object(lab.shared_storage, 'check_first_boot_marker', side_effect=RuntimeError), self.assertRaises(SystemExit):
            self.serial_run(reboot=True)
        rows = self.records()
        self.assertEqual(rows[-1]['failure']['phase'], 'installer_marker')
        self.assertNotIn('launch', [row.get('phase') for row in rows])

    def test_marker_survives_first_boot(self):
        self.args.append('--require-first-boot-marker')
        with patch.object(lab.shared_storage, 'check_first_boot_marker'), self.assertRaises(SystemExit):
            self.serial_run(reboot=True, boot_error='SAN-FAIL marker')
        self.assert_diagnostic('san_marker_remaining', 'node1', 'coresan_boot')

    def test_marker_reappears_after_reboot(self):
        self.args.append('--require-first-boot-marker')
        with patch.object(lab.shared_storage, 'check_first_boot_marker'), self.assertRaises(SystemExit):
            self.serial_run(reboot=True, reboot_error='SAN-FAIL marker')
        rows = self.records()
        self.assertEqual(rows[-1]['failure']['phase'], 'coresan_reboot')
        self.assertEqual(rows[-1]['failure']['error'], 'san_marker_remaining')
        with self.assertRaises(ValueError):
            iso_metrics.verify(rows, require_first_boot_marker=True)

    def test_marker_option_requires_reboot(self):
        self.args.extend(['--diagnose-network', '--require-first-boot-marker'])
        with self.assertRaises(SystemExit):
            lab.cli()
        self.node.assert_not_called()

    def publication(self, stamp='20261226T204942Z', name=None, digest=None):
        checksum = digest or hashlib.sha256(self.iso.read_bytes()).hexdigest()
        text = f'{checksum}  {name or self.iso.name}\n'
        if stamp is not None:
            text += f'# BUILD_TIMESTAMP={stamp}\n'
        self.iso.with_suffix('.iso.sha256').write_text(text)
        self.args.append('--require-iso-sha256')

    @staticmethod
    def firmware_reply():
        return json.dumps(iso_metrics.OVMF, indent=2) + ''.join(
            f"\n{entry['sha256']}  {name}" for name, entry in iso_metrics.OVMF['files'].items())

    def test_guest_ovmf_serial_only(self):
        self.args.append('--check-guest-ovmf')
        with self.assertRaises(SystemExit):
            lab.cli()
        self.node.assert_not_called()

    def test_old_firmware_iso_rejected_before_launch(self):
        self.publication()
        self.args.extend(['--check-guest-ovmf', '--no-slirp'])
        with patch.object(iso_metrics, 'PRE_OVMF_ISO', hashlib.sha256(self.iso.read_bytes()).hexdigest()):
            self.publication_rejected()

    def test_ovmf_receipt_and_file_hashes_are_independent(self):
        reply = self.firmware_reply()
        for bad in (reply.replace('deb12u2', 'secret-version'), reply[:-1], reply + ' secret-extra',
                    reply.replace('  OVMF.fd', '  secret-file'), reply.replace('{', '{"suite":"bookworm",', 1)):
            with patch.object(lab, 'shell', return_value=bad), self.assertRaises(RuntimeError) as err:
                lab.check_guest_ovmf(Mock())
            self.assertNotIn('secret', str(err.exception))

    def test_future_ovmf_installed_files_only(self):
        self.installed = '20261227T204942Z'
        self.publication(self.installed)
        self.args.append('--check-guest-ovmf')
        self.serial_run()
        rows = self.records()
        iso_metrics.verify(rows, check_guest_ovmf=True)
        checks = [r for r in rows if r.get('phase') == 'guest_ovmf']
        self.assertEqual([r['node'] for r in checks], list(lab.NAMES))
        self.assertEqual(len(self.vms), 6)
        for change in (dict(scope='boot'), dict(firmware={}), dict(run='another')):
            with patch.dict(checks[0], change), self.assertRaises(ValueError):
                iso_metrics.verify(rows, check_guest_ovmf=True)
        with self.assertRaises(ValueError):
            iso_metrics.verify([r for r in rows if r is not checks[-1]], check_guest_ovmf=True)
        with patch.object(iso_metrics, 'PRE_OVMF_ISO', rows[-1]['iso_sha256']), self.assertRaises(ValueError):
            iso_metrics.verify(rows, check_guest_ovmf=True)

    def test_future_image_combined_acceptance(self):
        self.installed = '20261227T204942Z'
        self.publication(self.installed)
        self.args.extend(['--require-first-boot-marker', '--check-san-inventory', '--check-guest-ovmf'])
        with patch.object(lab.shared_storage, 'check_first_boot_marker'):
            self.serial_run(reboot=True)
        rows = self.records()
        result = iso_metrics.verify(rows, require_scenario='iso_reboot', require_first_boot_marker=True,
                                    require_iso_sha256=True, check_san_inventory=True, check_guest_ovmf=True)
        self.assertEqual(result['iso_sha256'], result['checksum_iso_sha256'])
        self.assertEqual(result['build_timestamp'], self.installed)
        checks = [r for r in rows if r.get('phase') == 'san_inventory']
        self.assertEqual([r['node'] for r in checks], ['controller', 'node1', 'node2'])
        self.assertTrue(all(r['inventory'] == 'empty' and r['disk_io'] == 'untested' for r in checks))
        for change in (dict(volume_count=1), dict(disk_io='verified'), dict(inventory='listed')):
            with patch.dict(checks[1], change), self.assertRaises(ValueError):
                iso_metrics.verify(rows)
        for omit in ('guest_ovmf', 'san_inventory', 'reboot_build', 'installed_build'):
            with self.assertRaises(ValueError):
                iso_metrics.verify([r for r in rows if r.get('phase') != omit])
        with patch.dict(result, checksum_iso_sha256='0'*64), self.assertRaises(ValueError):
            iso_metrics.verify(rows)

    def publication_rejected(self):
        with self.assertRaises(SystemExit):
            lab.cli()
        self.node.assert_not_called()
        self.assertEqual(self.records()[-1]['failure']['phase'], 'iso_check')

    def test_builder_checksum_required_before_launch(self):
        self.args.append('--require-iso-sha256')
        self.publication_rejected()

    def test_other_image_rejected_before_launch(self):
        self.publication(digest='b'*64)
        self.publication_rejected()

    def test_wrong_iso_name_before_launch(self):
        self.publication(name='another.iso')
        self.publication_rejected()

    def test_missing_timestamp_before_launch(self):
        self.publication(stamp=None)
        self.publication_rejected()

    def test_impossible_timestamp_before_launch(self):
        self.publication(stamp='20260230T204942Z')
        self.publication_rejected()

    def test_installed_timestamp_mismatch(self):
        self.publication()
        self.installed = '20261226T204943Z'
        with self.assertRaises(SystemExit):
            self.serial_run(reboot=True)
        self.assertEqual(self.records()[-1]['failure']['phase'], 'installed_build')

    def test_cluster_scoped_inventory_must_match_each_server(self):
        key = '11223344-1122-4334-8112-123456789012'
        controller = dict(id=key, name='test', status='online')
        local = dict(volume_id=key, volume_name='test', status='online')
        api = Mock(return_value=[controller])
        def server(index, row):
            return json.dumps(dict(node_id=str(index), hostname=lab.NAMES[index], running=True,
                                   volumes=[row])) + 'STATUS=200'
        with patch.object(lab, 'shell', side_effect=[server(0, local), server(1, local)]):
            lab.compare_inventory(api, 'test/cluster', [0, 1], ['0', '1'])
        api.assert_called_once_with('san/volumes?cluster_id=test%2Fcluster')
        for change in (dict(status='offline'), dict(volume_name='other'),
                       dict(volume_id='11223344-1122-4334-8112-123456789013')):
            replies = [server(0, local), server(1, dict(local, **change))]
            with patch.object(lab, 'shell', side_effect=replies), self.assertRaises(RuntimeError):
                lab.compare_inventory(api, 'cluster', [0, 1], ['0', '1'])
        with self.assertRaises(ValueError):
            lab.volume_index([controller, controller], local=False)

    def test_monitor_binds_installation_to_installed_roles(self):
        self.serial_run(reboot=True)
        rows = self.records()
        iso_metrics.verify(rows)
        for i, node in enumerate(lab.NAMES):
            events = {r.get('phase'): r for r in rows if r.get('node') == node}
            launch = events['launch']
            self.assertEqual(launch['installer_preview_id'], self.vms[i].preview.key)
            self.assertEqual(launch['role'], 'Server' if i < 2 else 'Cluster')
            self.assertEqual(events['serial_login']['preview_id'], launch['preview_id'])
            for change in (dict(installer_preview_id='0'*32), dict(disk_serial='wrong'),
                           dict(preview_id=self.vms[i].preview.key), dict(role='unknown')):
                with patch.dict(launch, change), self.assertRaises(ValueError):
                    iso_metrics.verify(rows)

    def test_missing_reboot_identifies_only_installed_node1(self):
        with self.assertRaises(SystemExit):
            self.serial_run(reboot=True, same_boot=True)
        rows = self.records()
        failure = next(row for row in rows if row.get('phase') == 'host_reboot')
        self.assertEqual(failure['preview_id'], self.vms[4].preview.key)
        self.vms[4].preview.finish.assert_called_once_with(False, 'Neustart nicht bestätigt')
        self.vms[3].preview.finish.assert_not_called()
        self.vms[5].preview.finish.assert_not_called()
