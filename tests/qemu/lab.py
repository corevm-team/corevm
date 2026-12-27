"""Private CoreVM lab. Run from the repository root."""
import argparse
import base64
import hashlib
import uuid
from urllib.parse import quote
from datetime import datetime
import zlib
import http.client
import json
import os
import runpy
import re
import secrets
import socket
import shlex
import shutil
import select
import subprocess
import tarfile
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from contextlib import ExitStack
from pathlib import Path

import iso_metrics
from iso_metrics import phase, http_status, RegistrationError, SerialFrameError
import shared_storage
import network_check
import probe_link

HERE = Path(__file__).resolve().parent
qemu = runpy.run_path(str(HERE.parents[1] / 'tools/qemu-debian-migration.py'))
NAMES = ['node1', 'node2', 'controller']
IPS = ['10.77.0.11', '10.77.0.12', '10.77.0.13']
MACS = ['52:54:00:77:00:11', '52:54:00:77:00:12', '52:54:00:77:00:13']


def payload(root, binaries, use_pipes):
    files = [Path('/usr/bin/busybox')]
    if use_pipes:
        files.append(root / 'link')
        subprocess.run(['cc', '-static', '-O2', HERE / 'link.c', '-o', root / 'link'], check=True)
    lib = Path('/usr/lib/x86_64-linux-gnu')
    files += [binaries / 'vmm-server', binaries / 'vmm-cluster']
    files += [lib / name for name in ('libm.so.6', 'libgcc_s.so.1', 'libc.so.6',
                                         'ld-linux-x86-64.so.2')]
    with tarfile.open(root / 'tools.tar', 'w', dereference=True) as tar:
        for path in files:
            tar.add(path, arcname=path.name)


def pipe_network(root, stack):
    # No host TAP, bridge, TCP listener or route. Only local FIFO endpoints.
    outputs = {}
    args = []
    for name in NAMES:
        base = root / name
        for ext in ('.in', '.out'):
            os.mkfifo(base.with_suffix(ext))
        reader = os.open(base.with_suffix('.out'), os.O_RDWR | os.O_NONBLOCK)
        writer = os.open(base.with_suffix('.in'), os.O_RDWR | os.O_NONBLOCK)
        stack.callback(os.close, reader)
        stack.callback(os.close, writer)
        outputs[reader] = writer
        args.append(['-device', 'virtio-serial-pci', '-chardev', f'pipe,id=lan,path={base}',
                     '-device', 'virtserialport,chardev=lan,name=lab'])
    done = threading.Event()

    def hub():
        buffers = {fd: bytearray() for fd in outputs}
        while not done.is_set():
            for fd in select.select(list(outputs), [], [], .2)[0]:
                buf = buffers[fd]
                buf.extend(os.read(fd, 65536))
                while len(buf) >= 2:
                    size = int.from_bytes(buf[:2], 'big') + 2
                    if size > len(buf):
                        break
                    for peer, writer in outputs.items():
                        if peer != fd:
                            try:
                                os.write(writer, buf[:size])
                            except BlockingIOError:
                                pass  # Drop a full frame under congestion.
                    del buf[:size]

    thread = threading.Thread(target=hub)
    thread.start()
    stack.callback(thread.join)
    stack.callback(done.set)
    return args


def shell(console, script, timeout=120, *, probe=False):
    # The echoed command cannot contain the expanded markers. Wait for the
    # entire exit status, even when recv splits a multi-digit return code.
    tag = secrets.token_hex(12)
    line = (f"printf '\\nLAB-%s-BEGIN\\n' {tag}; ( {script} ); "
            f"printf '\\nLAB-%s-END-%s\\n' {tag} \"$?\"\r").encode()
    if probe and len(line) > 4096:
        raise SerialFrameError('Serial command too long')
    marker = b'LAB-' + tag.encode()
    pattern = (rb'(?s)\n' + marker + rb'-BEGIN\r*\n(.*?)\r*\n'
               + marker + rb'-END-([0-9]{1,3})\r*\n')
    try:
        console.sendall(line)
        result = qemu['expect'](console, pattern, timeout)
    except (RuntimeError, OSError):
        raise SerialFrameError('Incomplete serial response') from None
    status = int(result[2])
    if probe:
        # appliance_san prints one newline-terminated record, including on
        # assertion failure. Never accept a success line from a failed process.
        record = re.fullmatch(rb'([^\r\n]+)\r*\n', result[1])
        if not record or status != int(record[1].startswith(b'SAN-FAIL ')):
            raise RuntimeError('Invalid probe response')
        return record[1].decode(errors='replace')
    if status:
        raise RuntimeError('Serial command failed', status)
    return result[1].decode(errors='replace').strip()


