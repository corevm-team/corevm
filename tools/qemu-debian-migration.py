"""Single-host QEMU baseline and isolated VM helpers for tests/qemu."""
import argparse
import fcntl
import json
import os
import re
import select
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import tty
from contextlib import ExitStack, contextmanager
from pathlib import Path


sys.path.insert(0, str(Path(__file__).resolve().parent / 'test-live'))
from preview import VMPreview, ROOT


LOCK = Path(__file__).resolve().parents[1] / 'dist/qemu-lab/cluster.lock'


@contextmanager
def cluster_lock():
    """Never unlink this inode, including on failure or interruption."""
    LOCK.parent.mkdir(parents=True, exist_ok=True)
    with LOCK.open('a') as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise SystemExit(f'CoreVM-QEMU-Labor belegt ({LOCK}). '
                             'Kein Start. Mehrknotenlauf mit Allgemein abstimmen.') from None

        def interrupt(signum, frame):
            raise SystemExit(128 + signum)

        old = {sig: signal.signal(sig, interrupt) for sig in (signal.SIGTERM, signal.SIGHUP)}
        try:
            yield
        finally:
            for sig, handler in old.items():
                signal.signal(sig, handler)


def preview_channel(stack, preview):
    # Some CI environments permit pipes but no local socket operations.
    with socket.socket(socket.AF_UNIX) as probe:
        try:
            probe.bind(str(preview.sock.with_name('probe')))
            return
        except PermissionError:
            pass
    base = preview.sock.with_name('frames')
    for ext in ('.in', '.out'):
        os.mkfifo(str(base) + ext)
    preview.args = ['-qmp', f'pipe:{base}']
    reader = stack.enter_context(open(str(base) + '.out', 'r+b', buffering=0))
    writer = stack.enter_context(open(str(base) + '.in', 'r+b', buffering=0))
    done = threading.Event()

    def capture():
        frame = ROOT / (preview.key + '.frame')
        try:
            while not done.is_set():
                if select.select([reader], [], [], .2)[0]:
                    msg = json.loads(reader.readline())
                    if 'QMP' in msg:
                        writer.write(b'{"execute":"qmp_capabilities"}\n')
                        continue
                    if 'event' in msg:
                        continue
                    if frame.exists():
                        frame.replace(frame.with_suffix('.png'))
                        preview.publish()
                    if done.wait(.55):
                        break
                    writer.write(json.dumps(dict(execute='screendump', arguments=dict(
                        filename=str(frame), format='png'))).encode() + b'\n')
        finally:
            frame.unlink(missing_ok=True)

    worker = threading.Thread(target=capture, daemon=True)
    worker.start()
    stack.callback(worker.join, 2)
    stack.callback(done.set)


def command(stream, name, **args):
    stream.write(json.dumps(dict(execute=name, arguments=args)).encode() + b'\n')
    stream.flush()
    while True:
        response = json.loads(stream.readline())
        if "error" in response:
            raise RuntimeError(response)
        if "return" in response:
            return response["return"]


def expect(sock, pattern, timeout=300):
    data = b''
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        sock.timeout = max(.1, deadline - time.monotonic())
        try:
            part = sock.recv(4096)
        except TimeoutError:
            break
        if not part:
            break
        data = data[-65536:] + part
        match = re.search(pattern, data)
        if match:
            return match
    raise RuntimeError(pattern, data[-1024:])


def login(console):
    expect(console, b'login:')
    console.sendall(b'root\r')
    expect(console, b'# ')


def boot_id(sock):
    sock.sendall(b'echo CHECK-$(cat /proc/sys/kernel/random/boot_id)-$marker\r')
    return expect(sock, rb'CHECK-([0-9a-f-]{36})-alive').group(1)


def stop(proc):
    proc.terminate()
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def overlay(image, disk, image_format='qcow2'):
    image = image.resolve(strict=True)
    if not image.is_file():
        raise ValueError('Expected regular image file')
    subprocess.run(['qemu-img', 'create', '-q', '-f', 'qcow2', '-F', image_format,
                    '-b', str(image), str(disk)], check=True)


