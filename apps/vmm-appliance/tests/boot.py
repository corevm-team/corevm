"""Small offline Bookworm fixtures. No chroot, debootstrap, network or service start."""
from graphlib import CycleError, TopologicalSorter
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import tempfile
import tomllib
import unittest

TOOLS = Path(__file__).resolve().parents[3] / 'tools'
BUILDER = (TOOLS / 'build-iso.sh').read_text()
PRECHECK = BUILDER[BUILDER.index('kernel_version()'):BUILDER.index('bootstrap_args=(')]
BOOTSTRAP = BUILDER[BUILDER.index('# Step 4: Build live environment'):BUILDER.index('# Ensure squashfs')]
PACKAGES = PRECHECK.split('live_packages=', 1)[1].splitlines()[0].split(',')


class BiosFiles(unittest.TestCase):
    files = ('isolinux.bin', 'isohdpfx.bin', 'ldlinux.c32', 'menu.c32', 'libcom32.c32', 'libutil.c32')

    @staticmethod
    def location(deps, name):
        package = 'ISOLINUX' if name.endswith('.bin') else 'syslinux/modules/bios'
        return deps / 'usr/lib' / package / name

    def test_isolated_preflight_and_copy(self):
        # Use the builder prefix with the two host search roots redirected to
        # empty fixtures. Never include the privileged part of the builder.
        prefix = BUILDER[:BUILDER.index('# Must run as root')]
        self.assertIn('bios_boot_files "$ISO_STAGING/isolinux"', BUILDER)
        self.assertNotIn('bump-version.sh', prefix)
        self.assertNotIn('npm ci', prefix)
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            root = work / 'isolated checkout'
            (root / 'tools').mkdir(parents=True)
            (root / 'Cargo.toml').touch()
            deps = work / 'main checkout/dist/deps'
            system = work / 'system'
            (system / 'usr/lib').mkdir(parents=True)
            (system / 'usr/share').mkdir()
            dest = work / 'staging'
            dest.mkdir()
            script = root / 'tools/build-iso.sh'
            prefix = prefix.replace('boot_system_roots=(/usr/lib /usr/share)',
                                    'boot_system_roots=("$PWD/system/usr/lib" "$PWD/system/usr/share")')
            self.assertIn('boot_system_roots=("$PWD/system/', prefix)
            def run(*args, override=None, before_copy=''):
                script.write_text(prefix + before_copy + '\ncd "$ROOT"\nbios_boot_files "$stage"\n')
                env = {'PATH': '/usr/bin:/bin', 'stage': str(dest)}
                if override is not None:
                    env['COREVM_DEPS'] = str(override)
                return subprocess.run(['bash', script, *args], env=env, cwd=work,
                                      text=True, capture_output=True)
            missing = run('--reset')
            self.assertNotEqual(missing.returncode, 0)
            for item in (*self.files, 'COREVM_DEPS', str(root / 'dist/deps'), 'parent of usr'):
                self.assertIn(item, missing.stderr)
            self.assertFalse((root / 'dist').exists())
            for name in self.files:
                path = self.location(deps, name)
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(name)
            check = run('--check-boot-files', override=deps)
            self.assertEqual(check.returncode, 0, check.stderr)
            self.assertEqual(len(check.stdout.splitlines()), 6)
            self.assertFalse(list(dest.iterdir()))
            # Changing one input after preflight must not mix in a host file.
            fallback = self.location(system, 'menu.c32')
            fallback.parent.mkdir(parents=True)
            fallback.write_text('other')
            changed = run(override=deps, before_copy=': > "$COREVM_DEPS/usr/lib/syslinux/modules/bios/menu.c32"')
            self.assertNotEqual(changed.returncode, 0)
            self.assertIn('menu.c32', changed.stderr)
            self.assertFalse(list(dest.iterdir()))
            menu = self.location(deps, 'menu.c32')
            menu.write_text('menu.c32')
            copy = run(override=deps.relative_to(work))
            self.assertEqual(copy.returncode, 0, copy.stderr)
            self.assertEqual({p.name: p.read_text() for p in dest.iterdir()},
                             {name: name for name in self.files})
            menu.unlink()
            self.assertEqual(run(override=deps).returncode, 0)
            self.assertEqual((dest / 'menu.c32').read_text(), 'other')
            fallback.unlink()
            self.location(deps, 'ldlinux.c32').write_bytes(b'')
            for subdir in ('efi64', 'vmware'):
                excluded = system / 'usr/lib' / subdir
                excluded.mkdir()
                (excluded / 'menu.c32').write_text('wrong variant')
            failed = run('--check-boot-files', override=deps)
            self.assertNotEqual(failed.returncode, 0)
            self.assertIn('ldlinux.c32', failed.stderr)
            self.assertIn('menu.c32', failed.stderr)
            self.assertIn(str(deps), failed.stderr)


