"""One coordinated native PCI-SMP test, diskless Debian/KVM, two vCPUs."""
import argparse
from contextlib import ExitStack, contextmanager
import hashlib
import os
from pathlib import Path
import re
import signal
import stat
import subprocess
import tempfile
import time

import single

REPO = Path(__file__).resolve().parents[2]
OUT = REPO / 'dist/qemu-lab/QEMU'
BIOS = REPO / 'apps/vmmanager/assets/bios'
INPUTS = {
    'HV': (REPO / 'dist/qa-0132-smp/hv-verified',
           'abf50f362dceb278c472ad054d4a234a858a0c2adca1f687a7f437bdf326aec1'),
    'KERNEL': (OUT / 'cvg1-bzImage',
               'd8808aa4ca188560da1e6d749dcb930c87a5fd8b11ebff1f3fa6d728af35203d'),
    'INITRD': (REPO / 'dist/qemu-lab/Hypervisor/smp/smp.cpio',
               'eb13cbc38d9329d59729ac9c7080ef5184bbaf78c5f871ed861827d30cd20253'),
    'LINUXBOOT': (Path('/usr/share/qemu/linuxboot_dma.bin'),
                  '9ee0ec17fb867e9363014df8cd38234a019b74c2bd7123e737e1ea4465578a67'),
    'BIOS': (BIOS / 'bios.bin', 'ae6f6aa973aaccc143f57aa960fb035fd9de4daee4ad0cd713322f8c259e7650'),
    'VGA': (BIOS / 'vgabios.bin', 'a7ea86bb06a58ff969fd0942e73b8eae00cb58e4c90bccbd900f6a3a01f54fbb'),
}
TEST = 'runtime::loop_core::pci_smp::kvm_linux_pci_smp'
SERIAL = 'pci-smp-com1.raw'
GUEST = [b'PCI-SMP online=0-1 ecam=b0000000',
         b'PCI-SMP cpu0=cfc cpu1=ecam reads_each=4096 id=29c08086 PASS']
RUNTIME = b'KVM PCI-SMP verified online=0-1 cpu0_cfc=4096 cpu1_ecam=4096 overlap='
TIMEOUT = 110  # Rust has a separate 90 s guest deadline.
LIMIT = 2 << 20


class Failure(ValueError):
    """Only fixed failure codes go to the console and monitor."""


def identity(info):
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


@contextmanager
def checked_inputs():
    with ExitStack() as stack:
        files = {}
        for key, (path, digest) in INPUTS.items():
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            stack.callback(os.close, fd)
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or (key == 'HV' and not os.access(path, os.X_OK)):
                raise Failure(key + '_INVALID')
            with os.fdopen(fd, 'rb', closefd=False) as stream:
                if hashlib.file_digest(stream, 'sha256').hexdigest() != digest:
                    raise Failure(key + '_HASH_MISMATCH')
                if key == 'HV':
                    stream.seek(0)
                    data = stream.read()
                    if any(m not in data for m in (TEST.encode(), SERIAL.encode(), RUNTIME, *GUEST)):
                        raise Failure('HV_MARKER_MISSING')
                    del data
            files[key] = fd, identity(info)
        check_identity(files)
        yield files


def check_identity(files):
    for key, (fd, expected) in files.items():
        if identity(os.fstat(fd)) != expected or identity(INPUTS[key][0].lstat()) != expected:
            raise Failure(key + '_CHANGED')


def evidence(serial, out, err):
    if (not serial.endswith(b'\n') or b'Kernel panic' in serial
            or any(len(line) > 8192 for line in serial.split(b'\n'))
            or [line.removesuffix(b'\r') for line in serial.split(b'\n') if b'PCI-SMP' in line] != GUEST):
        raise Failure('GUEST_PROOF_INVALID')
    if not re.fullmatch(rb'\n?running 1 test\ntest ' + re.escape(TEST.encode()) +
                        rb' \.\.\. ok\n\ntest result: ok\. 1 passed; 0 failed; 0 ignored; '
                        rb'0 measured; [0-9]+ filtered out; finished in [0-9]+\.[0-9]+s\n\n?', out):
        raise Failure('RUST_RESULT_INVALID')
    match = re.search(rb'^' + re.escape(RUNTIME) + rb'([1-9][0-9]{0,3})\n', err, re.M)
    # Each overlap requires a dispatch entry while the other CPU is active.
    if not match or err.count(b'PCI-SMP') != 1 or int(match[1]) >= 2 * 4096 or b'panicked at' in err:
        raise Failure('RUNTIME_PROOF_INVALID')
    return int(match[1])