class Console:
    def __init__(self, fd, proc):
        self.fd = fd
        self.proc = proc

    def sendall(self, data):
        os.write(self.fd, data)

    def recv(self, size):
        deadline = time.monotonic() + self.timeout
        while self.proc.poll() is None:
            wait = deadline - time.monotonic()
            if wait <= 0:
                raise TimeoutError
            if select.select([self.fd], [], [], min(wait, .5))[0]:
                return os.read(self.fd, size)
        return b''


class Monitor:
    def __init__(self, proc):
        self.write = proc.stdin.write
        self.flush = proc.stdin.flush
        self.output = proc.stdout

    def readline(self):
        if not select.select([self.output], [], [], 90)[0]:
            raise TimeoutError('QMP')
        line = self.output.readline()
        if not line:
            raise RuntimeError('QEMU stopped')
        return line


def node(stack, disk, accel, name, args=(), memory=768, serial='corevm-test1', sata=False):
    preview = stack.enter_context(VMPreview(name))
    master, slave = os.openpty()
    stack.callback(os.close, master)
    stack.callback(os.close, slave)
    tty.setraw(slave)
    controller = 'ide-hd,bus=ide.0' if sata else 'virtio-blk-pci'
    options = ['qemu-system-x86_64', '-accel', accel,
               '-cpu', 'host' if accel == 'kvm' else 'Nehalem', '-m', str(memory),
               '-display', 'none', '-nic', 'none',
               '-drive', f'if=none,id=os,format=qcow2,file={disk},cache=none',
               '-device', f'{controller},drive=os,serial={serial}',
               '-qmp', 'stdio', '-serial', os.ttyname(slave)]
    preview_channel(stack, preview)
    options.extend(preview.args)
    proc = subprocess.Popen([*options, *args], bufsize=0,
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    stack.callback(proc.stdout.close)
    stack.callback(proc.stdin.close)
    stack.callback(stop, proc)
    stream = Monitor(proc)
    if 'QMP' not in json.loads(stream.readline()):
        raise RuntimeError('No QMP greeting')
    command(stream, 'qmp_capabilities')
    stream.proc = proc
    stream.preview = preview
    return stream, Console(master, proc)


def run(image, accel):
    with cluster_lock(), tempfile.TemporaryDirectory(dir='/tmp') as tmp:
        disk = Path(tmp) / 'disk.qcow2'
        overlay(image, disk)
        uri = f'file:{tmp}/migration'
        # This is a QEMU-only test. Never overlap the two VM processes.
        with ExitStack() as stack:
            source, console = node(stack, disk, accel, 'Debian · Quelle', ['-no-reboot'])
            source.preview.step('Debian bootet')
            login(console)
            console.sendall(b'marker=alive\r')
            before = boot_id(console)
            source.preview.step('QEMU-Zustand speichern')
            command(source, 'migrate', uri=uri)
            for _ in range(600):
                status = command(source, 'query-migrate')
                if status['status'] == 'completed':
                    break
                if status['status'] in ('failed', 'cancelled'):
                    raise RuntimeError(status)
                time.sleep(.1)
            else:
                raise TimeoutError(status)
            if command(source, 'query-status')['status'] != 'postmigrate':
                raise RuntimeError('Source still active')
            source.preview.finish(True, 'Quellzustand gespeichert')

        with ExitStack() as stack:
            target, resumed = node(stack, disk, accel, 'Debian · Ziel',
                                   ['-no-reboot', '-incoming', 'defer'])
            target.preview.step('Wiederaufnahme prüfen')
            command(target, 'migrate-incoming', uri=uri)
            for _ in range(600):
                if command(target, 'query-status')['running']:
                    break
                time.sleep(.1)
            else:
                raise TimeoutError('Target did not resume')
            resumed.sendall(b'\r\r')
            expect(resumed, b'# ', 30)
            if boot_id(resumed) != before:
                raise RuntimeError('Unexpected migration state')
            target.preview.finish(True, 'QEMU-Migration erfolgreich')
            print('QEMU only: Debian resumed with shell state and boot ID', before.decode(),
                  'QMP downtime (ms)', status.get('downtime'))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('image', type=Path)
    parser.add_argument('--accel', choices=['kvm', 'tcg'], default='kvm')
    args = parser.parse_args()
    run(args.image, args.accel)
