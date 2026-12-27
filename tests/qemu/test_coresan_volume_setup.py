"""Exercise Guest.run/api command construction without executing guest commands."""
import base64
import json
import shlex
import unittest
from unittest.mock import Mock, call, patch

import coresan as san
from coresan_volume_setup import provision_volumes, restart_volumes
from coresan_volumes import VolumePair
from test_coresan_volumes import A, B


class Setup(unittest.TestCase):
    def setUp(self):
        self.pair = VolumePair([A, B])
        self.guests = [san.Guest(i, Mock(), None, self.shell) for i in range(2)]
        for i, g in enumerate(self.guests):
            g.node = 'node-' + str(i)
            g.root = '/var/tmp/coresan.abcdefg' + str(i)
            g.pair = g.running = True
            g.commands, g.posts = [], []
        self.quorum = self.enterContext(patch.object(san, 'quorum'))

    def shell(self, console, command, timeout):
        g, = [g for g in self.guests if command.startswith(f'cd {g.root} && ')]
        g.commands.append(command)
        if 'curl ' not in command:
            return ''
        words = shlex.split(command)
        pos = words.index('--data')
        path = words[pos+2].removeprefix(san.BASE[g.index]+'/api/')
        body = json.loads(words[pos+1])
        g.posts.append((path, body))
        status, reply = 201, {}
        if path == 'volumes/sync':
            status, reply = 200, dict(synced=True, already_exists=False)
        elif path.endswith('/backends'):
            reply = dict(node_id=g.node, path=body['path'], status='online')
        elif path == 'file-meta/sync':
            status = 200
        else:
            self.assertEqual(path, 'peers/join')
        return f'CODE={status} DATA=' + base64.b64encode(json.dumps(reply).encode()).decode()

    def test_both_guests(self):
        provision_volumes(self.guests, 'fixture', self.pair)
        self.quorum.assert_called_once_with(self.guests)
        for g in self.guests:
            self.assertIn('mkdir -m 700 chunks-2', g.commands[0])
            self.assertEqual([b['id'] for p, b in g.posts if p == 'volumes/sync'], [A, B])
            self.assertEqual([(p, b['path']) for p, b in g.posts if p.endswith('/backends')],
                             [(f'volumes/{A}/backends', g.root+'/chunks'),
                              (f'volumes/{B}/backends', g.root+'/chunks-2')])
            self.assertEqual([(b['volume_id'], b['rel_path']) for p, b in g.posts if p == 'file-meta/sync'],
                             [] if g.index else [(A, 'probe.raw'), (B, 'second.raw')])
            for cmd, volume in zip(g.commands[-2:], (A, B)):
                self.assertIn(f'test -S /run/vmm-san/{volume}.sock', cmd)
                self.assertIn(f'test ! -L /run/vmm-san/{volume}.sock', cmd)

    def test_missing_second_after_restart(self):
        target = self.guests[1]
        target.restart = Mock()
        def missing(command, timeout):
            target.restart.assert_called_once()
            if B in command:
                raise RuntimeError('missing')
        target.shell = Mock(side_effect=missing)
        with self.assertRaises(RuntimeError):
            restart_volumes(self.guests, self.pair)
        self.assertEqual(target.shell.call_count, 2)
        self.assertIn(A, target.shell.call_args_list[0].args[0])
        self.assertIn(B, target.shell.call_args_list[1].args[0])
        target.vm.preview.finish.assert_called_once_with(False, 'Nach Neustart · Socket Disk(2) nicht bestätigt')
        self.quorum.assert_not_called()

    def test_preview_identifies_slots_before_quorum(self):
        target = self.guests[1]
        target.restart = Mock()
        restart_volumes(self.guests, self.pair)
        self.assertEqual(target.vm.preview.step.call_args_list, [
            call('Nach Neustart · Zielsocket Disk(0) prüfen'),
            call('Nach Neustart · Zielsocket Disk(2) prüfen'),
            call('Nach Neustart · Zielquorum prüfen'),
        ])
        target.vm.preview.finish.assert_not_called()
        self.quorum.assert_called_once_with(self.guests)

    def test_wrong_guest_before_any_commands(self):
        self.guests[1].pair = False
        with self.assertRaises(RuntimeError):
            provision_volumes(self.guests, 'fixture', self.pair)
        self.assertFalse(any(g.commands for g in self.guests))

    def test_bad_inventory_cannot_restart(self):
        target = self.guests[1]
        target.restart = Mock()
        with self.assertRaises(RuntimeError):
            restart_volumes(self.guests, [A, A])
        target.restart.assert_not_called()
