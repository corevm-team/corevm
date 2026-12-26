"""Contract checks without an ISO build, VM boot or KVM."""
import json
import os
import stat
import shutil
import subprocess
import sys
import tempfile
import unittest
from contextlib import ExitStack
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

import lab


class LabContract(unittest.TestCase):
    def test_install_then_disk_only(self):
        requests = []
        boots = []
        with tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
            root = Path(tmp)
            iso = root / 'sample.iso'
            iso.touch()
            args = SimpleNamespace(iso=iso, accel='kvm', image=root / 'base',
                                   diagnose_network=False, no_slirp=False)

            def launch(stack, disk, accel, name, options, **kwargs):
                vm = Mock()
                vm.proc.wait.return_value = 0
                if '-fw_cfg' in options:
                    cfg = options[options.index('-fw_cfg') + 1]
                    self.assertTrue(cfg.startswith('name=opt/corevm/install,file='))
                    path = Path(cfg.split('file=')[1])
                    self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
                    request = json.loads(path.read_text())
                    self.assertEqual(request['disk_serial'], kwargs['serial'])
                    self.assertEqual(request['confirm_erase'], '/dev/vda')
                    self.assertEqual(disk.parent, root)
                    self.assertTrue(disk.is_file())
                    self.assertIn('readonly=on', options[options.index('-drive') + 1])
                    requests.append((disk, request, options[-1]))
                else:
                    self.assertFalse(list(root.glob('*.json')))
                    self.assertNotIn('-drive', options)
                    boots.append((disk, kwargs['serial'], options[options.index('-device') + 1]))
                return vm, Mock()

            with patch.dict(lab.qemu, node=launch), \
                    patch.object(lab.probe_link, 'connect'), \
                    patch.object(lab, 'wait_for_services'), patch.object(lab, 'check_managed'), \
                    patch.object(lab, 'register') as register:
                lab.appliance(root, stack, args)
                register.assert_called_once()
            self.assertEqual([r['role'] for _, r, _ in requests], ['Server', 'Server', 'Cluster'])
            self.assertEqual(len({r['root_password'] for _, r, _ in requests}), 3)
            self.assertEqual(len(set(d for d, _, _ in requests)), 3)
            self.assertEqual(sorted(boots), sorted([(d, r['disk_serial'], n) for d, r, n in requests]))

    def test_lock_excludes_all_commands(self):
        # Exercise all entry points with an isolated fixture lock, never
        # reserving the real cluster for a simulated contention test.
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        for rel in ('tests/qemu/lab.py', 'tests/qemu/iso_metrics.py', 'tests/qemu/network_check.py', 'tests/qemu/probe_link.py',
                    'tests/qemu/shared_storage.py', 'tests/qemu/windows11.py',
                    'tools/test-live/preview.py', 'tools/qemu-debian-migration.py'):
            (root / rel).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(lab.HERE.parents[1] / rel, root / rel)
        lock = lab.qemu['cluster_lock']
        self.enterContext(patch.dict(lab.qemu['node'].__globals__, LOCK=root / 'dist/qemu-lab/cluster.lock'))
        with lock():
            for script, args in [('tests/qemu/lab.py', ['--iso', 'missing.iso']),
                                 ('tests/qemu/lab.py', ['--coresan', 'missing']),
                                 ('tests/qemu/windows11.py', ['--image', 'missing.qcow2']),
                                 ('tools/qemu-debian-migration.py', ['missing.qcow2'])]:
                result = subprocess.run([sys.executable, '-B', script, *args], timeout=4,
                                        cwd=root, capture_output=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(b'Labor belegt', result.stderr)
        with lock():
            pass

    def test_migration_never_overlaps_and_stops_on_error(self):
        run = lab.qemu['run']
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        source, target = 'Debian · Quelle', 'Debian · Ziel'

        def launch(stack, disk, accel, name, args):
            self.assertFalse(active)
            active.add(name)
            events.append(('start', name))
            stack.callback(active.remove, name)
            stack.callback(events.append, ('stop', name))
            return Mock(), Mock()

        def command(vm, name, **kwargs):
            if name == 'query-migrate':
                return {'status': migration}
            if name == 'query-status':
                if source in active:
                    return {'status': state}
                return {'running': resumed}
            return {}

        for migration, state, resumed, error, target_expected in [
                ('active', 'running', False, TimeoutError, False),
                ('failed', 'running', False, RuntimeError, False),
                ('cancelled', 'running', False, RuntimeError, False),
                ('completed', 'running', False, RuntimeError, False),
                ('completed', 'postmigrate', False, TimeoutError, True),
                ('completed', 'postmigrate', True, RuntimeError, True)]:
            active, events = set(), []
            with self.subTest(migration=migration, state=state, resumed=resumed), patch.dict(
                    run.__globals__, LOCK=root / 'fixture.lock', node=launch, command=command,
                    login=Mock(), expect=Mock(), overlay=Mock(), time=Mock(),
                    boot_id=Mock(side_effect=['a', 'b'])):
                with self.assertRaises(error) as failure:
                    run(None, 'tcg')
                if resumed:
                    self.assertIn('migration state', str(failure.exception))
                expected = [('start', source), ('stop', source)]
                if target_expected:
                    expected.extend([('start', target), ('stop', target)])
                self.assertEqual(events, expected)
                self.assertFalse(active)
                with lab.qemu['cluster_lock']():
                    pass

    def test_kill_if_termination_times_out(self):
        proc = Mock()
        proc.wait.side_effect = [subprocess.TimeoutExpired('qemu', 10), 0]
        lab.qemu['stop'](proc)
        proc.terminate.assert_called_once()
        proc.kill.assert_called_once()
        self.assertEqual(proc.wait.call_count, 2)

    def test_api_requires_conflict_and_unchanged_source(self):
        for owner in ('source', 'target'):
            replies = [(200, {'access_token': 'fixture'}), (200, {'id': 'cluster'}),
                       (200, {'id': 'source'}), (200, {'id': 'target'}),
                       (200, [{'id': name, 'status': 'online'} for name in ('source', 'target')]),
                       (200, {'id': 'vm'}), (409, {'error': 'CoreSAN Disk(0): expected /vmm/san/<volume>/<file>'}),
                       (200, {'vm': {'host_id': owner}})]
            with patch.object(lab, 'request_unix', side_effect=replies) as api:
                if owner == 'source':
                    lab.register(endpoint='fixture')
                else:
                    with self.assertRaisesRegex(RuntimeError, 'migration decision'):
                        lab.register(endpoint='fixture')
                self.assertIn('POST /api/vms/vm/migrate ', api.call_args_list[6].args[1])

    def test_refuse_non_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(ValueError):
                lab.qemu['overlay'](Path(os.devnull), Path(tmp) / 'disk')
            with self.assertRaises(ValueError):
                lab.appliance(Path(tmp), None, SimpleNamespace(iso=Path(os.devnull)))
            self.assertFalse(list(Path(tmp).iterdir()))


if __name__ == '__main__':
    unittest.main()
