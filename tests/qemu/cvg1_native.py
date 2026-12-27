"""One authorized native CVG1 guest. No QEMU display or QMP is available here."""
import argparse
import ctypes
from contextlib import contextmanager
import hashlib
import json
import stat
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import tempfile
import time

import cvg1_initramfs as images
import single
import cvg1_vdrs_log as dynamic

TEST = 'runtime::cvg1_boot::kvm_cvg1_linux_guest'
CPU = 'runtime::cvg1_boot::cpu::kvm_cvg1_linux_cpu_transport'
CPU_WORKER = 'runtime::cvg1_boot::kvm_cvg1_linux_cpu_worker'
WORKER_TEST = 'worker::tests::native::external_cpu_worker'
WORKER_PROOF = b'CPU worker only: challenge, two exact guest frames, release verified'
WORKER_BUDGET = {'PERCENT': '35', 'LIMIT_BYTES': '2147483648'}
# Both path/digest pairs must be approved together. No CLI overrides.
WORKER_HV = images.REPO / 'dist/qa-0100/hv-verified'
WORKER_HV_SHA256 = '33ed8eda2cbc27e3c726add0678fe884a316b622ced683e0e367643841618a7d'
NET_HV = images.REPO / 'dist/qa-0121-net/hv-verified'
NET_HV_SHA256 = '2abeab083dd09b32dd0deb84836ec24a4246bf975e534bcf4a98f7ed5e2091fb'
WORKER_CHILD = images.REPO / 'dist/qa-0100/worker-verified'
WORKER_CHILD_SHA256 = 'df246f533e881d4132a4df9f683311c4ba991c00b718c4416476b53c063deed8'
CPU_PROOF = b'CPU transport only: challenge, two exact guest frames, EOF'
PREFIX = 'COREVM_CVG1_'
LINUXBOOT = Path('/usr/share/qemu/linuxboot_dma.bin')
DIGESTS = dict(KERNEL='d8808aa4ca188560da1e6d749dcb930c87a5fd8b11ebff1f3fa6d728af35203d',
               INITRD='5620fbd8d98e6d38300731fc442f291af8512e8f7a674b87a5e1bca76c8175eb')


