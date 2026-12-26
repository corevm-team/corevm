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
import select
import subprocess
import tarfile
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from contextlib import ExitStack
from pathlib import Path

HERE = Path(__file__).resolve().parent
qemu = runpy.run_path(str(HERE.parents[1] / 'tools/qemu-debian-migration.py'))
NAMES = ['node1', 'node2', 'controller']
IPS = ['10.77.0.11', '10.77.0.12', '10.77.0.13']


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


def register(console=None, endpoint=None):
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
            out = shell(console, "exec 3<>/dev/tcp/10.77.0.13/9443 || exit 1; "
                        f"printf '%b' {shlex.quote(request)} >&3; cat <&3", 180)
            match = re.search(r'HTTP/1\.[01] (\d{3}) .*?\n\n(.*)', out.replace('\r', ''), re.S)
            if not match:
                raise RuntimeError(f'{path}: invalid HTTP response')
            status = int(match[1])
            response = json.JSONDecoder().raw_decode(match[2].lstrip())[0]
        if status != expected:
            raise RuntimeError(path, status, response.get('error', '') if isinstance(response, dict) else '')
        return response

    token = api('auth/login', dict(username='admin', password='admin'))['access_token']
    cluster = api('clusters', dict(name='lab'))['id']
    ids = []
    for ip in IPS[:2]:
        host = api('hosts', dict(address=f'http://{ip}:8443', cluster_id=cluster,
                   admin_username='admin', admin_password='admin'))
        ids.append(host['id'])
        print('Registered', ip, host['id'], flush=True)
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
    vm = api('vms', dict(name=config['name'], cluster_id=cluster, host_id=ids[0], config=config))
    path = 'vms/' + vm['id']
    error = api(path + '/migrate', dict(target_host_id=ids[1]), expected=409)['error']
    if 'shared storage' not in error or api(path)['vm']['host_id'] != ids[0]:
        raise RuntimeError('Unexpected migration decision', error)
    print('Migration rejected, source assignment preserved:', error, flush=True)


def nic(index):
    return ['-device', f'virtio-net-pci,netdev=lan,mac=52:54:00:77:00:{11+index}']


def appliance(root, stack, args):
    iso = args.iso.resolve(strict=True)
    if not iso.is_file() or iso.suffix.lower() != '.iso':
        raise ValueError('Expected regular appliance ISO')
    # A private name also avoids QEMU option parsing of commas in user paths.
    (root / 'boot.iso').symlink_to(iso)
    disks = []
    for i, name in enumerate(NAMES):
        disk = root / f'{name}.qcow2'
        subprocess.run(['qemu-img', 'create', '-q', '-f', 'qcow2', disk, '16G'], check=True)
        disks.append(disk)
        serial = f'corevm-test{i+1}'
        request = root / f'{name}.json'
        with os.fdopen(os.open(request, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), 'w') as f:
            json.dump(dict(role='Cluster' if i == 2 else 'Server', hostname=name,
                           disk_serial=serial, confirm_erase='/dev/vda',
                           root_password=secrets.token_hex(24), address=IPS[i] + '/24'), f)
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

    network = ethernet(root, True)
    nodes = [None] * 3
    for i in (2, 0, 1):
        options = network[i] + ['-boot', 'order=c', '-no-reboot']
        vm, _ = qemu['node'](stack, disks[i], args.accel, 'Appliance · ' + NAMES[i], options,
                             memory=2048, serial=f'corevm-test{i+1}')
        vm.preview.step('Festplattenstart ohne ISO')
        nodes[i] = vm
    wait_for_services(root, nodes)
    nodes[2].preview.step('Registrierung, Heartbeats und Migrationsschutz prüfen')
    register(endpoint=root / 'api2')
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
        hub.extend(['-netdev', 'user,id=api,net=10.77.0.0/24,restrict=on,ipv6=off' + rules,
                    '-netdev', 'hubport,id=probe,hubid=0,netdev=api'])
    return [*network, hub]


def request_unix(endpoint, request, timeout=100):
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(timeout)
        sock.connect(str(endpoint))
        sock.sendall(request.encode())
        with http.client.HTTPResponse(sock) as response:
            response.begin()
            return response.status, json.load(response)


def wait_for_services(root, nodes):
    waiting = set(range(3))
    deadline = time.monotonic() + 240
    while waiting and time.monotonic() < deadline:
        if any(vm.proc.poll() is not None for vm in nodes):
            raise RuntimeError('Appliance stopped during startup')
        for i in list(waiting):
            try:
                status, _ = request_unix(root / f'api{i}',
                                         'GET /api/system/info HTTP/1.0\r\n\r\n', 2)
            except (OSError, http.client.HTTPException, ValueError):
                continue
            if status in (200, 401, 403):
                nodes[i].preview.step('HTTP-API erreichbar')
                waiting.remove(i)
        if waiting:
            time.sleep(1)
    if waiting:
        raise TimeoutError([NAMES[i] for i in waiting])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--accel', choices=['kvm', 'tcg'], default='kvm')
    parser.add_argument('--image', type=Path, default=Path('dist/debian-12-nocloud-amd64.qcow2'))
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument('--iso', type=Path)
    group.add_argument('--bin-dir', type=Path)
    args = parser.parse_args()
    with qemu['cluster_lock'](), tempfile.TemporaryDirectory(dir='/tmp') as tmp, ExitStack() as stack:
        if args.iso:
            appliance(Path(tmp), stack, args)
        else:
            debian(Path(tmp), stack, args)


if __name__ == '__main__':
    main()