def debian(root, stack, args):
    use_pipes = args.accel == 'tcg'
    payload(root, args.bin_dir, use_pipes)
    network = pipe_network(root, stack) if use_pipes else ethernet(root, False)
    pool = stack.enter_context(ThreadPoolExecutor(3))
    disks = [root / f'{name}.qcow2' for name in NAMES]
    for disk in disks:
        qemu['overlay'](args.image, disk)
    nodes = [None] * 3

    def setup(i, vm, console):
        qemu['login'](console)
        console.sendall(b"stty -echo; PS1=''; echo SHELL-$$\r")
        qemu['expect'](console, rb'SHELL-\d+')
        vm.preview.step('Privates Ethernet einrichten')
        shell(console, 'mkdir /lab && cd /lab && tar xf /dev/vdb')
        if use_pipes:
            shell(console, 'modprobe virtio_console && modprobe tun && udevadm settle')
            shell(console, 'cd /lab; ./link /dev/vport*p1 </dev/null >/tmp/link.log 2>&1 & '
                  'for n in {1..15}; do test -e /sys/class/net/lab0 && exit 0; sleep 1; done; '
                  'ls /dev/vport*; cat /tmp/link.log; exit 1')
        shell(console, 'dev=$(ls /sys/class/net | grep -vx lo) && ip link set "$dev" up && '
              f'ip addr replace {IPS[i]}/24 dev "$dev" && hostname {NAMES[i]}')
        if i == 0:
            shell(console, 'truncate -s 8M /tmp/lab-local.raw')
        binary = 'vmm-cluster' if i == 2 else 'vmm-server'
        shell(console, 'cd /lab; ./ld-linux-x86-64.so.2 --library-path . ./' +
              binary + ' </dev/null >/tmp/service.log 2>&1 & sleep 1; kill -0 $! || '
              '{ tail /tmp/service.log; exit 1; }')
        print(NAMES[i], 'ready', flush=True)

    jobs = []
    # The controller owns the Unix listeners. Start the peers only once it is ready.
    for i in (2, 0, 1):
        options = network[i] + ['-drive', f'file={root}/tools.tar,if=virtio,format=raw,readonly=on']
        vm, console = qemu['node'](stack, disks[i], args.accel, 'Debian · ' + NAMES[i], options)
        vm.preview.step('Debian bootet')
        nodes[i] = vm, console
        jobs.append(pool.submit(setup, i, vm, console))
    for job in as_completed(jobs):
        job.result()
    for i, (vm, console) in enumerate(nodes):
        for j, ip in enumerate(IPS):
            if i != j:
                shell(console, f'/lab/busybox ping -c 1 -W 5 {ip}')
                print(NAMES[i], '->', ip, 'OK', flush=True)
        vm.preview.step('Netz geprüft')
    for vm, console in nodes:
        shell(console, 'for i in {1..120}; do grep -qi listening /tmp/service.log && exit 0; '
              'sleep 1; done; tail /tmp/service.log; exit 1', 180)
    nodes[2][0].preview.step('Registrierung, Heartbeats und Migrationsschutz prüfen')
    register(nodes[2][1])
    for vm, console in nodes:
        vm.preview.finish(True, 'Verbindung geprüft')