FIRST_STATUS = images.BAR_DRIVER + '-first-status'
CHILD_BINARY_MARKERS = (CPU.encode(), CPU_PROOF, b' first_status=')
AHCI_BINARY_MARKERS = CHILD_BINARY_MARKERS + (b' ahci_command=', b' ahci_bar5=', b' ahci_overlap=')
CHILD_INITRD_MARKERS = (b'child_reason() {', b'child_reason 2>/dev/null;', b'0x0010) child=gpu')
RESERVATION_EXIT = b'append_pci_errno; append_reservation; fail "$driver_error"'
INITRD_MARKERS = {
    images.RESERVATION_DRIVER: CHILD_INITRD_MARKERS + (
        b'pci_with_reservation 2>/dev/null;', b'awk -f ./cvg1-reservation.awk',
        b'print "PCI_BAR0_RESERVE_FAILED"', b'print "PCI_RESERVATION_UNCONFIRMED"',
        RESERVATION_EXIT,
    ),
    images.CHILD_DRIVER: CHILD_INITRD_MARKERS,
    images.ERRNO_DRIVER: CHILD_INITRD_MARKERS + (
        b'append_pci_errno() {', b'append_pci_errno; fail "$driver_error"',
        b'awk -v slot="$slot"', b'EINVAL|ENOMEM|EBUSY|ENODEV|EIO|unknown) driver_error="',
    ),
}
INITRD_MARKERS[images.AHCI_DRIVER] = INITRD_MARKERS[images.RESERVATION_DRIVER] + (
    b'( 64bit)?( pref)?( window)?( disabled)?', b'\n{\n    sub(/^<[0-9]+>/, "")',
)
AHCI_VARIANTS = (images.AHCI_DRIVER, images.IOMEM_DRIVER, images.PHASE_DRIVER)
PHASE_EXIT = b'append_pci_errno; append_phase; fail "$driver_error"'
INITRD_MARKERS[images.PHASE_DRIVER] = CHILD_INITRD_MARKERS + (
    PHASE_EXIT,
    b'phase_start >/dev/null 2>&1', b'phase_stop >/dev/null 2>&1',
    b'probe pret virtio_pci:virtio_pci_probe', b'enable enret pci_enable_device',
    b'modern mret virtio_pci_modern_dev:vp_modern_probe',
    b'bars bret pci_request_selected_regions mask=%si:s32',
    b'register rret virtio:register_virtio_device', b'rc=$retval:s32',
    b'-f ./cvg1-phase.awk', b'result = "BAR0"', b'result = "REGISTER"',
)
INITRD_MARKERS[images.IOMEM_DRIVER] = tuple(
    m for m in INITRD_MARKERS[images.AHCI_DRIVER] if m != RESERVATION_EXIT
) + (
    b'append_pci_errno; append_reservation; append_iomem /proc/iomem 2>/dev/null; fail "$driver_error"',
    b'append_iomem() {', b'-f ./cvg1-iomem.awk', b'print "FOREIGN"', b'print "EXACT"',
)
INITRD_MARKERS[images.PID1_DRIVER] = INITRD_MARKERS[images.PHASE_DRIVER] + (
    b'0)  reason=no_result ;;', b'24) reason=queue_ebusy ;;', b'30) reason=misc_register ;;',
    b'${driver_error}_probe_unavailable', b'probe_reason /sys 2>/dev/null;',
)
INITRD_MARKERS[images.IRQ_DRIVER] = tuple(
    m for m in INITRD_MARKERS[images.PID1_DRIVER] if m != PHASE_EXIT
) + (
    b'append_pci_errno; append_phase; append_irq; fail "$driver_error"',
    b'pci_with_irq 2>/dev/null;', b'-f ./cvg1-irq.awk',
    b'PCI INT A: failed to register GSI', b'print "GSI_FAILED"',
)
DIAGNOSTICS = {
    images.IRQ_DRIVER: '0db85bed7a163368cdbcca4a586df2ff7015bb2f03921752eee45261350f5288',
    images.PID1_DRIVER: '1971bc67b81d6d49fde51d7a415f41613d0d5aca45f8736c5867bee8bd90173b',
    images.PHASE_DRIVER: 'a319b635e89f773c6b72381b7b08d59075e060d7ae78096da2ba8143116b14f3',
    images.IOMEM_DRIVER: 'c8a1fa2971758b78a25864d14d58e2533f8012aafe88f4ccc8d001c8d8babc62',
    images.AHCI_DRIVER: '5935ccaeeaa3330b69d28f1f91f748cb3215e04943cbabffe80ce643932d9ef9',
    images.RESERVATION_DRIVER: '3e3fd76e4189b172a806f925250cf3b0757d97a2d1e9f24a7e9fcce412a5fa18',
    images.ERRNO_DRIVER: 'c62ee3d0fe2cb395da28cd3fc68635698983249af7c51e6855cd5df5ce2b2ded',
    images.CHILD_DRIVER: '71d6b062c9a74e0b7398deb7e7793eff1dcfb393f2872c0e8648c02fd5db60e1',
    images.BAR_DRIVER: '060e40e20ad76315f2a573f87f5fa41453861a9d4b8b6a435493120f4d043e0e',
    images.PCI_DRIVER: 'ebf2a71461c355b439c35d70c462dd3ce555aa2390c66e4386baa6acdd096aae',
    images.PROBE_DRIVER: '7cfaa95ddfd803db5eace53e39023213c94b99d4d2265c7372a6750b2792ad6b',
    'nnMjGgdz': '23c71bc15afe398305ca5e330f4924cb07a7e6a18173c5388295c17f02063079',
    'wOh9Rmcz': '682f2769d0506d3328056d74829feeb7ba430ccfee63c7b862fcd320257755b0',
}
# Same guest as BAR. Only the CPU test producer changes.
DIAGNOSTICS[FIRST_STATUS] = DIAGNOSTICS[images.BAR_DRIVER]


HV_BINARY = images.REPO / 'dist/qemu-lab/Hypervisor/hv-8b140a30'
HV_SHA256 = '8b140a30b63845da2bb1a71f9dcdd5e805152ef778a6f396283bdfa30cdc40c0'


PCI_BINARY = images.REPO / 'dist/qemu-lab/Hypervisor/hv-6c7dc7ac'
PCI_SHA256 = '6c7dc7ac0c6fb2486cd5aa23f1fb990213d320f5057fe62bff86bf896137b26e'


BAR_BINARY = images.REPO / 'dist/qa-2317/hv-topology'
BAR_SHA256 = 'd142660705b9cb7f0475b041703f83b7e572d7efb80a7c1a9a3006ef863fad2d'


STATUS_BINARY = images.REPO / 'dist/qa-2358/hv-verified'
STATUS_SHA256 = 'ffa213a1ff6579cb2f41c2417b0c63b69a661163c133e1210869f44d713db6ef'


GSI16_BINARY = images.REPO / 'dist/qa-0052/hv-verified'
GSI16_SHA256 = '5df65617c5431c92253617558e4eb91eaf28ae08d3dfb114719d37fb43def394'


