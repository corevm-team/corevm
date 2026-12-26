"""Private CoreVM lab. Run from the repository root."""
import argparse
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
from iso_metrics import phase, http_status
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


def shell(console, script, timeout=120):
    console.sendall(f'( {script} ); echo LAB-END-$?\r'.encode())
    result = qemu['expect'](console, rb'(?s)(.*?)LAB-END-(\d+)', timeout)
    output = result[1].decode(errors='replace').strip()
    if int(result[2]):
        raise RuntimeError(output[-1200:])
    return output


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


def register(console=None, endpoint=None, inventory=None):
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
    with phase('heartbeats'):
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
        inventory(api, cluster, ids, config)


def nic(index):
    return ['-device', f'virtio-net-pci,netdev=lan,mac={MACS[index]}']


def appliance(root, stack, args):
    with phase('iso_check'):
        iso = args.iso.resolve(strict=True)
        if not iso.is_file() or iso.suffix.lower() != '.iso':
            raise ValueError('Expected regular appliance ISO')
        # A private name also avoids QEMU option parsing of commas in user paths.
        iso_metrics.identify(iso)
        (root / 'boot.iso').symlink_to(iso)
    diagnostic = args.diagnose_network or args.no_slirp
    disks = []
    passwords = []
    direct_boot = []
    for i, name in enumerate(NAMES):
        with phase('install', name):
            disk = root / f'{name}.qcow2'
            subprocess.run(['qemu-img', 'create', '-q', '-f', 'qcow2', disk, '16G'], check=True)
            disks.append(disk)
            serial = f'corevm-test{i+1}'
            password = secrets.token_hex(24)
            request = root / f'{name}.json'
            with os.fdopen(os.open(request, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), 'w') as f:
                json.dump(dict(role='Cluster' if i == 2 else 'Server', hostname=name,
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
                vm.preview.step('Installation auf temporäre VirtIO-Disk')
                if vm.proc.wait(timeout=1200):
                    raise RuntimeError(f'{name}: installer exited unsuccessfully')
                vm.preview.step('Ausgeschaltet, Prüfung folgt beim Festplattenstart')
                print(name, 'installer exited', flush=True)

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
            options = network[i] + ['-boot', 'order=c', '-no-reboot']
            if diagnostic:
                options.extend(direct_boot[i])
            vm, console = qemu['node'](stack, disks[i], args.accel, 'Appliance · ' + NAMES[i], options,
                                       memory=2048, serial=f'corevm-test{i+1}')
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
                try:
                    qemu['expect'](console, b'login:', 180)
                    console.sendall(b'root\r')
                    qemu['expect'](console, b'Password:', 15)
                    console.sendall(passwords[i].encode() + b'\r')
                    qemu['expect'](console, b'# ', 30)
                    console.sendall(b"stty -echo; PS1=''; echo SHELL-$$\r")
                    qemu['expect'](console, rb'SHELL-\d+', 10)
                except (OSError, RuntimeError):
                    raise RuntimeError(f'{NAMES[i]}: private serial login failed') from None
        passwords.clear()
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
    nodes[2].preview.step('Registrierung, Heartbeats und Migrationsschutz prüfen')
    register(console=shared[2] if args.no_slirp else None,
             endpoint=None if args.no_slirp else root / 'api2')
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
    scenario = parser.add_mutually_exclusive_group()
    scenario.add_argument('--interrupt-before-put', action='store_true',
                          help='CoreSAN: isolate before the first WRITE and verify deferred replication')
    scenario.add_argument('--restart-target', action='store_true',
                          help='CoreSAN: restart the target service after verification and recheck the receipt')
    scenario.add_argument('--interrupt-link', action='store_true',
                        help='CoreSAN: briefly disconnect the private link after both UDS sessions close')
    parser.add_argument('--diagnose-network', action='store_true',
                        help='ISO: verify actual addresses, routes, ARP and inter-guest HTTP over serial')
    parser.add_argument('--no-slirp', action='store_true',
                        help='ISO: enable network diagnostics and use only guest-to-guest networking')
    parser.add_argument('--metrics', type=Path, help='ISO or CoreSAN: new private JSONL file')
    args = parser.parse_args()
    if (args.interrupt_link or args.interrupt_before_put or args.restart_target) and not args.coresan:
        parser.error('CoreSAN scenarios require --coresan')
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
    except FileExistsError:
        raise SystemExit('Output already exists. Choose a new metrics file.') from None
    except Exception as exc:
        # Never render an untrusted guest response or a serial command traceback.
        raise SystemExit(f'QEMU lab failed ({iso_metrics.error_kind(exc)}). Check the phase log.') from None


if __name__ == '__main__':
    cli()