def register(console=None, endpoint=None, inventory=None, san_ids=None):
    token = ''

    def api(path, data=None, expected=200):
        method = 'POST' if data is not None else 'GET'
        body = json.dumps(data) if data is not None else ''
        headers = [f'{method} /api/{path} HTTP/1.0', 'Host: 10.77.0.13:9443',
                   'Content-Type: application/json', f'Content-Length: {len(body)}']
        if token:
            headers.append(f'Authorization: Bearer {token}')
        request = '\r\n'.join(headers) + '\r\n\r\n' + body
        if endpoint:
            status, response = request_unix(endpoint, request)
        else:
            request = request.replace('\r\n', '\\r\\n')
            try:
                out = shell(console, "exec 3<>/dev/tcp/10.77.0.13/9443 || exit 1; "
                            f"printf '%b' {shlex.quote(request)} >&3; cat <&3", 180)
            except (RuntimeError, OSError):
                # Serial exception tails may include the authorization header.
                raise RuntimeError(f'{path}: serial HTTP exchange failed') from None
            match = re.search(r'HTTP/1\.[01] (\d{3}) .*?\n\n(.*)', out.replace('\r', ''), re.S)
            if not match:
                raise RuntimeError(f'{path}: invalid HTTP response')
            status = int(match[1])
            response = json.JSONDecoder().raw_decode(match[2].lstrip())[0]
        http_status(status)
        if status != expected:
            raise RuntimeError('Unexpected controller HTTP status', status)
        return response

    with phase('controller_login', 'controller'):
        token = api('auth/login', dict(username='admin', password='admin'))['access_token']
    with phase('cluster_create', 'controller'):
        cluster = api('clusters', dict(name='lab'))['id']
    ids = []
    for i, ip in enumerate(IPS[:2]):
        with phase('register', NAMES[i]):
            host = api('hosts', dict(address=f'http://{ip}:8443', cluster_id=cluster,
                       admin_username='admin', admin_password='admin'))
            ids.append(host['id'])
            print('Registered', ip, flush=True)
    initial = None
    with phase('heartbeats'):
        if san_ids is not None:
            initial = registered_heartbeat(api, cluster, ids, san_ids)
        else:
            for _ in range(40):
                hosts = api('hosts')
                if len(set(ids)) == 2 and {h['id'] for h in hosts if h['status'] == 'online'} == set(ids):
                    break
                time.sleep(2)
            else:
                raise RuntimeError('No confirmed heartbeat', [h['status'] for h in hosts])
        print('Both hosts online', flush=True)

    # A local-only image must never be accepted for a shared-storage migration.
    config = dict(uuid=secrets.token_hex(16), name='local-only', guest_os='debian',
                  guest_arch='x64', ram_mb=64, cpu_cores=1, disk_images=['/tmp/lab-local.raw'],
                  iso_image='', boot_order='disk', bios_type='seabios', gpu_model='stdvga',
                  vram_mb=16, nic_model='e1000', net_enabled=False, net_mode='usermode',
                  net_host_nic='', mac_mode='dynamic', mac_address='', audio_enabled=False,
                  usb_tablet=False, ram_alloc='ondemand', diagnostics=False,
                  disk_cache_mb=0, disk_cache_mode='none')
    with phase('local_provision', 'node1'):
        vm = api('vms', dict(name=config['name'], cluster_id=cluster, host_id=ids[0], config=config))
        path = 'vms/' + vm['id']
    with phase('local_migration_guard'):
        error = api(path + '/migrate', dict(target_host_id=ids[1]), expected=409)['error']
        if not ('CoreSAN' in error and 'expected /vmm/san/' in error) or api(path)['vm']['host_id'] != ids[0]:
            raise RuntimeError('Unexpected migration decision')
        print('Migration rejected, source assignment preserved (local storage)', flush=True)
    if inventory:
        inventory(api, cluster, ids, config, initial)


def nic(index):
    return ['-device', f'virtio-net-pci,netdev=lan,mac={MACS[index]}']


def boot_identity(reply, name, seen):
    codes = {'unit': 'san_service_missing', 'pid': 'san_service_missing',
             'missing_id': 'san_node_id_missing', 'node_id': 'san_node_id_invalid',
             'management': 'san_management_missing', 'sockets': 'san_management_missing',
             'persistence': 'san_persistence_missing', 'active_db': 'san_persistence_missing',
             'marker': 'san_marker_remaining', 'imports': 'san_probe_import_failed',
             'api': 'san_status_api_failed', 'api_timeout': 'san_status_timeout',
             'db_read': 'san_database_unreadable',
             'header': 'san_database_invalid', 'stored_id': 'san_stored_id_mismatch'}
    if reply.startswith('SAN-FAIL '):
        raise RegistrationError(codes.get(reply[9:], 'san_boot_probe_failed'), name)
    match = re.fullmatch(r'SAN-BOOT ([a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12})', reply)
    if not match:
        raise RegistrationError('san_boot_probe_failed', name)
    if int(match[1].replace('-', ''), 16) == 0:
        raise RegistrationError('san_node_id_invalid', name)
    if match[1] in seen:
        raise RegistrationError('san_node_id_duplicate', name)
    return match[1]


def probe_program(source):
    payload = base64.b64encode(zlib.compress(source)).decode()
    # Keep one physical console line even if importing the probe fails before main.
    code = (f'try:\n import base64,zlib\n exec(zlib.decompress(base64.b64decode("{payload}")))'
            '\nexcept ImportError:\n print("SAN-FAIL imports")\n raise SystemExit(1)')
    return f'exec({code!r})'


def check_appliance_san(consoles, nodes, previous=None):
    # The installed kernel serial path is the only one with guest-local access.
    # No extra NIC, listener, SSH session, filesystem write or volume creation.
    program = probe_program((HERE/'appliance_san.py').read_bytes())
    seen = []
    for i, name in enumerate(NAMES):
        role = 'Cluster' if i == 2 else 'Server'
        stage = 'coresan_boot' if previous is None else ('coresan_reboot' if i == 0 else 'coresan_recheck')
        with phase(stage, name):
            nodes[i].preview.step('CoreSAN · Dienst, Identität, Datenverzeichnis und Management-UDS')
            command = f'python3 -IB -c {shlex.quote(program)} {role} {name}'
            if len(command) > 3900:
                raise RuntimeError('CoreSAN probe exceeds console limit')
            try:
                reply = shell(consoles[i], command, timeout=100, probe=True)
            except SerialFrameError:
                raise RegistrationError('san_serial_frame_invalid', name) from None
            except (RuntimeError, OSError):
                raise RegistrationError('san_boot_probe_failed', name) from None
            identity = boot_identity(reply, name, seen)
            if previous is not None and previous[i] != identity:
                raise RegistrationError('san_node_id_changed', name)
            seen.append(identity)
            iso_metrics.boot_observed(role, hashlib.sha256(identity.encode()).hexdigest())
    return seen