PID1_BINARY = images.REPO / 'dist/qa-0043/hv-verified'
PID1_SHA256 = 'c737641af6968680a941e0c81b9c6616776008ecf054d6db0acf2aa7ea89a877'


AHCI_BINARY = images.REPO / 'dist/qa-0026/hv-verified'
AHCI_SHA256 = '8b320d3f483395e99c5cf0715c1599e4d79d6b92d843c574d766ec6e2d71429f'


RESERVATION_BINARY = images.REPO / 'dist/qa-0014/hv-verified'
RESERVATION_SHA256 = 'a4b4bd8b3ad6a4ba31302117319ec61f8e30a53eb6cf0193947891f96a77236a'


class BinaryMismatch(RuntimeError):
    pass


def identity(info):
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


@contextmanager
def checked_binary(path, diagnostic):
    if not diagnostic:
        resolved = path.resolve(strict=True)
        protected = (PCI_BINARY, BAR_BINARY, STATUS_BINARY, RESERVATION_BINARY, AHCI_BINARY,
                     PID1_BINARY, GSI16_BINARY, WORKER_HV, NET_HV, WORKER_CHILD)
        if any(p.exists() and resolved.samefile(p) for p in protected):
            raise BinaryMismatch('PCI diagnostic variant required')
        # Also refuse a renamed copy of any test-only executable.
        if resolved.is_file():
            with resolved.open('rb') as stream:
                if hashlib.file_digest(stream, 'sha256').hexdigest() in (
                        WORKER_HV_SHA256, NET_HV_SHA256, WORKER_CHILD_SHA256):
                    raise BinaryMismatch('CPU worker mode required')
        yield resolved
        return
    if diagnostic == images.PID1_DRIVER and path.absolute() == GSI16_BINARY:
        pinned, digest = GSI16_BINARY, GSI16_SHA256
    elif diagnostic in images.PID1_VARIANTS:
        pinned, digest = PID1_BINARY, PID1_SHA256
    elif diagnostic in AHCI_VARIANTS:
        pinned, digest = AHCI_BINARY, AHCI_SHA256
    elif diagnostic == images.RESERVATION_DRIVER:
        pinned, digest = RESERVATION_BINARY, RESERVATION_SHA256
    elif diagnostic == FIRST_STATUS or diagnostic in INITRD_MARKERS:
        pinned, digest = STATUS_BINARY, STATUS_SHA256
    elif diagnostic == images.BAR_DRIVER:
        pinned, digest = BAR_BINARY, BAR_SHA256
    elif diagnostic == images.PCI_DRIVER:
        pinned, digest = PCI_BINARY, PCI_SHA256
    else:
        pinned, digest = HV_BINARY, HV_SHA256
    markers = ()
    if diagnostic in INITRD_MARKERS:
        markers = AHCI_BINARY_MARKERS if pinned in (AHCI_BINARY, PID1_BINARY, GSI16_BINARY) else CHILD_BINARY_MARKERS
    with checked_file(path, pinned, digest, markers) as executable:
        yield executable


@contextmanager
def checked_file(path, pinned, digest, markers):
    if path.absolute() != pinned:
        raise BinaryMismatch('unexpected path')
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError:
        raise BinaryMismatch('missing or unsafe path') from None
    with os.fdopen(fd, 'rb') as stream:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or not os.access(path, os.X_OK):
            raise BinaryMismatch('expected executable file')
        if hashlib.file_digest(stream, 'sha256').hexdigest() != digest:
            raise BinaryMismatch('unexpected SHA-256')
        if markers:
            stream.seek(0)
            data = stream.read()
            if any(marker not in data for marker in markers):
                raise BinaryMismatch('missing CPU diagnostic marker')
            del data
        yield fd, identity(info), pinned


@contextmanager
def checked_pair(binary, diagnostic, worker):
    if worker is None:
        with checked_binary(binary, diagnostic) as executable:
            yield executable, None
        return
    if diagnostic != images.PID1_DRIVER:
        raise BinaryMismatch('CPU worker requires QZTcii10-phase only')
    pinned, digest = (NET_HV, NET_HV_SHA256) if binary.absolute() == NET_HV else (WORKER_HV, WORKER_HV_SHA256)
    hv_markers = (CPU_WORKER.encode(), WORKER_PROOF, WORKER_TEST.encode(), b'CPU_WORKER',
                  b' first_status=', b' ahci_command=', b' ahci_bar5=', b' ahci_overlap=')
    with (checked_file(binary, pinned, digest, hv_markers) as executable,
          checked_file(worker, WORKER_CHILD, WORKER_CHILD_SHA256, (WORKER_TEST.encode(),)) as child):
        if executable[1][:2] == child[1][:2]:
            raise BinaryMismatch('expected separate CPU worker')
        yield executable, child


