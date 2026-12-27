"""One parked native KVM fixture and a real private CoreSAN service, for Allgemein."""
import argparse
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import secrets
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time

TEST = 'backend::kvm::register_state::tests::kvm_paused_coresan_barrier'
FILE = b'barrier.raw'
SIZE = 8192
NS = ('net', 'mnt', 'pid')


def require(ok, label):
    if not ok:
        raise RuntimeError(label)


def isolation_command(san, binary):
    # No host root, home, /etc, /run, /sys, physical disk or FUSE device.
    # Only the prebuilt test, daemon, script and system runtimes are readable.
    return ['/usr/bin/bwrap', '--unshare-all', '--die-with-parent', '--clearenv',
            '--setenv', 'PATH', '/usr/bin', '--setenv', 'HOME', '/tmp',
            '--ro-bind', '/usr', '/usr', '--symlink', 'usr/lib', '/lib',
            '--symlink', 'usr/lib64', '/lib64', '--symlink', 'usr/bin', '/bin',
            '--proc', '/proc', '--dev', '/dev', '--dev-bind', '/dev/kvm', '/dev/kvm',
            '--tmpfs', '/tmp', '--chdir', '/tmp',
            '--ro-bind', str(san), '/vmm-san', '--ro-bind', str(binary), '/test',
            '--ro-bind', str(Path(__file__).resolve()), '/barrier.py',
            '/usr/bin/python3', '-IB', '/barrier.py',
            *(os.readlink('/proc/self/ns/'+key) for key in NS)]


def check_isolation(parent):
    require(len(parent) == len(NS) and all(os.readlink('/proc/self/ns/'+k) != value
            for k, value in zip(NS, parent)), 'missing private namespace')
    require(socket.if_nameindex() == [(1, 'lo')], 'unexpected network interface')
    require(not any(os.path.lexists(p) for p in ('/run/vmm-san', '/vmm', '/sys', '/dev/fuse')),
            'host storage visible')
    require(not any(Path('/tmp').iterdir()), 'temporary tree not empty')


def api(secret, path, body=None, expected=200):
    connection = http.client.HTTPConnection('127.0.0.1', 17443, timeout=3)
    try:
        connection.request('GET' if body is None else 'POST', '/api/'+path,
                           None if body is None else json.dumps(body),
                           {'X-CoreSAN-Secret': secret, 'Content-Type': 'application/json'})
        response = connection.getresponse()
        require(response.status == expected, 'CoreSAN API rejected fixture')
        raw = response.read()
        return json.loads(raw) if raw else {}
    finally:
        connection.close()


def provision(secret, volume, root, daemon):
    for _ in range(100):
        require(daemon.poll() is None, 'CoreSAN startup failed')
        try:
            status = api(secret, 'status')
            break
        except ConnectionRefusedError:
            time.sleep(.1)
    else:
        raise TimeoutError('CoreSAN unavailable')
    require(status['running'] is True and status['volumes'] == [] and status['peer_count'] == 0
            and status['claimed_disks'] == 0 and status['quorum_status'] == 'solo', 'not a fresh CoreSAN')
    reply = api(secret, 'volumes/sync', dict(id=volume, name=volume, ftt=0,
                                             chunk_size_bytes=4096, local_raid='stripe'))
    require(reply['synced'] is True and reply['already_exists'] is False, 'volume not fresh')
    path = str(root/'chunks')
    backend = api(secret, f'volumes/{volume}/backends', {'path': path}, 201)
    require(backend['path'] == path and backend['node_id'] == status['node_id']
            and backend['status'] == 'online', 'wrong backend')
    api(secret, 'file-meta/sync', dict(volume_id=volume, rel_path=FILE.decode(), version=0,
                                      size_bytes=0, chunk_count=0, chunk_size_bytes=4096))
    sock = root/'sock'/(volume+'.sock')
    for _ in range(50):
        if sock.is_socket() and not sock.is_symlink():
            return sock
        time.sleep(.1)
    raise TimeoutError('volume UDS missing')


def initialize(sock, pid, volume):
    # Only the empty metadata row is created over HTTP. Allocate and verify
    # both chunks through the service's real disk protocol, then release it.
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
        conn.settimeout(5)
        conn.connect(str(sock))
        peer = conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
        require(struct.unpack('3i', peer)[0] == pid, 'wrong UDS owner')
        with conn.makefile('rb') as stream:
            def request(cmd, data=b'', size=0, reply=0):
                conn.sendall(struct.pack('<IIQQII', 0x53414E31, cmd, fid, 0, len(data) or size, 0) + data)
                require(stream.read(16) == struct.pack('<IIII', 0x53414E52, 0, reply, 0), 'UDS reply')
                result = stream.read(reply)
                require(len(result) == reply, 'short UDS reply')
                return result

            fid = 0
            fid, = struct.unpack('<Q', request(0, FILE, reply=8))
            digest = hashlib.sha256(volume.encode()+b'/'+FILE).digest()
            require(fid == (int.from_bytes(digest[:8], 'little') & ((1 << 63)-1)), 'file identity')
            require(request(5, reply=8) == bytes(8), 'disk not empty')
            request(2, bytes(SIZE))
            request(3)
            require(request(5, reply=8) == struct.pack('<Q', SIZE), 'wrong disk size')
            require(request(1, size=SIZE, reply=SIZE) == bytes(SIZE), 'disk not zeroed')
            request(4)