def serial_login(console, password):
    try:
        qemu['expect'](console, b'login:', 180)
        console.sendall(b'root\r')
        qemu['expect'](console, b'Password:', 15)
        console.sendall(password.encode() + b'\r')
        qemu['expect'](console, b'# ', 30)
        console.sendall(b"stty -echo; PS1=''; echo SHELL-$$\r")
        qemu['expect'](console, rb'SHELL-\d+', 10)
    except (OSError, RuntimeError):
        raise RuntimeError('Private serial login failed') from None


def registered_heartbeat(api, cluster, ids, identities, *, fresh=True, before=None):
    # Compare controller timestamps to earlier samples from that same controller.
    # Host clocks and the time of the HTTP request are not authoritative.
    first = [None, None]
    for _ in range(45):
        rows = api('hosts')
        if len(rows) != 2 or len(set(ids)) != 2 or {h['id'] for h in rows} != set(ids):
            raise RegistrationError('san_host_set_changed', 'controller')
        by_id = {h['id']: h for h in rows}
        hosts = [by_id[key] for key in ids]
        reported = [host.get('san_node_id') for host in hosts]
        if isinstance(reported[0], str) and reported[0].strip() and reported[0] == reported[1]:
            raise RegistrationError('san_node_id_duplicate', 'node1' if reported[0] == identities[1] else 'node2')
        pending = []
        samples = []
        for i, host in enumerate(hosts):
            name = NAMES[i]
            if host.get('cluster_id') != cluster or host.get('address') != f'http://{IPS[i]}:8443':
                raise RegistrationError('san_assignment_changed', name)
            if isinstance(reported[i], str) and reported[i].strip() and reported[i] != identities[i]:
                raise RegistrationError('san_node_id_changed', name)
            stamp = host.get('last_heartbeat')
            try:
                beat = datetime.strptime(stamp, '%Y-%m-%d %H:%M:%S')
            except (TypeError, ValueError):
                pending.append(('san_heartbeat_missing', name))
                continue
            samples.append(beat)
            if host.get('status') != 'online' or host.get('connection_state') != 'connected':
                pending.append(('san_heartbeat_stale', name))
            elif host.get('san_enabled') is not True:
                pending.append(('san_not_reported', name))
            elif not isinstance(reported[i], str) or not reported[i].strip():
                pending.append(('san_node_id_missing', name))
            elif host.get('hostname') != name:
                raise RegistrationError('san_assignment_changed', name)
            elif before is not None and beat < before[i]:
                pending.append(('san_heartbeat_stale', name))
            elif fresh and (first[i] is None or beat <= first[i]):
                first[i] = first[i] or beat
                pending.append(('san_heartbeat_stale', name))
        if not pending:
            iso_metrics.registration_observed(reported, samples, first if fresh and before else None)
            return samples
        time.sleep(2)
    raise RegistrationError(*pending[0])


def reboot_registered(api, cluster, ids, consoles, nodes, password, identities, initial):
    # Reboot inside the same QEMU process, retaining the private disk and LAN.
    console = consoles[0]
    with phase('registered_before', NAMES[0]):
        before = registered_heartbeat(api, cluster, ids, identities, fresh=False, before=initial)
    with phase('host_reboot', NAMES[0]):
        nodes[0].preview.step('Registrierten Host mit derselben Testdisk neu starten')
        command = 'cat /proc/sys/kernel/random/boot_id'
        old = shell(console, command)
        console.sendall(b'systemctl reboot\r')
        serial_login(console, password)
        new = shell(console, command)
        if old == new or not all(re.fullmatch(r'[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}', x)
                                 for x in (old, new)):
            raise RuntimeError('No new boot ID')
        shell(console, 'for i in {1..90}; do systemctl is-active --quiet vmm-san.service && exit 0; '
              'sleep 1; done; exit 1', timeout=100)
    check_appliance_san(consoles, nodes, previous=identities)
    with phase('registered_after', NAMES[0]):
        registered_heartbeat(api, cluster, ids, identities, before=before)


def volume_index(rows, *, local):
    if not isinstance(rows, list):
        raise ValueError('Missing CoreSAN volume list')
    result = {}
    prefix = 'volume_' if local else ''
    for row in rows:
        key, name, status = row[prefix+'id'], row[prefix+'name'], row['status']
        if (not isinstance(key, str) or str(uuid.UUID(key)) != key or not uuid.UUID(key).int
                or key in result or not isinstance(name, str) or not name.strip()
                or not isinstance(status, str) or not status.strip()):
            raise ValueError('Invalid CoreSAN inventory')
        result[key] = (name, status)
    return result