def retain(root, stream, name):
    """Keep complete small captures or a clearly labelled diagnostic tail."""
    size = stream.seek(0, os.SEEK_END)
    stream.seek(max(0, size - LIMIT))
    suffix = '.tail' if size > LIMIT else '.log'
    with os.fdopen(os.open(root / (name + suffix), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), 'wb') as dest:
        dest.write(stream.read(LIMIT))


def replay(root):
    records = []
    for name in (SERIAL, 'stdout.log', 'stderr.log'):
        if (root / name).with_suffix('.tail').exists():
            raise Failure('PROOF_TOO_LARGE')
        with (root / name).open('rb') as stream:
            records.append(stream.read(LIMIT + 1))
        if len(records[-1]) > LIMIT:
            raise Failure('PROOF_TOO_LARGE')
    return evidence(*records)


def execute(files, root, cancelled):
    def pinned(key):
        return f'/proc/self/fd/{files[key][0]}'

    env = {'COREVM_PCI_SMP_' + k: pinned(k) for k in ('KERNEL', 'INITRD', 'LINUXBOOT')}
    env.update(COREVM_PCI_SMP_LAB=str(root), COREVM_PCI_SMP_BIOS_DIR=str(BIOS))
    argv = [pinned('HV'), '--ignored', '--exact', TEST, '--nocapture', '--test-threads=1']
    check_identity(files)
    if cancelled():
        raise Failure('ABORTED')
    with tempfile.TemporaryFile(dir=root) as out, tempfile.TemporaryFile(dir=root) as err:
        child = subprocess.Popen(argv, pass_fds=tuple(files[k][0] for k in ('HV', 'KERNEL', 'INITRD', 'LINUXBOOT')),
                                 stdin=subprocess.DEVNULL, stdout=out, stderr=err, env=env, cwd=root,
                                 start_new_session=True)
        try:
            end = time.monotonic() + TIMEOUT
            while child.poll() is None:
                if cancelled():
                    raise Failure('ABORTED')
                if time.monotonic() >= end:
                    raise Failure('TIMEOUT')
                time.sleep(0.1)
            if child.returncode:
                raise Failure('TEST_FAILED')
        finally:
            # One Rust process owns both vCPU threads. There is no worker.
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
            retain(root, out, 'stdout')
            retain(root, err, 'stderr')
        check_identity(files)
        return replay(root)


def run(cancelled):
    with single.reservation('Allgemein', single.qemu['LOCK']), checked_inputs() as files:
        single.accelerator('kvm')
        root = Path(tempfile.mkdtemp(prefix='pci-smp-', dir=OUT))
        print('PCI-SMP lab', root, flush=True)
        with single.qemu['VMPreview']('Allgemein · PCI-SMP · Debian/KVM') as view:
            view.step('Ein Gast · zwei vCPUs · CFC und ECAM prüfen')
            try:
                overlap = execute(files, root, cancelled)
                if cancelled():
                    raise Failure('ABORTED')
            except BaseException as exc:
                view.finish(False, str(exc) if isinstance(exc, Failure) else 'PCI_SMP_ABORTED')
                raise
            view.finish(True, f'Zwei vCPUs · je 4096 Lesezugriffe · Überlappungen {overlap}')
    print(RUNTIME.decode() + str(overlap))
    print('PCI_SMP_VERIFIED guests=1 vcpus=2 id=29c08086')


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--check-inputs', action='store_true')
    mode.add_argument('--authorized-kvm', action='store_true')
    args = parser.parse_args()
    stopped = False

    def stop(*_):
        nonlocal stopped
        stopped = True

    try:
        if args.check_inputs:
            with checked_inputs():
                print('PCI_SMP_INPUTS_VERIFIED')
            return
        for sig in (signal.SIGINT, signal.SIGHUP, signal.SIGTERM):
            signal.signal(sig, stop)
        run(lambda: stopped)
    except Failure as exc:
        raise SystemExit(str(exc)) from None
    except (OSError, subprocess.SubprocessError):
        raise SystemExit('PCI_SMP_IO_FAILED') from None


if __name__ == '__main__':
    main()