def check_result(output):
    require(output.count('test result:') == 1 and output.splitlines().count('test '+TEST+' ... ok') == 1 and
            re.search(r'^test result: ok\. 1 passed; 0 failed; 0 ignored;', output, re.M),
            'expected one successful KVM barrier test')


def worker(parent):
    check_isolation(parent)
    with tempfile.TemporaryDirectory(prefix='hv-', dir='/tmp') as tmp:
        root = Path(tmp)
        for directory in ('sock', 'data', 'chunks', 'mounts'):
            (root/directory).mkdir()
        volume = 'hv-barrier-'+secrets.token_hex(12)
        secret = secrets.token_hex(32)
        env = dict(os.environ, VMM_SAN_SOCK_DIR=str(root/'sock'), COREVM_HV_LAB_VOLUME=volume,
                   TOKIO_WORKER_THREADS='2')
        config = root/'san.toml'
        config.write_text(f'[server]\nbind="127.0.0.1"\nport=17443\n[data]\ndata_dir="{root}/data"\n'
                          f'fuse_root="{root}/mounts"\n[peer]\nport=17444\nsecret="{secret}"\n'
                          '[benchmark]\nenabled=false\n[dedup]\nenabled=false\n')
        daemon = subprocess.Popen(['/vmm-san', '--config', config], env=env, cwd=root,
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            sock = provision(secret, volume, root, daemon)
            initialize(sock, daemon.pid, volume)
            require(daemon.poll() is None, 'CoreSAN stopped before test')
            test = subprocess.run(['/test', '--ignored', '--exact', TEST, '--test-threads=1', '--color=never'],
                                  env=env, cwd=root, capture_output=True, timeout=60, text=True, check=True)
            check_result(test.stdout)
            require(daemon.poll() is None, 'CoreSAN stopped during test')
        finally:
            if daemon.poll() is None:
                daemon.send_signal(signal.SIGINT)
            try:
                code = daemon.wait(timeout=10)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()
                raise
            require(code == 0, 'CoreSAN did not exit cleanly')
    print('BARRIER_OK', flush=True)


def run(san, binary):
    import single
    with single.reservation('Allgemein', single.qemu['LOCK']):
        single.accelerator('kvm')
        for path in (Path('/usr/bin/bwrap'), san, binary):
            require(path.is_file() and not path.is_symlink() and os.access(path, os.X_OK),
                    'missing executable or isolation')
        with single.qemu['VMPreview']('Allgemein · KVM/CoreSAN-Schranke') as preview:
            preview.step('Native KVM-Prüfung · zwei geparkte vCPUs, keine Bildausgabe')
            proc = subprocess.Popen(isolation_command(san.resolve(), binary.resolve()),
                                    stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                    stderr=subprocess.DEVNULL, start_new_session=True)
            try:
                out, _ = proc.communicate(timeout=110)
                if proc.returncode and out.startswith(b'BARRIER_FAILED '):
                    raise RuntimeError(out.decode('ascii').strip())
                require(proc.returncode == 0 and out == b'BARRIER_OK\n', 'isolation or test failed')
            finally:
                if proc.poll() is None:
                    # A unique session contains only this bwrap process and its workers.
                    try:
                        os.killpg(proc.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    proc.wait()
            preview.finish(True, 'CoreSAN · KVM-Schranke und CLOSE bestätigt')
    print('KVM CoreSAN barrier passed, 1 test, 8192 bytes. No migration or HA evidence.')


if __name__ == '__main__':
    if __file__ == '/barrier.py':
        try:
            worker(sys.argv[1:])
        except Exception as exc:
            # Only fixed labels may leave the namespace, never test or daemon output.
            code = 'timeout' if isinstance(exc, subprocess.TimeoutExpired) else 'worker'
            if isinstance(exc, subprocess.CalledProcessError):
                code = 'native'
            if isinstance(exc, RuntimeError) and str(exc) in (
                    'missing private namespace', 'unexpected network interface', 'host storage visible',
                    'CoreSAN startup failed', 'CoreSAN API rejected fixture', 'volume UDS missing',
                    'wrong UDS owner', 'UDS reply', 'expected one successful KVM barrier test',
                    'CoreSAN did not exit cleanly'):
                code = str(exc)
            print('BARRIER_FAILED '+code, flush=True)
            raise SystemExit(1) from None
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument('--san', required=True, type=Path)
        parser.add_argument('--test-binary', required=True, type=Path)
        args = parser.parse_args()
        def interrupt(signum, frame):
            raise SystemExit(128+signum)
        for sig in (signal.SIGTERM, signal.SIGHUP):
            signal.signal(sig, interrupt)
        try:
            run(args.san, args.test_binary)
        except RuntimeError as error:
            raise SystemExit(f'KVM barrier failed ({error}). No fallback.') from None
        except (OSError, subprocess.SubprocessError) as error:
            raise SystemExit(f'KVM barrier failed ({type(error).__name__}). Check isolation and binaries.') from None