def launch_target(binary):
    if isinstance(binary, Path):
        return binary, ()
    # Reject changes since hashing. Exec the checked descriptor so a later
    # rename cannot redirect the launch to a different file.
    fd, expected, pinned = binary
    try:
        current = pinned.lstat()
    except OSError:
        raise BinaryMismatch('path disappeared') from None
    if identity(current) != expected or identity(os.fstat(fd)) != expected:
        raise BinaryMismatch('binary changed before launch')
    return f'/proc/self/fd/{fd}', (fd,)


def check_boot_artifact(key, data, diagnostic):
    expected = DIAGNOSTICS[diagnostic] if diagnostic and key == 'INITRD' else DIGESTS[key]
    if images.sha(data) != expected:
        raise ValueError('Unexpected CVG1 boot artifact ' + key)
    if key == 'INITRD' and any(data.count(marker) != 1 for marker in INITRD_MARKERS.get(diagnostic, ())):
        raise ValueError('Missing or duplicate CVG1 diagnostic marker')


def environment(cpu, diagnostic=None, *, vdrs=False):
    env = {k: v for k, v in os.environ.items() if not cpu or not k.startswith(PREFIX)}
    env.pop(PREFIX+'CPU_WORKER', None)
    env.pop(PREFIX+'VDRS', None)  # Only the explicit CLI switch selects dynamic accounting.
    if vdrs and (cpu or diagnostic or any(PREFIX+k in env for k in ('PERCENT', 'LIMIT_BYTES'))):
        raise ValueError('vDRS requires hardware without static quotas')
    boot = images.OUT / images.REOPEN
    if diagnostic:
        if not cpu:
            raise ValueError('CPU transport only')
        guest = images.BAR_DRIVER if diagnostic == FIRST_STATUS else diagnostic
        boot = images.OUT / ('cvg1-diagnostic-' + guest)
    for key, path in dict(KERNEL=boot/'cvg1-bzImage', INITRD=boot/'cvg1-initramfs.cpio',
                          BIOS_DIR=images.REPO/'apps/vmmanager/assets/bios',
                          LINUXBOOT=LINUXBOOT).items():
        env.setdefault(PREFIX + key, str(path))
    keys = ['KERNEL', 'INITRD', 'BIOS_DIR', 'LINUXBOOT']
    if not cpu:
        keys.append('RENDERER')
    for key in keys:
        path = Path(env.get(PREFIX + key, ''))
        if not path.is_absolute() or not (path.is_dir() if key == 'BIOS_DIR' else path.is_file()):
            raise ValueError('Missing absolute input ' + PREFIX + key)
        if key in DIGESTS:
            check_boot_artifact(key, path.read_bytes(), diagnostic)
    if cpu:
        return env
    if not os.access(env[PREFIX+'RENDERER'], os.X_OK) or not env.get(PREFIX+'ADAPTER', '').strip():
        raise ValueError('Missing authorized renderer or adapter')
    if vdrs:
        pool = env.get(PREFIX+'POOL_BYTES', '')
        if (not re.fullmatch(r'[1-9][0-9]{0,19}', pool)
                or not dynamic.CHARGE <= int(pool) < 2**64
                or not re.fullmatch(r'pci:[0-9a-f]{4}:[0-9a-f]{2}:[01][0-9a-f][.][0-7]', env[PREFIX+'ADAPTER'])):
            raise ValueError('Invalid vDRS pool or adapter')
        env[PREFIX+'VDRS'] = '1'
        return env
    pool, limit, percent = (int(env.get(PREFIX+k, '0')) for k in ('POOL_BYTES', 'LIMIT_BYTES', 'PERCENT'))
    if not (0 < limit <= pool < 2**64 and 0 < percent <= 100):
        raise ValueError('Invalid GPU budget')
    return env


