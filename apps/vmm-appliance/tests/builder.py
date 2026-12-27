"""Offline cross-checks for the Bookworm appliance payload. No system services."""
from datetime import datetime, timezone
from pathlib import Path
import subprocess
import shutil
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
        self.assertIn('systemctl --root="$ROOTFS_DIR" --force reenable systemd-resolved.service chrony.service', BUILDER)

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
                for package in ('python3', 'iproute2', 'libfuse3-3', 'fuse3', 'systemd-resolved', 'libvulkan1', 'libgcc-s1'):
                    self.assertIn(package, manual.split())
                    self.assertTrue(any('--no-download' in line and package in line.split() for line in lines))
                for service in ('vmm-server.service', 'vmm-san.service'):
                    self.assertEqual((system / service).read_bytes(), (ISO / service).read_bytes())
                self.assertFalse((etc / 'resolv.conf.bak').exists())
                self.assertEqual(str((etc / 'resolv.conf').readlink()), '/run/systemd/resolve/stub-resolv.conf')

    def test_worker_delivery_and_dependency_failures(self):
        def section(start, end):
            begin = BUILDER.index(start)
            return BUILDER[begin:BUILDER.index(end, begin)]
        copy = section("appliance_bins=(", "# Unmount source")
        install = section("# Copy CoreVM binaries", "# Clean old UI")
        check = section("# ash opens", "cleanup_mounts")
        script = """
            ROOT=$1
            CHROOT_TARGET_DIR=$1/target-src
            ROOTFS_DIR=$1/image
            BUILD_DIR=$1
            chroot() {
                shift
                case "$1" in
                    python3) [[ "$*" == *libvulkan.so.1* && "$2" == -IB && "$FAIL" != loader ]] ;;
                    ldd) if [[ "$2" == /opt/vmm/vmm-vgpu && "$FAIL" == worker ]]; then
                             echo "libgcc_s.so.1 => not found"
                         fi ;;
                    *) exit 2 ;;
                esac
            }
        """ + copy + install + check
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            release = root / "target-src/release"
            release.mkdir(parents=True)
            for binary in ("appliance", "server", "cluster", "san", "s3gw", "vgpu"):
                (release / f"vmm-{binary}").write_text(binary)
            for failure in ("", "loader", "worker"):
                result = subprocess.run(["bash", "-ec", 'FAIL=$2\n' + script, "test", root, failure],
                                        text=True, capture_output=True)
                self.assertEqual(result.returncode == 0, not failure, result.stderr)
                worker = root / "image/opt/vmm/vmm-vgpu"
                self.assertEqual(worker.read_text(), "vgpu")
                self.assertEqual(worker.stat().st_mode & 0o777, 0o755)
                if failure == "worker":
                    self.assertIn("Missing runtime library for vmm-vgpu", result.stdout)

    @unittest.skipUnless(shutil.which('systemctl'), 'systemctl --root required')
    def test_cached_install_links_follow_current_units(self):
        # Offline only. No service is started and every link is in the fixture.
        begin = BUILDER.index('systemctl --root="$ROOTFS_DIR" disable vmm-server')
        refresh = BUILDER[begin:BUILDER.index('mkdir -p "$ROOTFS_DIR/etc/systemd/resolved', begin)]
        roles = ('vmm-server.service', 'vmm-san.service', 'vmm-cluster.service', 'vmm-s3gw.service')
        with tempfile.TemporaryDirectory() as root:
            system = Path(root) / 'etc/systemd/system'
            vendor = Path(root) / 'usr/lib/systemd/system'
            obsolete = system / 'obsolete.target.wants'
            wants = system / 'multi-user.target.wants'
            vendor.mkdir(parents=True)
            obsolete.mkdir(parents=True)
            wants.mkdir()
            (vendor / 'multi-user.target').write_text('[Unit]\nDescription=Test target\n')
            simple = '[Unit]\nDescription=Fixture\n[Install]\nWantedBy=multi-user.target\n'
            (vendor / 'sysinit.target').write_text('[Unit]\nDescription=Early boot\n')
            (vendor / 'chrony.service').write_text(simple)
            alias = 'dbus-org.freedesktop.resolve1.service'
            dns = 'systemd-resolved.service'
            (vendor / dns).write_text(simple.replace('multi-user.target', 'sysinit.target') + 'Alias=' + alias + '\n')
            (system / alias).symlink_to('/usr/lib/systemd/system/old-resolver.service')
            (obsolete / dns).symlink_to('/usr/lib/systemd/system/' + dns)
            for service in roles:
                if (ISO / service).exists():
                    shutil.copyfile(ISO / service, system / service)
                else:
                    (system / service).write_text(simple)
                (obsolete / service).symlink_to('/etc/systemd/system/' + service)
            (wants / 'unrelated.service').symlink_to('/etc/systemd/system/unrelated.service')
            for _ in range(2):
                subprocess.run(['bash', '-ec', 'ROOTFS_DIR="$1"\n' + refresh, 'refresh', root],
                               check=True, capture_output=True)
                for service in (*roles, dns):
                    self.assertFalse((obsolete / service).is_symlink())
                for service in roles:
                    self.assertFalse((wants / service).is_symlink())
                self.assertTrue((wants / 'unrelated.service').is_symlink())
                for link in (system / alias, system / "sysinit.target.wants" / dns):
                    self.assertEqual(link.readlink().name, dns)
                self.assertTrue((wants / 'chrony.service').is_symlink())
                subprocess.run(['systemctl', '--root', root, 'enable', *roles],
                               check=True, capture_output=True)
                for service in roles:
                    self.assertEqual((wants / service).readlink().name, service)

    def test_final_san_unit_check_rejects_late_cache_changes(self):
        self.check_final_unit('vmm-san.service', (
            'RequiresMountsFor=/var/lib/vmm-san',
            'ExecStartPost=/opt/vmm/vmm-appliance --mode confirm-san',
        ))

    def test_final_server_unit_check_rejects_late_cache_changes(self):
        self.check_final_unit('vmm-server.service', (
            'ExecStartPre=/opt/vmm/vmm-appliance --mode check-storage',
            'After=',
            'Wants=',
        ))

    def check_final_unit(self, name, directives):
        # Refresh both obsolete units just as on cache reuse. Only mutate the
        # target after installation, then stop before the archive command.
        install = BUILDER.index('for service in vmm-server vmm-san')
        refresh = BUILDER[install:BUILDER.index('\ndone', install)] + '\ndone\n'
        start = BUILDER.index('# Check again after package scripts have run.')
        end = BUILDER.index('# Pack rootfs tarball', start)
        script = """
            ROOTFS_DIR="$1"
            SCRIPT_DIR="$2"
            chroot() { :; }
            check_cached_san() { :; }
        """
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'var/lib/vmm-san').mkdir(parents=True)
            system = root / 'etc/systemd/system'
            system.mkdir(parents=True)
            for service in ('vmm-server.service', 'vmm-san.service'):
                (system / service).write_text('After=obsolete.service')
            unit = system / name
            source = ISO / name
            original = source.read_text()

            def run(section):
                return subprocess.run(['bash', '-euc', script + section, 'verify', root, ISO.parent],
                                      text=True, capture_output=True)

            def verify():
                return run(BUILDER[start:end])

            installed = run(refresh)
            self.assertEqual(installed.returncode, 0, installed.stderr)
            for service in ('vmm-server.service', 'vmm-san.service'):
                self.assertEqual((system / service).read_bytes(), (ISO / service).read_bytes())
            self.assertEqual(verify().returncode, 0)
            for directive in directives:
                with self.subTest(directive=directive):
                    line = next(s for s in original.splitlines() if s.startswith(directive))
                    replacement = ''
                    if directive in ('After=', 'Wants='):
                        self.assertIn('vmm-san.service', line.split('=', 1)[1].split())
                        replacement = line.replace(' vmm-san.service', '')
                    stale = original.replace(line, replacement)
                    self.assertNotEqual(stale, original)
                    unit.write_text(stale)
                    result = verify()
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(str(unit), result.stderr)
                    self.assertEqual(unit.read_text(), stale)
            unit.unlink()
            self.assertNotEqual(verify().returncode, 0)
            unit.symlink_to(source)
            self.assertNotEqual(verify().returncode, 0)
            self.assertTrue(unit.is_symlink())

    def test_cache_must_not_ship_node_state(self):
        start = BUILDER.index('check_cached_san()')
        end = BUILDER.index('check_cached_san "$BUILD_DIR/rootfs-coresan"')
        self.assertLess(end, BUILDER.index('if [[ " $* " == *" --reset "'))
        preflight = BUILDER[start:end] + 'check_cached_san "$ROOTFS_DIR"'
        guard = BUILDER[start:end] + BUILDER[BUILDER.index('check_cached_san "$ROOTFS_DIR"'):BUILDER.index('# Pack rootfs tarball')]
        with tempfile.TemporaryDirectory() as root:
            def check(script=guard):
                return subprocess.run(['bash', '-ec', 'ROOTFS_DIR="$1"\n' + script,
                                       'guard', root], capture_output=True)
            data = Path(root) / 'var/lib/vmm-san'
            self.assertEqual(check(preflight).returncode, 0)
            self.assertNotEqual(check().returncode, 0)
            data.mkdir(parents=True)
            self.assertEqual(check().returncode, 0)
            previous = data / '.previous'
            previous.write_bytes(b'preserve')
            self.assertNotEqual(check(preflight).returncode, 0)
            self.assertNotEqual(check().returncode, 0)
            self.assertEqual(previous.read_bytes(), b'preserve')
            data.rename(data.with_name('old'))
            data.symlink_to('old')
            self.assertNotEqual(check().returncode, 0)

    def test_failed_publication_preserves_previous_image_and_checksum(self):
        # Use the builder's actual naming and publication code with tiny byte fixtures.
        names = BUILDER[BUILDER.index('# ISO output filename'):BUILDER.index('echo "Building CoreVM Appliance')]
        final = BUILDER[BUILDER.index('# Publish only complete output'):]
        script = """
            ROOT="$1"
            BUILD_DIR="$ROOT/dist/iso-build"
            ISO_STAGING="$BUILD_DIR/staging"
            COREVM_VERSION=fixture
            COREVM_ISO_TIMESTAMP="$2"
            BUILD_TIMESTAMP=20261226T215959Z
            fault="$3"
            mkdir -p "$ISO_STAGING"
            xorriso() {
                [[ "$3" == -o ]] || return 2
                if [[ "$fault" == empty ]]; then : > "$4"; return 0; fi
                printf 'fixture' > "$4"
                [[ "$fault" != partial ]]
            }
            sha256sum() {
                [[ "$fault" != hash ]] || return 1
                command sha256sum "$@"
            }
            mv() {
                if [[ "$fault" == rename && "$3" == "$ISO_OUTPUT" ]]; then return 1; fi
                command mv "$@"
            }
        """ + names + final
        with tempfile.TemporaryDirectory() as root:
            dist = Path(root) / 'dist'
            def run(fault, timestamp=0):
                result = subprocess.run(['bash', '-euo', 'pipefail', '-c', script,
                                         'publish', root, str(timestamp), fault],
                                        text=True, capture_output=True)
                self.assertEqual(result.returncode == 0, not fault, result.stderr)
                self.assertEqual('[9/9] Done!' in result.stdout, not fault)
                self.assertFalse(list((dist / 'iso-build').glob('.publish.*')))
            image = dist / 'corevm-appliance-fixture.iso'
            checksum = image.with_suffix('.iso.sha256')
            run('rename')
            self.assertFalse(image.exists() or checksum.exists())
            image.write_bytes(b'previous image')
            checksum.write_bytes(b'previous checksum')
            for fault in ('empty', 'partial', 'hash', 'rename'):
                run(fault)
                self.assertEqual(image.read_bytes(), b'previous image')
                self.assertEqual(checksum.read_bytes(), b'previous checksum')
            for stamp in (0, 1):
                run('', stamp)
                name = 'corevm-appliance-fixture' + ('-20261226T215959Z' if stamp else '') + '.iso'
                sidecar = dist / (name + '.sha256')
                self.assertIn('# BUILD_TIMESTAMP=20261226T215959Z', sidecar.read_text())
                self.assertEqual((dist / name).read_bytes(), b'fixture')
                expected = datetime(2026, 12, 26, 21, 59, 59, tzinfo=timezone.utc).timestamp()
                self.assertEqual((dist / name).stat().st_mtime, expected)
                self.assertEqual(sidecar.stat().st_mtime, expected)
                subprocess.run(['sha256sum', '-c', sidecar.name], cwd=dist, check=True, capture_output=True)

    def test_coresan_contract(self):
        config = tomllib.loads((ISO / 'vmm-san.toml').read_text())
        self.assertEqual(config['data']['data_dir'], '/var/lib/vmm-san')
        self.assertEqual(config['server']['port'], 7443)
        self.assertEqual(config['peer']['port'], 7444)
        self.assertFalse(config['peer']['secret'], 'Do not ship shared credentials')
        unit = (ISO / 'vmm-san.service').read_text()
        self.assertIn('mkdir -p "$ROOTFS_DIR/var/lib/vmm-san"', BUILDER)
        self.assertIn('ExecStartPre=/opt/vmm/vmm-appliance --mode prepare-san', unit)
        self.assertLess(unit.index('ss -xlH'), unit.index('ExecStartPost=/opt/vmm/vmm-appliance --mode confirm-san'))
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
