"""Offline-only assembly and serial evidence checks for the native CVG1 guest."""
import argparse
import hashlib
from pathlib import Path
import stat
import subprocess

REPO = Path(__file__).resolve().parents[2]
ROOT = REPO / 'dist/qa-2149/dist/iso-build/rootfs-coresan'
K = '6.1.0-50-amd64'
OUT = REPO / 'dist/qemu-lab/QEMU'
REOPEN = 'cvg1-reopen-nnMjGgdz'
PROBE_DRIVER = 'fXwOR6Ga'
PCI_DRIVER = PROBE_DRIVER + '-pci'
BAR_DRIVER = PROBE_DRIVER + '-bar'
CHILD_DRIVER = PROBE_DRIVER + '-child'
ERRNO_DRIVER = PROBE_DRIVER + '-errno'
RESERVATION_DRIVER = PROBE_DRIVER + '-reservation'
AHCI_DRIVER = PROBE_DRIVER + '-ahci'
IOMEM_DRIVER = PROBE_DRIVER + '-iomem'
PHASE_DRIVER = PROBE_DRIVER + '-phase'
PID1_DRIVER = 'QZTcii10-phase'
IRQ_DRIVER = 'QZTcii10-irq'
PID1_VARIANTS = (PID1_DRIVER, IRQ_DRIVER)
PHASE_CODES = ('ENABLE', 'BAR0', 'AFTER_BAR', 'REGISTER', 'UNKNOWN')
RESERVATION_CODES = ('PCI_BAR0_RESERVE_FAILED', 'PCI_RESERVATION_UNCONFIRMED')
IOMEM_CODES = ('EXACT', 'FOREIGN', 'NOT_VISIBLE', 'UNKNOWN')
PCI_ERRORS = ('EINVAL', 'ENOMEM', 'EBUSY', 'ENODEV', 'EIO', 'unknown')
DRIVERS = {
    PID1_DRIVER: 'd6f7832f08b81372a089538a59718a2476222beac51ed6486454aef7e973ca00',
    PROBE_DRIVER: '820cedb55e8af6b25322ce4a3a3fa80583c72ad6bae92b8b1d455fb50bb94b57',
    'nnMjGgdz': '47aee04f36605039bcab9dd14267a489040e9bd5bb1786d9e7b8c04bc0a4e87e',
    'wOh9Rmcz': 'ab2163adea0cebf71bc5570157750614e967309cbfe300556bf8ab0f96fcdc9f',
}
DRIVERS[IRQ_DRIVER] = DRIVERS[PID1_DRIVER]
for variant in (PCI_DRIVER, BAR_DRIVER, CHILD_DRIVER, ERRNO_DRIVER, RESERVATION_DRIVER, AHCI_DRIVER, IOMEM_DRIVER, PHASE_DRIVER):
    DRIVERS[variant] = DRIVERS[PROBE_DRIVER]
DRIVER_CODES = ('pci_module_missing', 'pci_unregistered', 'pci_unbound', 'pci_probe_failed',
                'pci_link_broken', 'pci_link_unreadable', 'pci_other_driver', 'pci_binding_changed',
                'driver_script', 'virtio_gpu_conflict', 'pci_missing', 'pci_unreadable',
                'pci_ambiguous', 'pci_driver', 'virtio_missing', 'virtio_ambiguous',
                'virtio_driver', 'device_node')
MODULES = ('virtio', 'virtio_ring', 'virtio_pci_legacy_dev', 'virtio_pci_modern_dev', 'virtio_pci')
DRIVER_CODES += tuple(stage + '_bar_' + state
                      for stage in ('pci_probe_failed', 'pci_unbound')
                      for state in ('unknown', 'missing', 'invalid', 'unassigned', 'assigned'))
DRIVER_CODES += tuple(f'{stage}_{child}_{registration}'
                      for stage in ('pci_probe_failed_bar_assigned', 'pci_unbound_bar_assigned',
                                    'virtio_missing', 'virtio_ambiguous', 'virtio_driver')
                      for child in ('none', 'gpu', 'other', 'unknown', 'many')
                      for registration in ('reg', 'noreg', 'regunknown'))
