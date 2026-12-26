"""Offline cross-checks for the Bookworm appliance payload. No system services."""
from pathlib import Path
import subprocess
import tempfile
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[3]
ISO = ROOT / 'tools/iso'
BUILDER = (ROOT / 'tools/build-iso.sh').read_text()


class Builder(unittest.TestCase):
    def test_fresh_payload(self):
        subprocess.run(['bash', '-n', ROOT / 'tools/build-iso.sh'], check=True)
        self.assertIn('ROOTFS_DIR="$BUILD_DIR/rootfs-coresan"', BUILDER)
        self.assertNotIn('rm -rf --one-file-system "$BUILD_DIR"\n', BUILDER)
        for package in ('nfs-kernel-server', 'nfs-common', 'glusterfs-server', 'ceph-common'):
            self.assertNotIn(package, BUILDER)
        self.assertIn('systemd-resolved tzdata chrony', BUILDER)
        self.assertIn('FallbackDNS=\\n', BUILDER)
        self.assertIn('ln -s /run/systemd/resolve/stub-resolv.conf', BUILDER)
        self.assertIn('systemctl --root="$ROOTFS_DIR" --force enable systemd-resolved.service chrony.service', BUILDER)

    def test_reused_cache_refreshes_units_and_runtime_packages(self):
        def section(start, end):
            begin = BUILDER.index(start)
            return BUILDER[begin:BUILDER.index(end, begin)]
        units = section('for service in vmm-server vmm-san', '\ndone') + '\ndone\n'
        apt = section('runtime_packages=(', 'for bin in ')
        dns = section('systemctl --root="$ROOTFS_DIR" --force', 'test -x ')
        script = """
            ROOTFS_DIR="$1"
            SCRIPT_DIR="$2"
            chroot() { shift; echo "$*"; }
            systemctl() { echo "$*"; }
        """ + units + apt + dns
        with tempfile.TemporaryDirectory() as root:
            etc = Path(root) / 'etc'
            system = etc / 'systemd/system'
            system.mkdir(parents=True)
            for service in ('vmm-server.service', 'vmm-san.service'):
                (system / service).write_text('After=obsolete.service')
            (etc / 'resolv.conf').symlink_to('/run/systemd/resolve/stub-resolv.conf')
            (etc / 'resolv.conf.bak').write_text('old resolver')
            for _ in range(2):
                run = subprocess.run(['bash', '-ec', script, 'cache', root, ISO.parent],
                                     capture_output=True, text=True, check=True)
                lines = run.stdout.splitlines()
                manual = next(line for line in lines if line.startswith('apt-mark manual'))
                self.assertLess(lines.index(manual), lines.index('apt-get autoremove -y'))
                for package in ('python3', 'iproute2', 'libfuse3-3', 'fuse3', 'systemd-resolved'):
                    self.assertIn(package, manual.split())
                    self.assertTrue(any('--no-download' in line and package in line.split() for line in lines))
                for service in ('vmm-server.service', 'vmm-san.service'):
                    self.assertEqual((system / service).read_bytes(), (ISO / service).read_bytes())
                self.assertFalse((etc / 'resolv.conf.bak').exists())
                self.assertEqual(str((etc / 'resolv.conf').readlink()), '/run/systemd/resolve/stub-resolv.conf')

    def test_cache_must_not_ship_node_state(self):
        start = BUILDER.index('san_data="')
        guard = BUILDER[start:BUILDER.index('# Pack rootfs tarball', start)]
        with tempfile.TemporaryDirectory() as root:
            def check():
                return subprocess.run(['bash', '-ec', 'ROOTFS_DIR="$1"\n' + guard,
                                       'guard', root], capture_output=True)
            data = Path(root) / 'var/lib/vmm-san'
            self.assertNotEqual(check().returncode, 0)
            data.mkdir(parents=True)
            self.assertEqual(check().returncode, 0)
            previous = data / '.previous'
            previous.write_bytes(b'preserve')
            self.assertNotEqual(check().returncode, 0)
            self.assertEqual(previous.read_bytes(), b'preserve')
            data.rename(data.with_name('old'))
            data.symlink_to('old')
            self.assertNotEqual(check().returncode, 0)

    def test_coresan_contract(self):
        config = tomllib.loads((ISO / 'vmm-san.toml').read_text())
        self.assertEqual(config['data']['data_dir'], '/var/lib/vmm-san')
        self.assertEqual(config['server']['port'], 7443)
        self.assertEqual(config['peer']['port'], 7444)
        self.assertFalse(config['peer']['secret'], 'Do not ship shared credentials')
        unit = (ISO / 'vmm-san.service').read_text()
        self.assertIn('mkdir -p "$ROOTFS_DIR/var/lib/vmm-san"', BUILDER)
        self.assertIn('ExecStartPre=/opt/vmm/vmm-appliance --mode check-san', unit)
        self.assertIn('RuntimeDirectory=vmm-san', unit)
        self.assertIn('RuntimeDirectoryMode=0750', unit)
        self.assertIn('Environment=VMM_SAN_SOCK_DIR=/run/vmm-san', unit)
        self.assertIn('ExecStart=/opt/vmm/vmm-san --config /etc/vmm/vmm-san.toml', unit)
        self.assertIn('Before=vmm-server.service', unit)
        self.assertIn('install -m 0600 "$SCRIPT_DIR/iso/vmm-san.toml"', BUILDER)
        self.assertIn('install -m 0644 "$SCRIPT_DIR/iso/$service.service"', BUILDER)
        self.assertIn('mgmt_socket = "/run/vmm-san/mgmt.sock"', BUILDER)
        server = (ISO / 'vmm-server.service').read_text()
        self.assertIn('ExecStartPre=/opt/vmm/vmm-appliance --mode check-storage', server)
        self.assertIn('Wants=systemd-networkd.service vmm-san.service', server)
        for service in (server, unit):
            self.assertIn('After=network.target systemd-networkd.service systemd-resolved.service', service)
        rules = (ISO / 'nftables.conf').read_text()
        for protocol, port in [('tcp', 7443), ('tcp', 7444), ('udp', 7445)]:
            self.assertIn(f'{protocol} dport {port} accept', rules)


if __name__ == '__main__':
    unittest.main()
