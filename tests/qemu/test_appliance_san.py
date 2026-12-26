"""Offline fresh-install fixtures. No guest, sockets or running services."""
from pathlib import Path
import stat
import tempfile
import unittest
from unittest.mock import patch
import uuid

import appliance_san as san


class ApplianceSan(unittest.TestCase):
    def setUp(self):
        self.root = root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        for folder in ('etc/vmm', 'var/lib/vmm-san', 'proc/123/fd', 'proc/net', 'run/vmm-san'):
            (root/folder).mkdir(parents=True)
        (root/'etc/vmm/appliance.toml').write_text('role="Server"')
        (root/'etc/vmm/vmm-san.toml').write_text('[data]\ndata_dir="/var/lib/vmm-san"\n[server]\nport=7443')
        self.db = root/'var/lib/vmm-san/vmm-san.db'
        self.db.write_bytes(b'SQLite format 3\0' + bytes(496))
        (root/'proc/123/exe').symlink_to('/opt/vmm/vmm-san')
        for i, target in enumerate(['/var/lib/vmm-san/vmm-san.db', 'socket:[87]', 'socket:[88]']):
            (root/f'proc/123/fd/{i}').symlink_to(target)
        (root/'proc/net/unix').write_text('0: 2 0 00010000 0001 01 87 /run/vmm-san/mgmt.sock')
        (root/'proc/net/tcp').write_text('0: 00000000:1D13 0 0A 0 0 0 0 0 88')
        (root/'run/vmm-san/mgmt.sock').touch()
        self.enterContext(patch.object(stat, 'S_ISSOCK', return_value=True))
        self.ctl = self.enterContext(patch.object(san, 'systemctl', side_effect=lambda op, *args:
            'active' if 'ActiveState' in args else {'is-enabled': 'enabled', 'show': '123'}[op]))
        self.info = dict(running=True, hostname='node1', node_id=str(uuid.uuid4()), volumes=[])
        self.enterContext(patch.object(san, 'status', return_value=self.info))

    def probe(self):
        return san.inspect_boot('Server', 'node1', self.root)

    def test_read_only(self):
        def snapshot():
            return {p: p.read_bytes() for p in self.root.rglob('*') if not p.is_symlink() and p.is_file()}
        before = snapshot()
        self.assertEqual(self.probe(), self.info['node_id'])
        self.assertEqual(before, snapshot())
        self.assertEqual([c.args[0] for c in self.ctl.call_args_list], ['is-enabled', 'show', 'show', 'show'])

    def test_wrong_role_never_queries_service(self):
        with self.assertRaisesRegex(RuntimeError, 'role'):
            san.inspect_boot('Cluster', 'node1', self.root)
        self.ctl.assert_not_called()

    def test_no_disk_uds_without_volume(self):
        (self.root/'run/vmm-san/test.sock').touch()
        with self.assertRaisesRegex(RuntimeError, 'sockets'):
            self.probe()

    def test_bad_status(self):
        for data in (dict(volumes=[{}]), dict(hostname='node2'), dict(running=False), dict(node_id=str(uuid.UUID(int=0)))):
            with self.subTest(data=data), patch.dict(self.info, data), self.assertRaises(RuntimeError):
                self.probe()

    def test_wrong_listener_or_db_owner(self):
        for i in range(3):
            fd = self.root/f'proc/123/fd/{i}'
            target = fd.readlink()
            fd.unlink()
            with self.subTest(i=i), self.assertRaises(RuntimeError):
                self.probe()
            fd.symlink_to(target)

    def test_no_initialization_or_repair(self):
        marker = self.db.parent/'.corevm-first-boot'
        marker.touch()
        with self.assertRaisesRegex(RuntimeError, 'marker'):
            self.probe()
        marker.unlink()
        self.db.write_bytes(bytes(512))
        with self.assertRaisesRegex(RuntimeError, 'header'):
            self.probe()
        self.db.unlink()
        with self.assertRaisesRegex(RuntimeError, 'persistence'):
            self.probe()
        self.assertFalse(self.db.exists())

    def test_unreadable_db_before_api(self):
        with patch.object(Path, 'open', autospec=True, side_effect=self.db_open), \
                self.assertRaisesRegex(RuntimeError, '^db_read$'):
            self.probe()
        san.status.assert_not_called()

    original_open = Path.open

    def db_open(self, path, *args, **kwargs):
        if path == self.db:
            raise PermissionError('secret-db-path')
        return type(self).original_open(path, *args, **kwargs)

    def test_api_unreachable_or_invalid(self):
        for error in (TimeoutError('secret-host'), ValueError('secret-api-body')):
            san.status.side_effect = error
            with self.assertRaisesRegex(RuntimeError, '^api$'):
                self.probe()

    def test_service_restart_during_probe(self):
        self.ctl.side_effect = ['enabled', 'active', '123', '124']
        with self.assertRaisesRegex(RuntimeError, 'unstable'):
            self.probe()