def supervise(binary, env, cancelled, preview, timeout=150, *, cpu=False, worker=None):
    # Keep the leader waitable until the group is stopped, preventing PID reuse.
    serial = Path(env[PREFIX+'LAB'])/'com1.raw'
    with tempfile.TemporaryFile(dir=serial.parent) as out, tempfile.TemporaryFile(dir=serial.parent) as err:
        target, fds = launch_target(binary)
        test = CPU if cpu else TEST
        if worker is not None:
            child, child_fds = launch_target(worker)
            env[PREFIX+'CPU_WORKER'] = child
            fds += child_fds
            test = CPU_WORKER
        args = [target, '--exact', test, '--ignored', '--nocapture', '--test-threads=1']
        if cancelled():
            raise RuntimeError('Cancelled')
        proc = subprocess.Popen(args, pass_fds=fds, start_new_session=True, env=env, stdin=subprocess.DEVNULL,
                                stdout=out, stderr=err)
        try:
            end = time.monotonic() + timeout
            streaming = False
            while not os.waitid(os.P_PID, proc.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT):
                if cancelled() or time.monotonic() >= end:
                    raise RuntimeError('Aborted or timed out')
                if not streaming and serial.exists() and serial.stat().st_size:
                    preview.step('COM1 aktiv · Gastantwort und Frames prüfen')
                    streaming = True
                time.sleep(.1)
        finally:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            proc.wait()
            orphan = False
            while True:
                try:
                    os.waitpid(-proc.pid, 0)
                    orphan = True
                except ChildProcessError:
                    break
            shutil.rmtree(serial.parent / f'cvg1-{proc.pid}', ignore_errors=True)
        if proc.returncode or orphan or cancelled():
            raise RuntimeError('Guest or worker failed')
        out.seek(0)
        err.seek(0)
        budget = verify(out.read(), err.read(), env, cpu=cpu, worker=worker is not None)
        images.check_serial(serial.read_bytes())
        if not cpu and worker is None:
            # check_serial validates the entire ordered block. Never copy console text.
            return dict(budget, com1=['begin', 'frame_0_16384', 'frame_1_16384', 'pass'])


