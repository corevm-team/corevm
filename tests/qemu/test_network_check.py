"""Network diagnostics with simulated consoles. No VM, socket or HTTP connection."""
from contextlib import redirect_stdout
import io
import json
from pathlib import Path
import unittest
from unittest.mock import Mock, patch

import lab
import compare_network
import probe_link
import socket
import network_check
from types import SimpleNamespace
import iso_metrics


class NetworkDiagnosis(unittest.TestCase):
    def setUp(self):
        self.log = io.StringIO()
        self.enterContext(redirect_stdout(self.log))
        self.wrong_mac = False
        self.fail_login = False
        self.calls = []

    def address(self, i, prefix=24):
        return json.dumps([dict(ifname='lo'), dict(ifname='ens3', address=lab.MACS[i],
            addr_info=[dict(family='inet', local=lab.IPS[i], prefixlen=prefix)])])

    def guest(self, i, cmd):
        if cmd == 'ip -j address show':
            return self.address(i)
        if cmd.startswith('hostname'):
            return lab.NAMES[i]
        j = next(index for index, ip in enumerate(lab.IPS) if ip in cmd)
        if cmd.startswith('ip -4 route'):
            return f'{lab.IPS[j]} dev ens3 src {lab.IPS[i]}'
        if cmd.startswith('ip -4 neigh'):
            addr = lab.MACS[2 if self.wrong_mac else j]
            return f'{lab.IPS[j]} dev ens3 lladdr {addr} REACHABLE'
        self.assertIn('--noproxy', cmd)
        login = '/auth/login' in cmd
        self.calls.append((i, j, login))
        if self.fail_login and login:
            return 'HTTP=000 curl=7'
        return f'HTTP=200 local={lab.IPS[i]} remote={lab.IPS[j]} time=0.1 curl=0'

    def diagnose(self):
        network_check.diagnose(self.guest, lab.NAMES, lab.IPS, lab.MACS)

    def test_guest_matrix_and_log_redaction(self):
        self.diagnose()
        self.assertEqual(len(self.calls), 8)
        self.assertEqual([(i, j) for i, j, login in self.calls if login], [(2, 0), (2, 1)])
        self.assertNotIn('password', self.log.getvalue())

    def test_failed_serial_login_identifies_peer_without_echoing_shell(self):
        def guest(i, command):
            return 'secret-session-token ' + self.guest(i, command) + ' secret-response'

        self.fail_login = True
        args = SimpleNamespace(accel='kvm', metrics=None, diagnose_network=True,
                               no_slirp=True, shared_nfs=False)
        with self.assertRaisesRegex(RuntimeError, 'auth/login'), iso_metrics.measurements(args):
            with iso_metrics.phase('guest_network'):
                network_check.diagnose(guest, lab.NAMES, lab.IPS, lab.MACS)
        log = self.log.getvalue()
        self.assertNotIn('secret-', log)
        rows = [json.loads(row[11:]) for row in log.splitlines() if row.startswith('ISO_METRIC ')]
        self.assertEqual(len([r for r in rows if r.get('phase') == 'guest_http']), 6)
        self.assertEqual(rows[-1]['failure'], dict(phase='guest_login', node='controller',
                                                  peer='node1', error='check_failed'))
        self.assertEqual(len(self.calls), 8)

    def test_catches_misrouted_guest_or_failed_post(self):
        self.wrong_mac = True
        with self.assertRaisesRegex(RuntimeError, 'MAC'):
            self.diagnose()
        self.wrong_mac, self.fail_login = False, True
        with self.assertRaisesRegex(RuntimeError, 'auth/login'):
            self.diagnose()

    def test_wrong_prefix(self):
        with self.assertRaisesRegex(RuntimeError, 'expected'):
            network_check.ip_config(self.address(0, 16), 'node1', lab.IPS[0], lab.MACS[0])

    def test_hub_with_and_without_slirp_probe(self):
        # Compare actual QEMU options without starting QEMU or creating sockets.
        root = Path('fixture')
        direct = lab.ethernet(root, probe=False)
        probed = lab.ethernet(root, probe=True)
        self.assertEqual(len(set(lab.MACS)), 3)
        self.assertEqual(len(set(lab.IPS)), 3)
        self.assertEqual(len(direct), 3)
        self.assertEqual(probed[:2], direct[:2])
        hub = ['-netdev', 'hubport,id=lan,hubid=0', *lab.nic(2)]
        for i in range(2):
            addr = f'addr.type=unix,addr.path={root}/s{i}'
            self.assertEqual(direct[i], ['-netdev', f'stream,id=lan,server=off,{addr}', *lab.nic(i)])
            hub.extend(['-netdev', f'stream,id=n{i},server=on,{addr}',
                        '-netdev', f'hubport,id=p{i},hubid=0,netdev=n{i}'])
        self.assertEqual(direct[2], hub)
        self.assertEqual(probed[2][:len(hub)], hub)
        extra = probed[2][len(hub):]
        for i, name in enumerate(('guest-link', 'probe-link')):
            self.assertEqual(extra[i*4:i*4+4], [
                '-netdev', f'stream,id=link{i},server=on,addr.type=unix,addr.path=fixture/{name}',
                '-netdev', f'hubport,id=port{i},hubid={i},netdev=link{i}'])
        flag, backend, port_flag, port = extra[8:]
        self.assertEqual((flag, port_flag, port),
                         ('-netdev', '-netdev', 'hubport,id=probe,hubid=1,netdev=api'))
        self.assertCountEqual(backend.split(','), [
            'user', 'id=api', 'net=10.77.0.0/24', 'host=10.77.0.2', 'dns=10.77.0.3',
            'dhcpstart=10.77.0.100', 'restrict=on', 'ipv6=off',
            'hostfwd=unix:fixture/api0-10.77.0.11:8443',
            'hostfwd=unix:fixture/api1-10.77.0.12:8443',
            'hostfwd=unix:fixture/api2-10.77.0.13:9443'])

    def test_log_comparison(self):
        self.diagnose()
        log = 'SLIRP disabled\n' + self.log.getvalue()
        self.assertEqual(list(compare_network.results(log, False).values()), [('200', '0')] * 8)
        for invalid in [log.replace('remote=10.77.0.11', 'remote=10.77.0.12'),
                        log.replace('auth/login', 'missing'), log + log]:
            with self.assertRaises(ValueError):
                compare_network.results(invalid, False)

    def test_probe_filter(self):
        guests = {socket.inet_aton(ip) for ip in lab.IPS}
        host = probe_link.HOST
        for src in guests | {host}:
            for dst in guests | {host}:
                tcp = bytes(12) + bytes.fromhex('080045') + bytes(8) + bytes([6, 0, 0]) + src + dst
                arp = bytes(12) + bytes.fromhex('08060001080006040001') + bytes(6) + src + bytes(6) + dst
                for frame in [tcp, arp, arp[:21] + bytes([2]) + arp[22:]]:
                    self.assertEqual(probe_link.allowed(frame, True, guests), src == host and dst in guests)
                    self.assertEqual(probe_link.allowed(frame, False, guests), dst == host and src in guests)

    def test_relay_forwards_both_directions_without_leaking_peer_frames(self):
        guests = [socket.inet_aton(ip) for ip in lab.IPS]
        host = probe_link.HOST

        def packet(src, dst):
            frame = bytes(12) + bytes.fromhex('080045') + bytes(8) + bytes([6, 0, 0]) + src + dst
            return len(frame).to_bytes(4, 'big') + frame

        lan, probe, done = Mock(), Mock(), Mock()
        done.is_set.side_effect = [False, False, True]
        request = packet(host, guests[0])
        reply = packet(guests[0], host)
        peer = packet(guests[0], guests[1])
        lan.recv.side_effect = [peer + reply[:3], reply[3:] + peer]
        probe.recv.return_value = peer + request
        with patch.object(probe_link.select, 'select', side_effect=[
                ([lan, probe], [], []), ([lan], [], [])]):
            probe_link.relay(lan, probe, set(guests), done)
        lan.sendall.assert_called_once_with(request)
        probe.sendall.assert_called_once_with(reply)

    def test_stream_framing(self):
        buf = bytearray()
        packet = (64).to_bytes(4, 'big') + bytes(64)
        for cut in (1, 4, 17, 67):
            self.assertEqual(list(probe_link.packets(buf, packet[:cut])), [])
            self.assertEqual(list(probe_link.packets(buf, packet[cut:] + packet)), [packet, packet])
            self.assertFalse(buf)
        with self.assertRaises(ValueError):
            list(probe_link.packets(buf, bytes(4)))

    def test_serial_management_probes_never_use_host_or_peer(self):
        consoles = [object() for _ in lab.NAMES]

        def local(console, command):
            i = consoles.index(console)
            self.assertLess(i, 2)
            self.assertIn(f'http://{lab.IPS[i]}:8443/api/system/info', command)
            self.assertIn("--noproxy '*'", command)
            body = dict(hostname=lab.NAMES[i], mode='managed', cluster_url='http://10.77.0.13:9443')
            return '\x1b[?2004l\r\n' + json.dumps(body) + '\r\nSTATUS=200'

        with patch.object(lab, 'request_unix', side_effect=AssertionError('SLIRP used')), \
                patch.object(lab, 'shell', side_effect=local) as shell:
            lab.check_managed(None, consoles)
            self.assertEqual([call.args[0] for call in shell.call_args_list], consoles[:2])

    def test_serial_api_checks_local_storage_before_positive_case(self):
        replies = [(200, dict(access_token='private-token')), (200, dict(id='cluster')),
                   (200, dict(id='a')), (200, dict(id='b')),
                   (200, [dict(id=node, status='online') for node in ('a', 'b')]),
                   (200, dict(id='local')), (409, dict(error='not on verified shared storage')),
                   (200, dict(vm=dict(host_id='a')))]
        raw = [f'HTTP/1.0 {status} fixture\r\n\r\n{json.dumps(data)}' for status, data in replies]
        with patch.object(lab, 'shell', side_effect=raw) as shell, \
                patch.object(lab.shared_storage, 'migrate') as migrate:
            lab.register(console=Mock(), shared=[Mock(), Mock(), Mock()])
            self.assertIn('GET /api/vms/local ', shell.call_args.args[1])
            migrate.assert_called_once()
        self.assertNotIn('private-token', self.log.getvalue())

    def test_reject_wildcard_callback(self):
        info = dict(hostname='node1', mode='managed', cluster_url='http://0.0.0.0:9443')
        with patch.object(lab, 'request_unix', return_value=(200, info)):
            with self.assertRaisesRegex(RuntimeError, 'management endpoint'):
                lab.check_managed(Path('/tmp/fixture'))

    def test_unix_checks_identity_and_login_without_printing_token(self):
        responses = []
        for name in lab.NAMES[:2]:
            responses.extend([(200, dict(hostname=name, mode='standalone')),
                              (200, dict(access_token='private-token'))])
        responses.append((200, dict(mode='cluster')))
        with patch.object(lab, 'request_unix', side_effect=responses):
            lab.wait_for_services(Path('/tmp/fixture'), [Mock(proc=Mock(poll=lambda: None)) for _ in range(3)])
        self.assertNotIn('private-token', self.log.getvalue())
        with patch.object(lab, 'request_unix', return_value=(200, dict(hostname='node2', mode='standalone'))):
            with self.assertRaisesRegex(RuntimeError, 'Wrong API endpoint'):
                lab.wait_for_services(Path('/tmp/fixture'), [])


if __name__ == '__main__':
    unittest.main()