LOAD_CODES = tuple('load_' + module for module in (*MODULES, 'corevm_cvg1'))
EXPECTED = (f'CVG1 BEGIN {K}', 'CVG1 verified frame=0 bytes=16384',
            'CVG1 verified frame=1 bytes=16384', 'CVG1 PASS')


PROBE_CODES = ('not_called', 'bound', 'pending', 'no_parent', 'pci_id', 'feature23',
               'version1', 'status', 'null_block', 'invalid_block', 'memory', 'queue_einval',
               'queue_enoent', 'queue_enomem', 'queue_enospc', 'queue_ebusy', 'queue_enodev',
               'queue_other', 'misc_register', 'unknown')


PID1_CODES = ('no_result', *PROBE_CODES[1:], 'unavailable')


def driver_failure(data, diagnostic=None):
    """Return only an allowlisted pre-BEGIN failure, never guest text."""
    lines = data.replace(b'\r\n', b'\n').split(b'\n')
    records = [line for line in lines if b'CVG1' in line]
    if len(records) != 1 or lines[-1] == records[0]:
        return None
    for code in LOAD_CODES:
        if records[0] == b'CVG1 FAIL ' + code.encode():
            return code
    record, separator, label = records[0].partition(b'_errno_')
    suffix = ''
    if separator:
        if not record.startswith(b'CVG1 FAIL pci_probe_failed'):
            return None
        allowed = PCI_ERRORS + tuple('EBUSY_' + code for code in RESERVATION_CODES)
        allowed += tuple('EBUSY_PHASE_' + code for code in PHASE_CODES)
        if diagnostic == IRQ_DRIVER:
            allowed += ('EBUSY_PHASE_ENABLE_IRQ_GSI_FAILED', 'EBUSY_PHASE_ENABLE_IRQ_UNCONFIRMED')
        if record.startswith(b'CVG1 FAIL pci_probe_failed_bar_assigned_'):
            allowed += tuple('EBUSY_' + r + '_IOMEM_' + c for r in RESERVATION_CODES for c in IOMEM_CODES)
        name = next((name for name in allowed if label == name.encode()), None)
        if name is None:
            return None
        suffix = '_errno_' + name
    for stage in DRIVER_CODES:
        prefix = b'CVG1 FAIL ' + stage.encode()
        if record == prefix:
            return stage + suffix
        for reason in (PID1_CODES if diagnostic in PID1_VARIANTS else PROBE_CODES):
            if record == prefix + b'_probe_' + reason.encode():
                return stage + '_probe_' + reason + suffix
    return None


def check_serial(data):
    # One fresh COM1 capture. Never search for substrings in host test logs.
    if b'Kernel panic' in data or any(len(line) > 8192 for line in data.split(b'\n')):
        raise ValueError('Invalid native guest console')
    lines = data.replace(b'\r\n', b'\n').split(b'\n')
    records = [i for i, line in enumerate(lines) if b'CVG1' in line]
    if len(records) != len(EXPECTED):
        raise ValueError('Missing or extra CVG1 records')
    start = records[0]
    end = start + len(EXPECTED)
    if end >= len(lines) or lines[start:end] != [s.encode() for s in EXPECTED]:
        raise ValueError('Incomplete or inconsistent CVG1 guest response')