def vdrs_proof(out, err, env):
    # The native harness gets these pins from Target and wait(), never from worker.stderr.
    markers = [line for line in err.split(b'\n') if b'CVG1 VDRS' in line]
    if (len(markers) != 1 or b'CVG1 VDRS' in out or b'vgpu_' in out + err
            or CPU_PROOF in out + err or WORKER_PROOF in out + err
            or any(PREFIX+k in env for k in ('PERCENT', 'LIMIT_BYTES'))
            or re.findall(rb'^test (?!result:).*$', out, re.M) != [b'test ' + TEST.encode() + b' ... ok']):
        raise ValueError('Missing or mixed vDRS proof')
    match = re.fullmatch(rb'CVG1 VDRS vm=([1-9][0-9]{0,19}) vm_generation=([1-9][0-9]{0,19}) '
                         rb'pool_bytes=([1-9][0-9]{0,19}) exit_code=(0)', markers[0])
    if not match or match[3].decode() != env[PREFIX+'POOL_BYTES']:
        raise ValueError('Invalid vDRS native result')
    path = Path(env[PREFIX+'LAB']) / 'worker.stderr'
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), 'rb') as stream:
        info = os.fstat(stream.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or not 0 < info.st_size <= 8448:
            raise ValueError('Invalid vDRS worker log')
        data = stream.read(8449)
        if len(data) != info.st_size or identity(info) != identity(path.lstat()):
            raise ValueError('Changed vDRS worker log')
    vm, generation, pool, code = map(int, match.groups())
    times = dynamic.worker_account(data, adapter=env[PREFIX+'ADAPTER'], vm=vm,
                                   vm_generation=generation, pool_bytes=pool, exit_code=code)
    return dict(mode='vdrs', configured_pool_bytes=pool, dispatch_gpu_ns=times, gpu_ns=sum(times),
                worker_log_sha256=hashlib.sha256(data).hexdigest(), delivered=3, pool_used_bytes=0, active=0)


def verify(out, err, env, *, cpu=False, worker=False):
    expected = CPU_WORKER if worker else CPU if cpu else TEST
    if (out.splitlines().count(b'running 1 test') != 1 or out.count(b'test result:') != 1
            or b'test ' + expected.encode() + b' ...' not in out
            or not re.search(rb'^test result: ok\. 1 passed; 0 failed; 0 ignored;', out, re.M)):
        raise ValueError('Expected exactly one successful native guest test')
    if env.get(PREFIX+'VDRS') == '1' and not cpu and not worker:
        return vdrs_proof(out, err, env)
    if b'CVG1 VDRS' in out + err or b'vgpu_vdrs' in out + err:
        raise ValueError('Unexpected dynamic worker evidence')
    reports = [line for line in err.splitlines() if line.startswith(b'vgpu_release ')]
    if worker:
        if (not cpu or err.split(b'\n').count(WORKER_PROOF) != 1
                or err.count(WORKER_PROOF) != 1 or WORKER_PROOF in out
                or CPU_PROOF in out + err or b'vgpu_release' in out
                or err.count(b'vgpu_release') != 1
                or any(env.get(PREFIX+k) != v for k, v in WORKER_BUDGET.items())):
            raise ValueError('Missing or contradictory CPU worker evidence')
    elif WORKER_PROOF in out + err:
        raise ValueError('Unexpected CPU worker evidence')
    elif cpu:
        if b'vgpu_release ' in out + err or err.splitlines().count(CPU_PROOF) != 1:
            raise ValueError('Missing or contradictory CPU transport evidence')
        return
    if CPU_PROOF in err or len(reports) != 1:
        raise ValueError('Missing or duplicate worker release')
    fields = reports[0].decode('ascii').split()[1:]
    values = dict(item.split('=', 1) for item in fields)
    required = dict(reason='eof', generation='1', frames='3', delivered='3', discarded='0',
                    pool_used_bytes='0', pool_reserved_bytes='0', percent=env[PREFIX+'PERCENT'],
                    limit_bytes=env[PREFIX+'LIMIT_BYTES'])
    if worker:
        for key in ('vm', 'vm_generation'):
            value = values.get(key, '')
            if not re.fullmatch('[0-9]{1,20}', value) or not 0 < int(value) < 2**64:
                raise ValueError('Missing worker identity')
    if len(values) != len(fields) or not required.items() <= values.items():
        raise ValueError('Incomplete worker release')
    if not cpu:
        # Project only bounded counters. Pool capacity is a launch input, not a release field.
        budget = dict(percent=int(values['percent']), limit_bytes=int(values['limit_bytes']),
                      configured_pool_bytes=int(env[PREFIX+'POOL_BYTES']),
                      pool_used_bytes=int(values['pool_used_bytes']),
                      pool_reserved_bytes=int(values['pool_reserved_bytes']))
        if not (0 < budget['percent'] <= 100
                and 0 < budget['limit_bytes'] <= budget['configured_pool_bytes'] < 2**64):
            raise ValueError('Invalid hardware budget')
        if 'gpu_ns' in values:
            elapsed = values['gpu_ns']
            if not re.fullmatch('[0-9]{1,39}', elapsed) or int(elapsed) >= 2**128:
                raise ValueError('Invalid worker GPU time')
            budget['gpu_ns'] = int(elapsed)
        return budget


# The Rust test logs first_status once, even when a reset preceded sampling.
# Old logs with zero status are indistinguishable without the checked producer.
PCI_SAMPLE = re.compile(
    rb'(?P<phase>prepare|attached|serial) slot=06 id=10501af4 command=(?P<command>[0-9a-f]{4}) pci_status=[0-9a-f]{4} '
    rb'cap=[0-9a-f]{2} bar=(?P<bar>[0-9a-f]{8}) status=(?P<status>[0-9a-f]{2}) offered=[0-9a-f]{16} '
    rb'accepted=[0-9a-f]{16} controlq=(?P<controlq>true|false) feature_pages=[0-9a-f]+ '
    rb'status_writes=[0-9a-f]{16} probe_reads=[0-9a-f]{8}'
    rb'(?: ahci_command=(?P<ahci_command>[0-9a-f]{4}) ahci_bar5=(?P<bar5>[0-9a-f]{8})'
    rb' ahci_overlap=(?P<overlap>active|none|unknown))?(?: first_status=(?P<first>[0-9a-f]{2}))?')
PCI_MISSING = 'PCI_FIRST_STATUS_MISSING'
AHCI_UNKNOWN = 'PCI_AHCI_OVERLAP_UNKNOWN'
NO_SAMPLE = (PCI_MISSING, AHCI_UNKNOWN)


def ahci_overlap(sample):
    """Check Q35 decode geometry from one serial observation only."""
    if sample['phase'] != b'serial' or sample['overlap'] in (None, b'unknown'):
        return AHCI_UNKNOWN
    gpu, ahci, command, ahci_command = (int(sample[k], 16) for k in ('bar', 'bar5', 'command', 'ahci_command'))
    if 0xffff in (command, ahci_command):
        return AHCI_UNKNOWN
    for base, size in ((gpu, 0x4000), (ahci, 0x1000)):
        if base % size or base < 0xe0000000 or base + size > 0xfec00000:
            return AHCI_UNKNOWN
    active = bool(command & ahci_command & 2) and gpu <= ahci < gpu + 0x4000
    if sample['overlap'] != (b'active' if active else b'none'):
        return AHCI_UNKNOWN
    return 'PCI_AHCI_OVERLAP_ACTIVE' if active else 'PCI_AHCI_OVERLAP_NONE'


class FinalSnapshotError(ValueError):
    """Fixed diagnostic codes for the qa-0121-net acceptance check."""


def verify_final_snapshot(sample, overlap):
    if sample['phase'] != b'serial':
        raise FinalSnapshotError('PCI_FINAL_SERIAL_MISSING')
    # ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK, no reset/failure bits.
    if sample['status'] != b'0f':
        raise FinalSnapshotError('PCI_FINAL_DRIVER_NOT_READY')
    if sample['controlq'] != b'true':
        raise FinalSnapshotError('PCI_FINAL_CONTROLQ_INACTIVE')
    # Disabled decode alone can hide a physical overlap in diagnostic mode.
    if (overlap != 'PCI_AHCI_OVERLAP_NONE'
            or not (int(sample['command'], 16) & int(sample['ahci_command'], 16) & 2)):
        raise FinalSnapshotError('PCI_FINAL_BAR5_UNVERIFIED')


def pci_results(data, *, instrumented=False, require_ack=False):
    if not data.endswith(b'\n'):
        return NO_SAMPLE
    lines = data[:-1].split(b'\n')
    if not 2 <= len(lines) <= 32:
        return NO_SAMPLE
    changed = False
    for index, line in enumerate(lines):
        sample = PCI_SAMPLE.fullmatch(line)
        expected = (b'prepare', b'attached', b'serial')[min(index, 2)]
        if not sample or sample['phase'] != expected or (index < 2 and sample['overlap'] is not None):
            return NO_SAMPLE
        if sample['first'] is not None:
            if not index or changed or sample['first'] == b'00':
                return NO_SAMPLE
            if require_ack and sample['first'] != b'01':
                return NO_SAMPLE
            changed = True
        if not changed and sample['status'] != b'00':
            return NO_SAMPLE
    status = PCI_MISSING
    if changed:
        status = 'PCI_FIRST_STATUS_CHANGED'
    elif instrumented and len(lines) >= 3:
        status = 'PCI_FIRST_STATUS_UNCHANGED_ZERO'
    # first_status persists across samples. BARs refer only to the last snapshot.
    overlap = ahci_overlap(sample)
    if require_ack and changed:
        verify_final_snapshot(sample, overlap)
    return status, overlap


def first_status(data, *, instrumented=False):
    return pci_results(data, instrumented=instrumented)[0]


def cpu_results(root, executable, *, require_ack=False):
    try:
        with (root/'pci.log').open('rb') as stream:
            data = stream.read(16385)
        if len(data) > 16384:
            return NO_SAMPLE
        instrumented = False
        if not isinstance(executable, Path):
            fd, expected, pinned = executable
            if identity(os.fstat(fd)) != expected:
                return NO_SAMPLE
            instrumented = pinned in (STATUS_BINARY, RESERVATION_BINARY, AHCI_BINARY, PID1_BINARY, GSI16_BINARY, WORKER_HV, NET_HV)
        return pci_results(data, instrumented=instrumented, require_ack=require_ack)
    except OSError:
        return NO_SAMPLE


def cpu_status(root, executable):
    return cpu_results(root, executable)[0]


def report_cpu(root, executable, *, require_ack=False):
    labels = cpu_results(root, executable, require_ack=require_ack)
    if require_ack:
        if labels[0] != 'PCI_FIRST_STATUS_CHANGED':
            raise ValueError('PCI ACKNOWLEDGE missing or invalid')
        labels += ('PCI_ACKNOWLEDGE_VERIFIED', 'PCI_FINAL_SERIAL_VERIFIED')
    for label in labels:
        print(label, flush=True)
    return ' · '.join(labels)


def run(binary, cancelled, *, cpu=False, diagnostic=None, cpu_worker=None, vdrs=False):
    if vdrs and (cpu or diagnostic or cpu_worker is not None):
        raise ValueError('vDRS requires hardware')
    if cpu_worker is not None:
        if cpu or diagnostic not in (None, images.PID1_DRIVER):
            raise BinaryMismatch('CPU worker requires QZTcii10-phase only')
        cpu, diagnostic = True, images.PID1_DRIVER
    with (single.reservation('Allgemein', single.qemu['LOCK']),
          checked_pair(binary, diagnostic, cpu_worker) as (executable, worker)):
        single.accelerator('kvm')
        env = environment(cpu, diagnostic, vdrs=vdrs)
        if worker is not None:
            env.update({PREFIX+k: v for k, v in WORKER_BUDGET.items()})
        if cancelled():
            raise RuntimeError('Cancelled')
        images.OUT.mkdir(exist_ok=True, parents=True)
        root = Path(tempfile.mkdtemp(prefix='cpu-' if cpu else 'native-', dir=images.OUT))
        env[PREFIX+'LAB'] = str(root)
        print('CVG1 lab', root, flush=True)
        mode = 'CPU-Testworker' if worker is not None else 'CPU-Transport' if cpu else 'GPU-Worker'
        if vdrs:
            mode = 'GPU-Worker · vDRS'
        with single.qemu['VMPreview'](f'Allgemein · CVG1 · Debian/KVM · {mode}') as preview:
            preview.step(f'Ein nativer Gast · {mode} und Linux starten')
            try:
                proof = supervise(executable, env, cancelled, preview, cpu=cpu, worker=worker)
                if cancelled():
                    raise RuntimeError('Cancelled')
                if cpu:
                    status = report_cpu(root, executable, require_ack=worker is not None and executable[2] == NET_HV)
                else:
                    record = json.dumps(proof, sort_keys=True, separators=(',', ':'))
                    with (root/('vdrs.json' if vdrs else 'hardware.json')).open('x', encoding='ascii') as stream:
                        stream.write(record + '\n')
            except FinalSnapshotError as exc:
                print('PCI_ACKNOWLEDGE_VERIFIED', flush=True)
                print(str(exc), flush=True)
                preview.finish(False, 'CVG1 · PCI_ACKNOWLEDGE_VERIFIED · ' + str(exc))
                raise
            except BaseException:
                code = None
                try:
                    code = images.driver_failure((root/'com1.raw').read_bytes(), diagnostic)
                except OSError:
                    pass
                message = 'CVG1 abgebrochen oder Nachweis unvollständig'
                if code:
                    message = 'CVG1 · ' + code
                    print('CVG1 failed', code, flush=True)
                if cpu:
                    message += ' · ' + report_cpu(root, executable)
                preview.finish(False, message)
                raise
            if cpu:
                if worker is not None:
                    preview.finish(True, 'CPU-Testworker · Challenge, zwei Frames und Freigabe bestätigt · ' + status)
                    print('KVM CVG1 CPU worker only, 1 guest, 2 frames, 3 deliveries, worker released.')
                    return
                preview.finish(True, 'Nur CPU-Gasttransport · Challenge, zwei Frames und EOF · ' + status)
                print('KVM CVG1 CPU transport only, 1 guest, challenge, 2 frames, EOF.')
                return
            preview.finish(True, 'CVG1 · zwei Frames und Worker-Freigabe bestätigt')
    print('CVG1 vDRS' if vdrs else 'CVG1 hardware', record, flush=True)
    print('KVM CVG1 passed, 1 guest, 2 frames, 3 deliveries, worker released.')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', required=True, type=Path)
    parser.add_argument('--authorized-kvm', required=True, action='store_true',
                        help='Only after explicit hardware and lab approval')
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--cpu-transport', action='store_true', help='KVM guest transport only, no renderer')
    mode.add_argument('--cpu-worker', type=Path, help='Pinned external CPU test worker, QZTcii10-phase only')
    mode.add_argument('--gpu-worker', action='store_true', help='Requires separate explicit GPU approval')
    parser.add_argument('--vdrs', action='store_true',
                        help='With --gpu-worker only. Requires dynamic worker and no PERCENT or LIMIT_BYTES')
    parser.add_argument('--driver-diagnostic', choices=DIAGNOSTICS, help='Pinned CPU diagnostic initramfs')
    args = parser.parse_args()
    if args.vdrs and not args.gpu_worker:
        parser.error('--vdrs requires --gpu-worker')
    if args.cpu_worker is not None and args.driver_diagnostic not in (None, images.PID1_DRIVER):
        parser.error('CPU worker requires QZTcii10-phase')
    if args.driver_diagnostic and not (args.cpu_transport or args.cpu_worker):
        parser.error('Driver diagnostic requires CPU transport')
    # Linux process-local subreaper adopts the worker when libtest aborts.
    if ctypes.CDLL(None).prctl(36, 1, 0, 0, 0) != 0:
        raise SystemExit('Cannot supervise worker. No guest started.')
    aborted = []
    for sig in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
        signal.signal(sig, lambda number, frame: aborted.append(number))
    try:
        run(args.binary, lambda: bool(aborted), cpu=args.cpu_transport, diagnostic=args.driver_diagnostic,
            cpu_worker=args.cpu_worker, vdrs=args.vdrs)
    except BinaryMismatch as exc:
        raise SystemExit(f'CVG1 diagnostic binary rejected ({exc}). No guest started.') from None
    except (OSError, ValueError, RuntimeError):
        raise SystemExit('CVG1 failed or interrupted. Check authorized inputs and private COM1 capture.') from None


if __name__ == '__main__':
    main()
