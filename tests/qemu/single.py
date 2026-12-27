"""Run one guest-side test on a fresh Debian overlay with a read-only payload."""
import argparse
import fcntl
import os
import re
import secrets
import signal
import tarfile
import tempfile
from contextlib import ExitStack, contextmanager
from pathlib import Path

from lab import qemu


@contextmanager
def reservation(owner, lock):
    """Exclude cluster runs and repeated launches by this owner across processes."""
    if not re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9 _-]{0,47}', owner):
        raise ValueError('Use the thread name without the CoreVM prefix')
    key = '-'.join(owner.lower().replace('_', ' ').replace('-', ' ').split())
    lock.parent.mkdir(exist_ok=True, parents=True)
    with lock.open('a') as lab, lock.with_name(f'single-{key}.lock').open('a') as slot:
        try:
            fcntl.flock(lab, fcntl.LOCK_SH | fcntl.LOCK_NB)
            fcntl.flock(slot, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise SystemExit('Lab or thread busy. No guest started.') from None
        yield


def accelerator(mode):
    if mode == 'tcg':
        return mode
    try:
        with open('/dev/kvm', 'r+b', buffering=0) as kvm:
            if fcntl.ioctl(kvm, 0xAE00) == 12:  # KVM_GET_API_VERSION
                return 'kvm'
    except OSError:
        pass
    if mode == 'kvm':
        raise SystemExit('KVM unavailable. No guest started.')
    return 'tcg'


def pack(destination, script, files):
    # No directories, links or implicit host shares. Each entry is one regular file.
    used = set()
    with tarfile.open(destination, 'w', dereference=True) as tar:
        for path in [script, *files]:
            name = 'run.sh' if path is script else path.name
            if name in used or not path.is_file() or path.is_symlink():
                raise ValueError(f'Expected unique regular test file: {path}')
            used.add(name)
            tar.add(path, arcname=name, recursive=False)


def display_name(script, files):
    if script.name == 'ahci_reset_guest.sh':
        variants = {'ram-tests', 'hv-tests', 'barrier-tests'}.intersection(path.name for path in files)
        if variants == {'barrier-tests'}:
            return 'CoreSAN · AHCI FLUSH/CLOSE'
        if variants == {'ram-tests'}:
            return 'CoreSAN · RAM-Neustart'
        if variants == {'hv-tests'}:
            return 'CoreSAN · AHCI-Reset'
    return script.name


def run_guest(console, timeout):
    # Use a fresh delimiter, since script output can contain generic test markers.
    tag = secrets.token_hex(16)
    command = ('( mkdir /lab && cd /lab && tar xf /dev/vdb && '
               f'timeout -k 5 {timeout} bash -e -o pipefail run.sh </dev/null ); '
               f'printf "\\n{tag}=%d;\\n" "$?"\r')
    console.sendall(command.encode())
    match = qemu['expect'](console, rb'(?s)(.*?)' + tag.encode() + rb'=(\d+);', timeout + 90)
    print(match[1].decode(errors='replace').strip())
    return int(match[2])


def interrupt(signum, _frame):
    raise SystemExit(128 + signum)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--thread', required=True, help='CoreVM thread name without prefix')
    parser.add_argument('--image', type=Path, default=Path('dist/debian-12-nocloud-amd64.qcow2'))
    parser.add_argument('--accel', choices=['auto', 'kvm', 'tcg'], default='auto')
    parser.add_argument('--timeout', type=int, default=120, help='Guest test seconds (1–600)')
    parser.add_argument('script', type=Path, help='Bash script to execute inside Debian')
    parser.add_argument('files', nargs='*', type=Path, help='Files to copy alongside the script')
    args = parser.parse_args()
    if not 1 <= args.timeout <= 600:
        parser.error('Expected timeout between 1 and 600 seconds')
    accel = accelerator(args.accel)
    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupt)
    with reservation(args.thread, qemu['LOCK']), tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
        disk = Path(tmp) / 'overlay.qcow2'
        payload = Path(tmp) / 'test.tar'
        pack(payload, args.script, args.files)
        qemu['overlay'](args.image, disk)
        title = f'{args.thread} · Debian {accel.upper()} · {display_name(args.script, args.files)}'
        print(title, flush=True)
        vm, console = qemu['node'](stack, disk, accel, title, [
            '-no-reboot', '-drive', f'file={payload},if=virtio,format=raw,readonly=on'])
        vm.preview.step('Debian startet auf temporärer Disk')
        qemu['login'](console)
        console.sendall(b"stty -echo; PS1=''; echo SHELL-$$\r")
        qemu['expect'](console, rb'SHELL-\d+', 15)
        vm.preview.step('Test im Gast läuft')
        status = run_guest(console, args.timeout)
        vm.preview.finish(status == 0, f'Gasttest beendet · Exit {status}')
        return status


if __name__ == '__main__':
    raise SystemExit(main())
