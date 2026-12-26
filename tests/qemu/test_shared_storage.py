"""Simulated inventory, agent observations and disk contents. No VMs or mounts."""
import hashlib
import io
import json
import re
import shutil
import subprocess
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

import lab
import shared_storage as shared


class StoppedMigration(unittest.TestCase):
    def setUp(self):
        self.enterContext(redirect_stdout(io.StringIO()))
        self.hosts = ['a', 'b']
        self.moved = False
        self.corrupt = False
        self.isolated = False
        self.mounted = True
        self.reads = []
        self.details = dict(migration_id=5, migration_type='cold', source_host='a', target_host='b',
                            ack_journal_version=1)
        self.proofs = dict(migration_id=5, recovery=dict(cluster_start_blocked=False,
                                                       ha_blocked=False, next_checks=[]))
        names = ('reserved target_absent check_target_intent target_checked '
                 'check_source_intent source_checked preflight_stopped source_stopped '
                 'fence_intent source_fenced install_intent target_installed '
                 'target_assigned target_stopped retire_intent source_retired').split()
        entries = [dict(seq=i, step=name) for i, name in enumerate(names, 1)]
        self.proofs.update(pending_step=None, ack_journal=dict(format='v1', entries=entries))
        for node, label, runtime in [('a', 'source', 'absent'), ('b', 'target', 'stopped')]:
            obs = dict(node=node, vm='v', defined=node == 'b', runtime=runtime, fence=dict(state='clear'))
            obs['receipt'] = dict(task='t', node=node, vm='v', cold_v1='retire' if node == 'a' else 'install')
            self.proofs[label] = dict(host_id=node, observation=obs, error=None, receipt_matches_task=True,
                                      local_start='undefined' if node == 'a' else 'possible')

    def api(self, path, data=None, expected=200):
        if path == 'storage/datastores':
            self.store = dict(data, id='s')
            return self.store
        if path == 'storage/datastores/s':
            return dict(self.store, host_mounts=[
                dict(host_id=h, mounted=self.mounted,
                     mount_status='mounted' if self.mounted else 'error') for h in self.hosts])
        if path == 'vms':
            self.config = data['config']
            self.assertEqual(self.config['disk_images'], [self.store['mount_path'] + '/test.raw'])
            return dict(id='v')
        if path == 'vms/v':
            row = dict(id='v', host_id='b' if self.moved else 'a', cluster_id='c', state='stopped')
            return dict(vm=row, config=self.config)
        if path == 'vms/v/migrate':
            self.assertFalse(self.moved)
            self.assertEqual(data, dict(target_host_id='b', migration_type='cold'))
            self.moved = True
            return dict(ok=True, action='migration_started', task_id='t', migration_type='cold')
        if path == 'tasks/t':
            return dict(id='t', target_id='v', target_type='vm', task_type='vm.migrate',
                        status='completed', progress_pct=100, details_json=json.dumps(self.details))
        if path == 'vms/v/migration/status':
            return dict(vm_id='v', migration_type='cold', owner_host_id='b', status='completed',
                        migration_blocked=False, vm_operation_active=False,
                        task=dict(task_id='t', task_status='completed', progress_pct=100),
                        last_confirmed_step='source_retired', **self.proofs)
        self.fail(path)

    def guest(self, index, script):
        if 'printf %s' in script:
            marker = re.search('printf %s ([a-f0-9]+)', script)[1].encode()
            if index == 0:
                self.disk = bytearray(marker.ljust(1024 * 1024, b'\0'))
            else:
                self.assertEqual(index, 1)
                self.disk[-len(marker):] = marker
        if '&& sha256sum' in script:
            self.reads.append(index)
            data = self.disk
            if (self.isolated or (self.corrupt and self.moved)) and index == 1:
                data = bytes(len(data))
            return hashlib.sha256(data).hexdigest() + '  ' + script.split()[-1]
        return ''

    def migrate(self):
        shared.migrate(self.api, self.guest, lab.IPS, 'c', self.hosts, {})

    def test_hashes_three_views_before_and_after(self):
        self.migrate()
        self.assertTrue(self.moved)
        self.assertEqual(self.reads, [0, 1, 2] * 3)

    def test_fake_shared_directory_does_not_migrate(self):
        self.isolated = True
        with self.assertRaisesRegex(RuntimeError, 'content mismatch'):
            self.migrate()
        self.assertFalse(self.moved)

    def test_mount_error_does_not_write(self):
        self.mounted = False
        with self.assertRaisesRegex(RuntimeError, 'mount'):
            self.migrate()
        self.assertFalse(self.reads)

    def test_corruption_after_handoff(self):
        self.corrupt = True
        with self.assertRaisesRegex(RuntimeError, 'content mismatch'):
            self.migrate()
        self.assertTrue(self.moved)

    def test_journal_rejects_start_or_pending_intent(self):
        entries = self.proofs['ack_journal']['entries']
        shared.confirm_handoff(self.api, 'v', self.hosts, 't')
        with patch.dict(self.proofs, pending_step='retire'), self.assertRaisesRegex(RuntimeError, 'journal'):
            shared.confirm_handoff(self.api, 'v', self.hosts, 't')
        entries.insert(-3, dict(step='start_intent'))
        with self.assertRaisesRegex(RuntimeError, 'journal'):
            shared.confirm_handoff(self.api, 'v', self.hosts, 't')

    def test_task_and_journal_must_describe_the_same_migration(self):
        for change in (dict(migration_id=6), dict(target_host='a'), dict(migration_type='live')):
            with self.subTest(change=change), patch.dict(self.details, change):
                with self.assertRaisesRegex(RuntimeError, 'recorded handoff'):
                    shared.confirm_handoff(self.api, 'v', self.hosts, 't')
        for change in (None, dict(format='legacy'), dict(format='unavailable')):
            with patch.dict(self.proofs, ack_journal=change), self.assertRaisesRegex(RuntimeError, 'journal'):
                shared.confirm_handoff(self.api, 'v', self.hosts, 't')
        self.proofs['ack_journal']['entries'][2]['seq'] = 1
        with self.assertRaisesRegex(RuntimeError, 'journal'):
            shared.confirm_handoff(self.api, 'v', self.hosts, 't')

    def test_local_receipts_are_bound_to_operation_host_and_vm(self):
        for label in ('source', 'target'):
            side = self.proofs[label]
            for change in (dict(task='old'), dict(vm='other'), dict(node='foreign'), dict(cold_v1='fence')):
                with self.subTest(label=label, change=change), patch.dict(side['observation']['receipt'], change):
                    with self.assertRaisesRegex(RuntimeError, 'receipt'):
                        shared.confirm_handoff(self.api, 'v', self.hosts, 't')
            with patch.dict(side, receipt_matches_task=False), self.assertRaisesRegex(RuntimeError, 'receipt'):
                shared.confirm_handoff(self.api, 'v', self.hosts, 't')

    def test_start_risk_or_recovery_work_prevents_acceptance(self):
        for change in (dict(cluster_start_blocked=True), dict(ha_blocked=True),
                       dict(next_checks=[dict(code='investigate_dual_writer_risk', host_id=None)])):
            with patch.dict(self.proofs['recovery'], change), self.assertRaisesRegex(RuntimeError, 'recovery'):
                shared.confirm_handoff(self.api, 'v', self.hosts, 't')
        for label, state in [('source', 'possible'), ('target', 'fenced')]:
            with patch.dict(self.proofs[label], local_start=state), self.assertRaisesRegex(RuntimeError, 'eligibility'):
                shared.confirm_handoff(self.api, 'v', self.hosts, 't')

    def test_actual_disk_commands_in_temporary_directory(self):
        with tempfile.TemporaryDirectory() as tmp:
            def fixture(index, script):
                if not script.startswith(('set -C; printf ', 'printf %s ', 'test -f ')):
                    return ''
                local, count = re.subn(r'/(?:srv|mnt)/corevm-[0-9a-f]+/test.raw',
                                       tmp + '/test.raw', script)
                self.assertGreater(count, 0)
                output = subprocess.check_output(['bash', '-c', local], text=True)
                return output.replace(tmp + '/test.raw', script.split()[-1])
            shared.migrate(self.api, fixture, lab.IPS, 'c', self.hosts, {})
            self.assertEqual((Path(tmp) / 'test.raw').stat().st_size, shared.SIZE)

    def test_completed_task_is_not_enough(self):
        for label, change in [('source', dict(defined=True)), ('target', dict(runtime='running')),
                              ('target', dict(fence=dict(state='unknown'))), ('target', dict(vm='other'))]:
            with self.subTest(change=change), patch.dict(self.proofs[label]['observation'], change):
                with self.assertRaisesRegex(RuntimeError, 'Unexpected'):
                    shared.confirm_handoff(self.api, 'v', self.hosts, 't')

    @unittest.skipUnless(shutil.which('mkfs.ext4') and shutil.which('debugfs'), 'needs e2fsprogs')
    def test_read_only_boot_extraction(self):
        # Sparse fixture with a filesystem at the BIOS layout's 2 MiB offset.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tree = root / 'tree'
            tree.mkdir()
            for name in ['vmlinuz-6.1-test', 'initrd.img-6.1-test']:
                (tree / name).write_bytes(name.encode())
            part = root / 'part'
            subprocess.run(['mkfs.ext4', '-q', '-d', tree, part, '16M'], check=True)
            raw = root / 'fixture.raw'
            with raw.open('wb') as stream, part.open('rb') as fs:
                stream.seek(2 * 1024**2)
                shutil.copyfileobj(fs, stream)
                stream.truncate(520 * 1024**2)
            disk = root / 'fixture.qcow2'
            subprocess.run(['qemu-img', 'convert', '-O', 'qcow2', raw, disk], check=True)
            before = disk.read_bytes()
            args = shared.serial_boot(root, disk)
            self.assertEqual(disk.read_bytes(), before)
            self.assertEqual(Path(args[1]).read_bytes(), b'vmlinuz-6.1-test')
            self.assertEqual(Path(args[3]).read_bytes(), b'initrd.img-6.1-test')
            self.assertIn('root=/dev/vda4', args[-1])


if __name__ == '__main__':
    unittest.main()
