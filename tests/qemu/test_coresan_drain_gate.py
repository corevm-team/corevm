"""Offline shell boundary of replicate_pair. No VM, sockets, services or lab lock."""
from pathlib import Path
import subprocess
import tempfile
from unittest import TestCase
from unittest.mock import Mock, patch
from uuid import uuid4

import coresan_pair as pair


class DrainGate(TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(dir=Path(__file__).parent)
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.source, self.target = Mock(node=str(uuid4())), Mock(node=str(uuid4()))
        self.source.name, self.target.name = 'node1', 'node2'
        self.source.run.side_effect = self.shell
        self.tick = ':'
        self.proofs = [dict(client_pid=123, version=1, writer_epoch=2, flush_id=str(uuid4()))
                       for _ in range(2)]

    def shell(self, command, timeout=15):
        if 'test -S /run/vmm-san/' in command:
            return ''  # No actual UDS in the fixture.
        self.assertEqual(timeout, 15)
        # Keep the actual gate, polling loop and return status. Count successful
        # directory creations, and inject writer events on the first sleep.
        hooks = ('mkdir() { command mkdir "$@" || return 1; echo gate >>requests; }; '
                 'sleep() { test -d drain.go || exit 99; echo tick >>ticks; '
                 'if test ! -e injected; then : >injected; ' + self.tick + '; fi; }; ')
        result = subprocess.run(['bash', '-c', hooks + command], cwd=self.root,
                                capture_output=True, timeout=3)
        self.assertEqual(result.stdout, b'')
        if result.returncode:
            self.assertEqual(result.returncode, 1)
            raise RuntimeError('Drain shell refused')
        return ''

    def assert_blocked(self, gates):
        a, b = self.source, self.target
        a.api.side_effect = [None, *self.proofs]  # file-meta/sync and initial OPENs only
        with patch.object(pair.slots, 'start_source', return_value=self.proofs), \
                patch.object(pair.san, 'confirm_generation', side_effect=[
                    dict(receipt_id=str(uuid4())), dict(receipt_id=str(uuid4()))]) as prior, \
                patch.object(pair, 'after_drain') as validate, \
                patch.object(pair, 'confirm_once') as confirm, \
                patch.object(pair.slots, 'abort_source') as abort, \
                patch.object(pair.slots, 'finish_source') as finish, \
                patch.object(pair.slots, 'check_target') as check:
            with self.assertRaisesRegex(RuntimeError, '^Drain shell refused$'):
                pair.replicate_pair([a, b], str(uuid4()), ('a'*64, 'b'*64))
        self.assertEqual(prior.call_count, 2)
        abort.assert_called_once_with(a)
        for action in (validate, confirm, finish, b.restart, b.api, b.io, check):
            action.assert_not_called()
        b.run.assert_called_once()
        self.assertIn('test -S /run/vmm-san/', b.run.call_args.args[0])
        self.assertFalse((self.root/'release').exists())
        requests = self.root/'requests'
        self.assertEqual(requests.read_text().splitlines() if requests.exists() else [], ['gate']*gates)
        self.assertEqual((self.root/'drain.go').is_dir(), bool(gates))

    def test_old_done(self):
        (self.root/'drain.done').touch()
        self.assert_blocked(0)

    def test_premature_confirm(self):
        (self.root/'confirm.go').mkdir()
        self.assert_blocked(0)

    def test_abort_before_gate(self):
        (self.root/'pair.abort').touch()
        self.assert_blocked(0)

    def test_abort_wins_over_done(self):
        self.tick = ': >pair.abort; : >drain.done'
        self.assert_blocked(1)

    def test_confirm_during_wait(self):
        self.tick = 'command mkdir confirm.go; : >drain.done'
        self.assert_blocked(1)

    def test_missing_done(self):
        self.assert_blocked(1)
        self.assertEqual(len((self.root/'ticks').read_text().splitlines()), 100)

    def test_replay_even_after_removing_done(self):
        self.tick = ': >drain.done'
        self.source.api.side_effect = ['first', 'second']
        with patch.object(pair, 'after_drain', return_value='pins') as validate:
            self.assertEqual(pair.drain_once(self.source, ['a', 'b'], [], self.proofs),
                             ('pins', ['first', 'second']))
            validate.assert_called_once()
        (self.root/'drain.done').unlink()
        self.assert_blocked(1)