def compare_inventory(api, cluster, consoles, identities):
    with phase('san_inventory', 'controller'):
        if not isinstance(cluster, str) or not cluster.strip():
            raise ValueError('Missing registered cluster')
        volumes = volume_index(api('san/volumes?cluster_id='+quote(cluster, safe='')), local=False)
        iso_metrics.inventory_observed(len(volumes))
    for i, name in enumerate(NAMES[:2]):
        with phase('san_inventory', name):
            output = shell(consoles[i], "curl -q --noproxy '*' -fsS --max-time 5 "
                           r"-w '\nSTATUS=%{http_code}' http://127.0.0.1:7443/api/status", timeout=10)
            body, code = output.rsplit('STATUS=', 1)
            http_status(int(code))
            info = json.loads(body, object_pairs_hook=iso_metrics.unique_fields)
            if (int(code) != 200 or info['running'] is not True or info['hostname'] != name
                    or info['node_id'] != identities[i]
                    or volume_index(info['volumes'], local=True) != volumes):
                raise RuntimeError('Controller and server CoreSAN inventory differ')
            iso_metrics.inventory_observed(len(volumes))
    print('CoreSAN inventory matched' if volumes else 'CoreSAN inventory empty',
          'volumes', len(volumes), 'disk I/O untested', flush=True)


def check_guest_ovmf(console):
    # The installed verifier checks file types, sizes, layout and the receipt.
    # Compare both its result and independent file hashes to the lab profile.
    files = iso_metrics.OVMF['files']
    script = ('/opt/vmm/check-guest-ovmf && cd /opt/vmm/bios && sha256sum ' + ' '.join(files))
    try:
        text = shell(console, script, timeout=30).replace('\r\n', '\n')
        receipt, end = json.JSONDecoder(object_pairs_hook=iso_metrics.unique_fields).raw_decode(text)
        expected = ''.join(f"\n{data['sha256']}  {name}" for name, data in files.items())
        if receipt != iso_metrics.OVMF or text[end:] != expected:
            raise ValueError
    except (OSError, RuntimeError, ValueError):
        raise RuntimeError('Installed OVMF files or provenance mismatch') from None
    iso_metrics.firmware_observed()


def check_build_stamp(console, expected):
    value = shell(console, "grep '^BUILD_TIMESTAMP=' /etc/os-release", timeout=10)
    if value.strip() != f'BUILD_TIMESTAMP="{expected}"':
        raise RuntimeError('Installed build timestamp differs from ISO publication')
    iso_metrics.installed_stamp(expected)