class LiveCache(unittest.TestCase):
    def test_interrupted_bootstrap_is_never_reused(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / 'live-root'
            def check(script=PRECHECK):
                return subprocess.run(['bash', '-euo', 'pipefail', '-c',
                                       'BUILD_DIR="$1"\n' + script, 'test', tmp],
                                      capture_output=True, text=True)
            self.assertEqual(check().returncode, 0)
            self.assertFalse(root.exists())
            for file in ('boot/vmlinuz-1', 'boot/initrd.img-1', 'usr/lib/systemd/systemd',
                         'usr/sbin/update-initramfs', 'usr/bin/udevadm', 'usr/sbin/parted',
                         'usr/share/initramfs-tools/hooks/live', 'usr/share/initramfs-tools/scripts/live'):
                target = root / file
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(b'fixture')
                target.chmod(0o755)
            status = root / 'var/lib/dpkg/status'
            status.parent.mkdir(parents=True)
            complete = ''.join(f'Package: {p}\nStatus: install ok installed\n\n' for p in PACKAGES)
            for partial in ('', 'Package: linux-image-amd64\n', complete.replace('ok installed', 'ok unpacked', 1)):
                status.write_text(partial)
                self.assertNotEqual(check().returncode, 0)
            status.write_text(complete)
            (root / 'debootstrap').mkdir()
            self.assertNotEqual(check().returncode, 0)
            (root / 'debootstrap').rmdir()
            run = check()
            self.assertEqual(run.returncode, 0, run.stderr + run.stdout)
            hook = root / 'usr/share/initramfs-tools/hooks/live'
            hook.write_bytes(b'')
            self.assertNotEqual(check().returncode, 0)
            hook.write_bytes(b'fixture')
            saved = Path(tmp) / 'fixture'
            root.rename(saved)
            # Even a complete-looking tree must not be trusted after a failed exit.
            stub = 'bootstrap_args=()\ndebootstrap() { mv "$BUILD_DIR/fixture" "$LIVE_DIR"; return 17; }\n'
            run = check(PRECHECK + stub + BOOTSTRAP)
            self.assertEqual(run.returncode, 17)
            self.assertIn('Interrupted live-root', check().stderr)
            self.assertEqual(status.read_text(), complete)
            root.rename(saved)
            (Path(tmp) / '.live-bootstrap-pending').unlink()
            run = check(PRECHECK + stub.replace('return 17', 'return 0') + BOOTSTRAP)
            self.assertEqual(run.returncode, 0, run.stderr)
            self.assertIn('Reusing existing live', check(PRECHECK + BOOTSTRAP).stdout)


def install_units(root):
    system = root / 'etc/systemd/system'
    start = BUILDER.index('# Copy systemd service files')
    end = BUILDER.index('# Configure FUSE', start)
    subprocess.run(['bash', '-ec', 'ROOTFS_DIR="$1"; SCRIPT_DIR="$2"\n' + BUILDER[start:end],
                   'units', root, TOOLS], check=True)
    (system / 'multi-user.target').write_text('[Unit]\nDescription=Test target\n')
    return system


def boot_order(units, enabled):
    # Ordering does not activate a unit. First expand the activation set,
    # then resolve Before/After only within that set.
    started = set(enabled)
    pending = list(enabled)
    edges = []
    while pending:
        unit = pending.pop()
        section = units.get(unit, '').partition('[Unit]')[2].split('\n[', 1)[0]
        for line in section.splitlines():
            directive, _, value = line.partition('=')
            for target in value.split():
                if directive in ('Requires', 'Wants', 'BindsTo', 'Upholds'):
                    if target not in started:
                        started.add(target)
                        pending.append(target)
                elif directive == 'RequiresMountsFor':
                    # Model systemd.unit's Requires + After for mount units
                    # covering this path. A sibling directory is not a parent.
                    for mount, content in units.items():
                        if not mount.endswith('.mount'):
                            continue
                        where = re.search(r'^Where=(.+)$', content, re.M)
                        if where and Path(target).is_relative_to(where[1]):
                            edges.append((unit, mount))
                            if mount not in started:
                                started.add(mount)
                                pending.append(mount)
                elif directive == 'After':
                    edges.append((unit, target))
                elif directive == 'Before':
                    edges.append((target, unit))
    graph = TopologicalSorter()
    for unit in sorted(started):
        graph.add(unit)
    for later, earlier in edges:
        if later in started and earlier in started:
            graph.add(later, earlier)
    return list(graph.static_order())


class StartOrder(unittest.TestCase):
    @unittest.skipUnless(shutil.which('systemctl'), 'systemctl --root required')
    def test_installed_roles(self):
        installer = (Path(__file__).resolve().parents[1] / 'src/installer/progress.rs').read_text()
        assignment = installer.split('for svc in &[', 1)[1].split(']', 1)[0]
        common = re.findall(r'"(vmm-[a-z0-9-]+[.]service)"', assignment)
        self.assertEqual(set(common), {'vmm-server.service', 'vmm-san.service', 'vmm-s3gw.service'})
        self.assertRegex(installer, r'if matches![(]role, ApplianceRole::Cluster[)] [{]\s*if let Err[(]e[)] = enable_service[(]target, "vmm-cluster.service"[)]')
        with tempfile.TemporaryDirectory() as tmp:
            for node in ('node1', 'node2', 'controller'):
                root = Path(tmp) / node
                system = install_units(root)
                services = common.copy()
                if node == 'controller':
                    services.append('vmm-cluster.service')
                subprocess.run(['systemctl', '--root', root, 'enable', *services], check=True, capture_output=True)
                wants = system / 'multi-user.target.wants'
                self.assertEqual({p.name for p in wants.iterdir()}, set(services))
                for service in services:
                    unit = (system / service).read_text()
                    if service == 'vmm-san.service':
                        self.assertLess(unit.index('--mode prepare-san'), unit.index('ExecStart='))
                        self.assertLess(unit.index('/api/status'), unit.index('--mode confirm-san'))
                    else:
                        after = next(line for line in unit.splitlines() if line.startswith('After='))
                        self.assertIn('vmm-san.service', after.split('=', 1)[1].split())

    @unittest.skipUnless(shutil.which('systemctl'), 'systemctl --root required')
    def test_single_host_restart_order_without_controller(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            system = install_units(root)
            units = {p.name: p.read_text() for p in system.glob('vmm-*.service')}
            controller = 'vmm-cluster.service'
            san = 'vmm-san.service'
            agent = 'vmm-server.service'
            dcui = 'vmm-dcui.service'
            # Make the controller unavailable in this one fixture only.
            (system / controller).unlink()
            (system / controller).symlink_to('/dev/null')
            local = [san, agent, dcui, 'vmm-s3gw.service']
            subprocess.run(['systemctl', '--root', root, 'enable', *local],
                           capture_output=True, check=True)
            enabled = {p.name for p in (system / 'multi-user.target.wants').iterdir()}
            self.assertEqual(enabled, set(local))
            for unit in local:
                dependencies = [line for line in units[unit].splitlines()
                                if line.startswith(('After=', 'Before=', 'PartOf=', 'Requisite=',
                                                    'Requires=', 'Wants=', 'BindsTo=', 'Exec'))]
                self.assertNotIn(controller, ' '.join(dependencies))
                self.assertNotIn('--force-reset', ' '.join(dependencies))
            self.assertNotIn('Requires=vmm-san.service', units[agent])
            self.assertIn('Requires=vmm-san.service', units['vmm-s3gw.service'])
            self.assertIn('ExecStartPre=/opt/vmm/vmm-appliance --mode check-storage', units[agent])
            for start in (enabled, [agent], [san], [dcui]):
                order = boot_order(units, start)
                self.assertNotIn(controller, order)
                self.assertNotIn('network-online.target', order)
                if agent in order:
                    self.assertLess(order.index(san), order.index(agent))
                if start == [dcui]:
                    self.assertNotIn(san, order)
                    self.assertNotIn(agent, order)
            # Check the combined local role too, without starting another host.
            combined = enabled | {controller}
            order = boot_order(units, combined)
            self.assertLess(order.index(san), order.index(controller))
            cycle = {**units, san: units[san].replace('[Unit]', '[Unit]\nAfter=vmm-cluster.service')}
            with self.assertRaises(CycleError):
                boot_order(cycle, combined)

    @unittest.skipUnless(shutil.which('systemctl') and shutil.which('systemd-escape'),
                         'offline systemd tools required')
    def test_installed_san_mount_order_on_root_and_separate_storage(self):
        def mount(path):
            return subprocess.check_output(
                ['systemd-escape', '--path', '--suffix=mount', '--', path], text=True).strip()

        san, server = 'vmm-san.service', 'vmm-server.service'
        data = tomllib.loads((TOOLS / 'iso/vmm-san.toml').read_text())['data']['data_dir']
        self.assertEqual(data, '/var/lib/vmm-san')
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            system = install_units(root)
            self.assertEqual((system / san).read_bytes(), (TOOLS / 'iso' / san).read_bytes())
            subprocess.run(['systemctl', '--root', root, 'enable', san, server],
                           check=True, capture_output=True)
            self.assertTrue((system / 'multi-user.target.wants' / san).is_symlink())
            units = {p.name: p.read_text() for p in system.glob('vmm-*.service')}
            section = units[san].split('[Service]')[0]
            self.assertEqual(re.findall(r'^RequiresMountsFor=(.*)$', section, re.M), [data])
            self.assertNotIn('ConditionPathIsMountPoint', section)
            self.assertNotIn('AssertPathIsMountPoint', section)
            self.assertIn('ExecStartPre=/opt/vmm/vmm-appliance --mode prepare-san', units[san])
            self.assertIn('ExecStartPost=/opt/vmm/vmm-appliance --mode confirm-san', units[san])
            self.assertIn('Wants=', units[server])
            self.assertNotRegex(units[server], r'(?m)^(Requires|BindsTo)=.*vmm-san[.]service')
            for path in ('/', '/var/lib/vmm'):
                units[mount(path)] = f'[Mount]\nWhere={path}\n'
            order = boot_order(units, [server])
            self.assertLess(order.index(mount('/')), order.index(san))
            self.assertLess(order.index(san), order.index(server))
            self.assertNotIn(mount(data), order)
            self.assertNotIn(mount('/var/lib/vmm'), order)
            for path in ('/var/lib', data):
                units[mount(path)] = f'[Mount]\nWhere={path}\n'
                order = boot_order(units, [server])
                self.assertLess(order.index(mount(path)), order.index(san))
                self.assertLess(order.index(san), order.index(server))
                self.assertNotIn(mount('/var/lib/vmm'), order)

    def test_management_listener_alone_is_not_ready(self):
        unit = (TOOLS / 'iso/vmm-san.service').read_text()
        line = next(s for s in unit.splitlines() if s.startswith('ExecStartPost=/bin/sh'))
        command = shlex.split(line.split('=', 1)[1])[2]
        stub = """
            seq() { echo 1; }
            sleep() { :; }
            ss() { echo "$uds"; }
            curl() {
                [ "$*" = "-q --noproxy * -fsS --max-time 2 -o /dev/null http://127.0.0.1:7443/api/status" ] || return 2
                return "$api"
            }
        """
        for uds, api, ok in [('', 0, False), ('/run/vmm-san/mgmt.sock ', 1, False),
                             ('/run/vmm-san/mgmt.sock ', 0, True)]:
            result = subprocess.run(['/bin/sh', '-ec', 'uds="$1"; api="$2"\n' + stub + command,
                                     'ready', uds, str(api)], capture_output=True)
            self.assertEqual(result.returncode == 0, ok, result.stderr)


if __name__ == '__main__':
    unittest.main()