def newc(files):
    # Encode device metadata directly. Never create special files on the host.
    buf = bytearray()

    def add(name, mode, payload=b'', major=0, minor=0):
        nonlocal ino
        ino += 1
        path = name.encode() + b'\0'
        fields = (ino, mode, 0, 0, 2 if stat.S_ISDIR(mode) else 1, 0,
                  len(payload), 0, 0, major, minor, len(path), 0)
        buf.extend(b'070701' + b''.join(b'%08x' % n for n in fields))
        for part in (path, payload):
            buf.extend(part)
            buf.extend(bytes(-len(buf) % 4))

    ino = 0
    for name in ('bin', 'dev', 'proc', 'sys', 'lib', 'lib64', 'guest'):
        add(name, stat.S_IFDIR | 0o755)
    add('dev/console', stat.S_IFCHR | 0o600, major=5, minor=1)
    add('dev/null', stat.S_IFCHR | 0o666, major=1, minor=3)
    for name, data in sorted(files.items()):
        add(name, stat.S_IFREG | (0o444 if name.endswith(('.ko', 'SHA256SUMS')) else 0o755), data)
    add('TRAILER!!!', 0)
    buf.extend(bytes(-len(buf) % 512))
    return buf


def sha(data):
    return hashlib.sha256(data).hexdigest()


def quiet_loader(init):
    # Keep historical archives byte-identical. Loader errors precede probe_code.
    original = b'"$bb" insmod "./$module.ko" || fail "$module"'
    if init.count(original) != 1:
        raise ValueError('Missing guest module loader')
    return init.replace(original, b'"$bb" insmod "./$module.ko" >/dev/null 2>&1 || fail "load_$module"')