def appliance(root, stack, args):
    with phase('iso_check'):
        iso = args.iso.resolve(strict=True)
        if not iso.is_file() or iso.suffix.lower() != '.iso':
            raise ValueError('Expected regular appliance ISO')
        # A private name also avoids QEMU option parsing of commas in user paths.
        iso_metrics.identify(iso)
        stamp = iso_metrics.check_publication(iso) if getattr(args, 'require_iso_sha256', False) else None
        (root / 'boot.iso').symlink_to(iso)
    diagnostic = args.diagnose_network or args.no_slirp
    reboot = getattr(args, 'reboot_host', False)
    disks = []
    passwords = []
    direct_boot = []
    for i, name in enumerate(NAMES):
        with phase('install', name):
            disk = root / f'{name}.qcow2'
            subprocess.run(['qemu-img', 'create', '-q', '-f', 'qcow2', disk, '16G'], check=True)
            disks.append(disk)
            serial = f'corevm-test{i+1}'
            role = 'Cluster' if i == 2 else 'Server'
            password = secrets.token_hex(24)
            request = root / f'{name}.json'
            with os.fdopen(os.open(request, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), 'w') as f:
                json.dump(dict(role=role, hostname=name,
                               disk_serial=serial, confirm_erase='/dev/vda',
                               root_password=password, address=IPS[i] + '/24'), f)
            with ExitStack() as install:
                install.callback(request.unlink)
                options = ['-no-reboot', '-boot', 'order=d', '-drive',
                           f'file={root}/boot.iso,media=cdrom,format=raw,readonly=on',
                           '-fw_cfg', f'name=opt/corevm/install,file={request}',
                           '-netdev', 'hubport,id=lan,hubid=0', *nic(i)]
                vm, _ = qemu['node'](install, disk, args.accel, 'Installation · ' + name,
                                     options, memory=4096, serial=serial)
                iso_metrics.bind_appliance_preview(vm.preview, role, serial)
                vm.preview.step(f'{role} · Installation auf temporäre VirtIO-Disk')
                if vm.proc.wait(timeout=1200):
                    raise RuntimeError(f'{name}: installer exited unsuccessfully')
                vm.preview.finish(True, f'{role} · Installer beendet, Bootprüfung folgt')
                print(name, 'installer exited', flush=True)

        if getattr(args, 'require_first_boot_marker', False):
            with phase('installer_marker', name):
                shared_storage.check_first_boot_marker(root, disk)
                iso_metrics.marker_observed()
        if diagnostic:
            passwords.append(password)
            with phase('extract_kernel', name):
                direct_boot.append(shared_storage.serial_boot(root, disk))

    network = ethernet(root, not args.no_slirp)
    shared = [None] * 3 if diagnostic else None
    print('Private LAN', list(zip(NAMES, IPS, MACS)), flush=True)
    print('SLIRP disabled' if args.no_slirp else
          'SLIRP 10.77.0.2, DNS .3, DHCP from .100, restricted Unix forwards via isolated probe hub', flush=True)
    nodes = [None] * 3
    check_link = None
    for i in (2, 0, 1):
        with phase('launch', NAMES[i]):
            options = network[i] + ['-boot', 'order=c']
            if i != 0 or not reboot:
                options.append('-no-reboot')
            if diagnostic:
                options.extend(direct_boot[i])
            vm, console = qemu['node'](stack, disks[i], args.accel, 'Appliance · ' + NAMES[i], options,
                                       memory=2048, serial=f'corevm-test{i+1}')
            iso_metrics.bind_appliance_preview(vm.preview, 'Cluster' if i == 2 else 'Server', f'corevm-test{i+1}')
            vm.preview.step('Installierter Kernel mit serieller Konsole' if diagnostic
                            else 'Festplattenstart ohne ISO')
            nodes[i] = vm
            if i == 2 and not args.no_slirp:
                check_link = stack.enter_context(probe_link.connect(root, IPS))
            if diagnostic:
                shared[i] = console
    if diagnostic:
        for i, console in enumerate(shared):
            with phase('serial_login', NAMES[i]):
                serial_login(console, passwords[i])
        identities = check_appliance_san(shared, nodes)
        if stamp:
            for i, name in enumerate(NAMES):
                with phase('installed_build', name):
                    check_build_stamp(shared[i], stamp)
        if getattr(args, 'check_guest_ovmf', False):
            for i, name in enumerate(NAMES):
                with phase('guest_ovmf', name):
                    nodes[i].preview.step('Bookworm · OVMF-Dateien und Herkunft prüfen')
                    check_guest_ovmf(shared[i])
        with phase('local_disk', 'node1'):
            shell(shared[0], 'set -C; : > /tmp/lab-local.raw && truncate -s 8M /tmp/lab-local.raw')
    if not args.no_slirp:
        with phase('services'):
            wait_for_services(root, nodes, check_link)
    if diagnostic:
        def run(index, command):
            return shell(shared[index], command, timeout=20)
        nodes[2].preview.step('Adressen, Routen, Nachbarn und API im Gast prüfen')
        with phase('guest_network'):
            network_check.diagnose(run, NAMES, IPS, MACS, wait=True, serial_only=args.no_slirp)

    def after_registration(api, cluster, ids, _config, initial):
        reboot_registered(api, cluster, ids, shared, nodes, passwords[0], identities, initial)
        if stamp:
            with phase('reboot_build', NAMES[0]):
                check_build_stamp(shared[0], stamp)
        if args.check_san_inventory:
            compare_inventory(api, cluster, shared, identities)

    nodes[2].preview.step('Registrierung, Heartbeats und Migrationsschutz prüfen')
    register(console=shared[2] if args.no_slirp else None,
             endpoint=None if args.no_slirp else root / 'api2',
             inventory=after_registration if reboot else None, san_ids=identities[:2] if diagnostic else None)
    passwords.clear()
    with phase('management'):
        check_managed(root, shared if args.no_slirp else None)
        if check_link:
            check_link()
    with phase('preview_finish'):
        for vm in nodes:
            vm.preview.finish(True, 'Cluster-Anbindung geprüft')


def ethernet(root, probe):
    # The controller's hub connects both hosts. API probes use private Unix
    # sockets only, with SLIRP forwarding disabled in the guest-to-host direction.
    network = [['-netdev', f'stream,id=lan,server=off,addr.type=unix,addr.path={root}/s{i}',
                *nic(i)] for i in range(2)]
    hub = ['-netdev', 'hubport,id=lan,hubid=0', *nic(2)]
    for i in range(2):
        hub.extend(['-netdev', f'stream,id=n{i},server=on,addr.type=unix,addr.path={root}/s{i}',
                    '-netdev', f'hubport,id=p{i},hubid=0,netdev=n{i}'])
    if probe:
        rules = ''.join(f',hostfwd=unix:{root}/api{i}-{ip}:{9443 if i == 2 else 8443}'
                        for i, ip in enumerate(IPS))
        # A shared hub floods unicast frames to SLIRP. Separate it and
        # forward only ARP and TCP for the probe address via probe_link.
        for index, name in enumerate(('guest-link', 'probe-link')):
            hub.extend(['-netdev', f'stream,id=link{index},server=on,addr.type=unix,addr.path={root}/{name}',
                        '-netdev', f'hubport,id=port{index},hubid={index},netdev=link{index}'])
        hub.extend(['-netdev', 'user,id=api,net=10.77.0.0/24,host=10.77.0.2,dns=10.77.0.3,'
                    'dhcpstart=10.77.0.100,restrict=on,ipv6=off' + rules,
                    '-netdev', 'hubport,id=probe,hubid=1,netdev=api'])
    return [*network, hub]


def request_unix(endpoint, request, timeout=100):
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(timeout)
        sock.connect(str(endpoint))
        sock.sendall(request.encode())
        with http.client.HTTPResponse(sock) as response:
            response.begin()
            return response.status, json.load(response)


def check_managed(root, consoles=None):
    for i, ip in enumerate(IPS[:2]):
        with phase('managed_identity', NAMES[i]):
            if consoles is None:
                status, info = request_unix(root / f'api{i}', 'GET /api/system/info HTTP/1.0\r\n\r\n', 5)
            else:
                # Local guest reads over the existing serial consoles. No probe
                # port on the hub and no management traffic between guests.
                out = shell(consoles[i], "curl -q --noproxy '*' -fsS --max-time 5 "
                            f"-w '\\nSTATUS=%{{http_code}}' http://{ip}:8443/api/system/info")
                info, _ = json.JSONDecoder().raw_decode(out[out.index('{'):])
                status = int(out.rsplit('STATUS=', 1)[-1])
            identity = (info.get('hostname'), info.get('mode'), info.get('cluster_url'))
            http_status(status)
            if status != 200 or identity != (NAMES[i], 'managed', f'http://{IPS[2]}:9443'):
                raise RuntimeError('Unexpected management endpoint', ip)
            print('Managed identity', ip, status, identity, flush=True)