def assemble(guest, reopen=False, diagnostic=None, *, rootfs=ROOT):
    kernel = (rootfs / 'boot' / ('vmlinuz-' + K)).read_bytes()
    version = 0x200 + int.from_bytes(kernel[0x20e:0x210], 'little')
    if kernel[0x202:0x206] != b'HdrS' or not kernel[version:].startswith(K.encode() + b' '):
        raise ValueError('Unexpected bzImage release')
    config = (rootfs / 'boot' / ('config-' + K)).read_text().splitlines()
    if 'CONFIG_VIRTIO_PCI=m' not in config or 'CONFIG_DRM_VIRTIO_GPU=m' not in config or 'CONFIG_MODULE_SIG_FORCE=y' in config:
        raise ValueError('Incompatible guest kernel config')
    lib = rootfs / 'usr/lib/x86_64-linux-gnu'
    files = {'init': Path(__file__).with_name('cvg1-init.sh').read_bytes(),
             'bin/busybox': Path('/usr/bin/busybox').read_bytes(),
             'bin/bash': (rootfs / 'usr/bin/bash').read_bytes(),
             'lib64/ld-linux-x86-64.so.2': (lib / 'ld-linux-x86-64.so.2').read_bytes(),
             'lib/libtinfo.so.6': (lib / 'libtinfo.so.6').read_bytes(),
             'lib/libc.so.6': (lib / 'libc.so.6').read_bytes()}
    hook = b'# DRIVER_CHECK\n'
    if files['init'].count(hook) != 1:
        raise ValueError('Missing init driver hook')
    # Both guests use the same probe sequence. Preserve qa-0014's original filter.
    reservation_filter = 'cvg1-reservation-v1.awk'
    # Keep the original module pin even when sharing an older hook sequence.
    revision = diagnostic or ('nnMjGgdz' if reopen else None)
    phase = diagnostic == PHASE_DRIVER or diagnostic in PID1_VARIANTS
    if phase:
        required = ('CONFIG_KPROBES=y', 'CONFIG_KRETPROBES=y', 'CONFIG_KPROBE_EVENTS=y', 'CONFIG_TRACING=y')
        if not set(required).issubset(config):
            raise ValueError('Missing guest trace diagnostics')
        diagnostic = ERRNO_DRIVER
    iomem = diagnostic == IOMEM_DRIVER
    if diagnostic == AHCI_DRIVER or iomem:
        reservation_filter = 'cvg1-reservation.awk'
        diagnostic = RESERVATION_DRIVER
    binding = b''
    if diagnostic or reopen:
        script = 'cvg1-driver.sh' if diagnostic else 'cvg1-driver-v1.sh'
        files['guest/cvg1-driver.sh'] = Path(__file__).with_name(script).read_bytes()
        if diagnostic:
            binding = b'. ./cvg1-driver.sh 2>/dev/null || fail driver_script\n'
            binding += b'check_driver /sys /dev 2>/dev/null || '
            if diagnostic in (PROBE_DRIVER, PCI_DRIVER, BAR_DRIVER, CHILD_DRIVER, ERRNO_DRIVER, RESERVATION_DRIVER):
                probe = 'cvg1-probe-pid1.sh' if revision in PID1_VARIANTS else 'cvg1-probe.sh'
                files['guest/cvg1-driver.sh'] += Path(__file__).with_name(probe).read_bytes()
                binding += b'{ '
                if diagnostic in (PCI_DRIVER, BAR_DRIVER, CHILD_DRIVER, ERRNO_DRIVER, RESERVATION_DRIVER):
                    errno = diagnostic in (ERRNO_DRIVER, RESERVATION_DRIVER)
                    pci = 'cvg1-pci.sh' if errno else 'cvg1-pci-v1.sh'
                    files['guest/cvg1-driver.sh'] += Path(__file__).with_name(pci).read_bytes()
                    if diagnostic == RESERVATION_DRIVER:
                        files['guest/cvg1-reservation.awk'] = Path(__file__).with_name(reservation_filter).read_bytes()
                        files['guest/cvg1-driver.sh'] += Path(__file__).with_name('cvg1-reservation.sh').read_bytes()
                        binding += b'pci_with_reservation 2>/dev/null; '
                    elif revision == IRQ_DRIVER:
                        files['guest/cvg1-irq.awk'] = Path(__file__).with_name('cvg1-irq.awk').read_bytes()
                        files['guest/cvg1-driver.sh'] += Path(__file__).with_name('cvg1-irq.sh').read_bytes()
                        binding += b'pci_with_irq 2>/dev/null; '
                    else:
                        binding += b'pci_reason 2>/dev/null; '
                if diagnostic in (BAR_DRIVER, CHILD_DRIVER, ERRNO_DRIVER, RESERVATION_DRIVER):
                    files['guest/cvg1-driver.sh'] += Path(__file__).with_name('cvg1-bar.sh').read_bytes()
                    binding += b'bar_reason 2>/dev/null; '
                    files['init'] = quiet_loader(files['init'])
                if diagnostic in (CHILD_DRIVER, ERRNO_DRIVER, RESERVATION_DRIVER):
                    files['guest/cvg1-driver.sh'] += Path(__file__).with_name('cvg1-child.sh').read_bytes()
                    binding += b'child_reason 2>/dev/null; '
                binding += b'probe_reason /sys 2>/dev/null; '
                if diagnostic in (ERRNO_DRIVER, RESERVATION_DRIVER):
                    binding += b'append_pci_errno; '
                if phase:
                    files['guest/cvg1-phase.sh'] = Path(__file__).with_name('cvg1-phase.sh').read_bytes()
                    files['guest/cvg1-phase.awk'] = Path(__file__).with_name('cvg1-phase.awk').read_bytes()
                    loader = b'    "$bb" insmod "./$module.ko" >/dev/null 2>&1 || fail "load_$module"'
                    if files['init'].count(loader) != 1:
                        raise ValueError('Missing first PCI load')
                    files['init'] = files['init'].replace(loader, b'''    if [ "$module" = virtio_pci ]; then
        . ./cvg1-phase.sh 2>/dev/null || fail driver_script
        phase_start >/dev/null 2>&1 && phase_ready=1
        "$bb" insmod "./$module.ko" >/dev/null 2>&1 &
        loader=$!
        wait "$loader"
        loaded=$?
        phase_stop >/dev/null 2>&1
        [ "$loaded" = 0 ] || fail "load_$module"
        continue
    fi
''' + loader)
                    binding += b'append_phase; '
                    if revision == IRQ_DRIVER:
                        binding += b'append_irq; '
                if diagnostic == RESERVATION_DRIVER:
                    binding += b'append_reservation; '
                    if iomem:
                        files['guest/cvg1-iomem.awk'] = Path(__file__).with_name('cvg1-iomem.awk').read_bytes()
                        files['guest/cvg1-driver.sh'] += Path(__file__).with_name('cvg1-iomem.sh').read_bytes()
                        binding += b'append_iomem /proc/iomem 2>/dev/null; '
                binding += b'fail "$driver_error"; }\n'
            else:
                binding += b'fail "$driver_error"\n'
        else:
            binding = b'. ./cvg1-driver.sh || fail driver\ncheck_driver /sys /dev || fail driver\n'
    files['init'] = files['init'].replace(hook, binding)
    sums = (guest / 'SHA256SUMS').read_bytes()
    names = ('corevm_cvg1.ko', 'cvg1-test', 'guest-test.sh')
    for name in names:
        files['guest/' + name] = (guest / name).read_bytes()
    if revision and sha(files['guest/corevm_cvg1.ko']) != DRIVERS[revision]:
        raise ValueError('Unexpected guest driver')
    if sums != ''.join(sha(files['guest/' + name]) + '  ' + name + '\n' for name in names).encode():
        raise ValueError('GPU artifact checksum mismatch')
    files['guest/SHA256SUMS'] = sums
    if files['guest/guest-test.sh'] != (REPO / 'apps/vmm-vgpu/guest/guest-test.sh').read_bytes():
        raise ValueError('Guest script mismatch')
    for exe in (Path('/usr/bin/busybox'), guest / 'cvg1-test'):
        if b'INTERP' in subprocess.check_output(['readelf', '-lW', exe]):
            raise ValueError('Static binary required')
    virtio = rootfs / 'usr/lib/modules' / K / 'kernel/drivers/virtio'
    loaded = set()
    magic = None
    for module in (*MODULES, 'corevm_cvg1'):
        path = (guest if module == 'corevm_cvg1' else virtio) / (module + '.ko')

        def field(key):
            return subprocess.check_output(['modinfo', '-F', key, path], text=True).strip()

        actual = field('vermagic')
        if (field('name') != module or not actual.startswith(K + ' ')
                or (magic and magic != actual) or not set(filter(None, field('depends').split(','))) <= loaded):
            raise ValueError('Incompatible guest module ' + module)
        magic = actual
        loaded.add(module)
        files.setdefault('guest/' + path.name, path.read_bytes())
    return kernel, newc(files)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--guest', type=Path, help='GPU build directory with SHA256SUMS')
    mode.add_argument('--serial', type=Path, help='Single native guest COM1 capture')
    parser.add_argument('--rootfs', type=Path, default=ROOT, help='Prepared Debian guest root tree')
    variant = parser.add_mutually_exclusive_group()
    variant.add_argument('--driver-diagnostic', choices=DRIVERS)
    variant.add_argument('--reopen', action='store_true', help='Build the isolated nnMjGgdz reopen variant')
    args = parser.parse_args()
    if args.serial:
        serial = args.serial.read_bytes()
        code = driver_failure(serial, args.driver_diagnostic)
        if code:
            raise ValueError('CVG1 failed: ' + code)
        check_serial(serial)
        print('Guest response complete. Native worker and cleanup require independent confirmation.')
        return
    kernel, archive = assemble(args.guest, args.reopen, args.driver_diagnostic, rootfs=args.rootfs)
    destination = OUT / REOPEN if args.reopen else OUT
    if args.driver_diagnostic:
        destination = OUT / ('cvg1-diagnostic-' + args.driver_diagnostic)
    destination.mkdir(parents=True, exist_ok=True)
    for name, data in [('cvg1-bzImage', kernel), ('cvg1-initramfs.cpio', archive)]:
        path = destination / name
        if not path.exists():
            with path.open('xb') as f:
                f.write(data)
        if path.read_bytes() != data:
            raise ValueError('Existing artifact differs: ' + name)
        print(sha(data), path)


if __name__ == '__main__':
    try:
        main()
    except (ValueError, OSError, subprocess.CalledProcessError) as exc:
        raise SystemExit(str(exc)) from None