def wait_for_services(root, nodes, check_link=None):
    waiting = set(range(3))
    last_status = {}
    deadline = time.monotonic() + 240
    while waiting and time.monotonic() < deadline:
        if check_link:
            check_link()
        for i, vm in enumerate(nodes):
            if vm.proc.poll() is not None:
                with phase('api_ready', NAMES[i]):
                    raise RuntimeError('Appliance stopped during startup')
        for i in list(waiting):
            try:
                status, info = request_unix(root / f'api{i}',
                                         'GET /api/system/info HTTP/1.0\r\n\r\n', 2)
            except (OSError, http.client.HTTPException, ValueError):
                continue
            last_status[i] = status
            if status == 200:
                with phase('api_ready', NAMES[i]):
                    http_status(status)
                    if (info.get('mode') != ('cluster' if i == 2 else 'standalone')
                            or (i != 2 and info.get('hostname') != NAMES[i])):
                        raise RuntimeError('Wrong API endpoint', IPS[i])
                    print('Unix probe', IPS[i], status, NAMES[i], info['mode'], flush=True)
                if i != 2:
                    with phase('server_login', NAMES[i]):
                        body = json.dumps(dict(username='admin', password='admin'))
                        code, login = request_unix(root / f'api{i}',
                            'POST /api/auth/login HTTP/1.0\r\nContent-Type: application/json\r\n'
                            f'Content-Length: {len(body)}\r\n\r\n{body}', 15)
                        http_status(code)
                        print('Unix login probe', IPS[i], code, flush=True)
                        if code != 200 or not login.get('access_token'):
                            raise RuntimeError('Unix login failed', IPS[i], code)
                nodes[i].preview.step('HTTP-API erreichbar')
                waiting.remove(i)
        if waiting:
            time.sleep(1)
    if waiting:
        with phase('api_ready', NAMES[min(waiting)]):
            http_status(last_status.get(min(waiting)))
            raise TimeoutError([NAMES[i] for i in waiting])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--accel', choices=['kvm', 'tcg'], default='kvm')
    parser.add_argument('--image', type=Path, default=Path('dist/debian-12-nocloud-amd64.qcow2'))
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument('--iso', type=Path)
    group.add_argument('--bin-dir', type=Path)
    group.add_argument('--coresan', type=Path, metavar='VMM_SAN',
                       help='Two Debian overlays, native CoreSAN binary, UDS and peer replication only')
    parser.add_argument('--coresan-agent', type=Path, metavar='AGENT_TESTS',
                        help='Only with --coresan --restart-target: verify the current receipt on node2')
    parser.add_argument('--coresan-pair', action='store_true',
                        help='Use the Linux agent for two sparse slots on both isolated nodes')
    parser.add_argument('--coresan-volumes', nargs=2, action='append', metavar=('A', 'B'),
                        help='Use separate, preselected volume UUIDs for Disk(0) and Disk(2)')
    scenario = parser.add_mutually_exclusive_group()
    scenario.add_argument('--generations', action='store_true',
                          help='CoreSAN: verify three different write sizes on a single open disk')
    scenario.add_argument('--interrupt-before-put', action='store_true',
                          help='CoreSAN: isolate before the first WRITE and verify deferred replication')
    scenario.add_argument('--restart-target', action='store_true',
                          help='CoreSAN: restart the target service after verification and recheck the receipt')
    scenario.add_argument('--interrupt-link', action='store_true',
                        help='CoreSAN: briefly disconnect the private link after both UDS sessions close')
    parser.add_argument('--require-iso-sha256', action='store_true',
                        help='Require matching builder .iso.sha256 with UTC timestamp before installation')
    parser.add_argument('--check-guest-ovmf', action='store_true',
                        help='Future serial ISO only: read installed OVMF templates, implies --require-iso-sha256')
    parser.add_argument('--check-san-inventory', action='store_true',
                        help='Read and compare cluster-scoped CoreSAN volume lists after host reboot')
    parser.add_argument('--require-first-boot-marker', action='store_true',
                        help='Future ISO only: require sole installer marker and its removal across both boots')
    parser.add_argument('--reboot-host', action='store_true',
                        help='ISO serial mode: reboot registered node1 once on its original disposable disk')
    parser.add_argument('--diagnose-network', action='store_true',
                        help='ISO: serial installed-kernel boot, guest networking and read-only CoreSAN readiness')
    parser.add_argument('--no-slirp', action='store_true',
                        help='ISO: enable network diagnostics and use only guest-to-guest networking')
    parser.add_argument('--metrics', type=Path, help='ISO or CoreSAN: new private JSONL file')
    args = parser.parse_args()
    if args.check_guest_ovmf:
        if not (args.iso and (args.diagnose_network or args.no_slirp)):
            parser.error('--check-guest-ovmf requires a serial ISO run')
        args.require_iso_sha256 = True
    if args.require_iso_sha256 and not args.iso:
        parser.error('--require-iso-sha256 requires --iso')
    if args.check_san_inventory and not args.reboot_host:
        parser.error('--check-san-inventory requires --reboot-host')
    if args.require_first_boot_marker and not args.reboot_host:
        parser.error('--require-first-boot-marker requires --reboot-host')
    if args.reboot_host and not (args.iso and (args.diagnose_network or args.no_slirp)):
        parser.error('--reboot-host requires --iso with --diagnose-network or --no-slirp')
    if (args.generations or args.interrupt_link or args.interrupt_before_put or args.restart_target) and not args.coresan:
        parser.error('CoreSAN scenarios require --coresan')
    if args.coresan_agent and not (args.coresan and args.restart_target):
        parser.error('--coresan-agent requires --coresan and --restart-target')
    if args.coresan_pair and not args.coresan_agent:
        parser.error('--coresan-pair requires --coresan-agent')
    if args.coresan_volumes is not None:
        if not args.coresan_pair or len(args.coresan_volumes) != 1:
            parser.error('--coresan-volumes requires --coresan-pair and exactly one ordered pair')
        from coresan_volumes import VolumePair
        args.coresan_volumes = args.coresan_volumes[0]
        try:
            args.volume_pair = VolumePair(args.coresan_volumes)
        except RuntimeError as exc:
            parser.error(str(exc))
    if args.metrics and not (args.iso or args.coresan):
        parser.error('--metrics requires --iso or --coresan')
    if not args.iso and (args.diagnose_network or args.no_slirp):
        parser.error('--diagnose-network and --no-slirp require --iso')
    if args.iso or args.coresan:
        with iso_metrics.measurements(args), ExitStack() as resources:
            with phase('lock'):
                resources.enter_context(qemu['cluster_lock']())
            with phase('setup'):
                if (args.diagnose_network or args.no_slirp) and not shutil.which('debugfs'):
                    raise RuntimeError('ISO diagnostics require debugfs for serial boot')
                root = Path(resources.enter_context(tempfile.TemporaryDirectory(dir='/tmp')))
            with iso_metrics.GuestStack() as stack:
                if args.coresan:
                    import coresan
                    coresan.run(root, stack, args, qemu, shell)
                else:
                    appliance(root, stack, args)
    else:
        with qemu['cluster_lock'](), tempfile.TemporaryDirectory(dir='/tmp') as tmp, ExitStack() as stack:
            debian(Path(tmp), stack, args)


def cli():
    try:
        main()
    except RegistrationError as exc:
        raise SystemExit(f'{exc.label()}. Check the phase log.') from None
    except FileExistsError:
        raise SystemExit('Output already exists. Choose a new metrics file.') from None
    except Exception as exc:
        # Never render an untrusted guest response or a serial command traceback.
        raise SystemExit(f'QEMU lab failed ({iso_metrics.error_kind(exc)}). Check the phase log.') from None


if __name__ == '__main__':
    cli()
