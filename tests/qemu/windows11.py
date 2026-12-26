"""Offline Windows 11 demo disk observation. No installation, input or migration."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
from contextlib import ExitStack

from lab import qemu

FIRMWARE = Path('/usr/share/qemu/firmware/40-edk2-x86_64-secure-enrolled.json')
MIN_SIZE = 64 * 1024**3


def firmware(descriptor):
    data = json.loads(descriptor.read_text())
    mapping = data['mapping']
    if ('uefi' not in data['interface-types'] or mapping['device'] != 'flash'
            or not {'secure-boot', 'enrolled-keys'} <= set(data['features'])
            or not any(t['architecture'] == 'x86_64' and 'pc-q35-*' in t['machines']
                       for t in data['targets'])):
        raise ValueError('UEFI für x86_64/Q35 mit Secure Boot und hinterlegten Schlüsseln fehlt')
    files = []
    for key in ('executable', 'nvram-template'):
        entry = mapping[key]
        path = Path(entry['filename']).resolve(strict=True)
        if entry['format'] != 'raw' or not path.is_file() or not os.access(path, os.R_OK):
            raise ValueError(f'Kein lesbares OVMF-Flash-Abbild für {key}')
        files.append(path)
    code, nvram = files
    if (code.stat().st_size + nvram.stat().st_size != 4 * 1024**2
            or b'Microsoft' not in nvram.read_bytes()):
        raise ValueError('OVMF-4M-Paar mit Microsoft-Schlüsselvorlage erforderlich')
    return code, nvram


def inspect_image(path):
    if path is None:
        raise ValueError('Kein Medium angegeben. --image erwartet eine bereitgestellte Systemdisk')
    path = path.resolve(strict=True)
    if not path.is_file():
        raise ValueError('Nur reguläre Dateien, keine Geräte oder Verzeichnisse')
    fmt = {'.qcow2': 'qcow2', '.vhdx': 'vhdx', '.raw': 'raw'}.get(path.suffix.lower())
    if not fmt:
        raise ValueError('Vorinstallierte .qcow2-, .vhdx- oder .raw-Disk erwartet, kein Installations-ISO')
    # Reject indirect qcow2 references before asking qemu-img to open the image.
    with path.open('rb') as f:
        header = f.read(104)
    if fmt == 'qcow2':
        if len(header) < 104 or header[:4] != b'QFI\xfb':
            raise ValueError('Ungültiger qcow2-Header')
        if any(header[8:20]) or (header[4:8] == b'\0\0\0\3' and header[79] & 4):
            raise ValueError('Keine Backing- oder externen Datendateien zugelassen')
    if fmt == 'vhdx' and not header.startswith(b'vhdxfile'):
        raise ValueError('Ungültiger VHDX-Header')
    info = json.loads(subprocess.check_output(
        ['qemu-img', 'info', '-f', fmt, '--output=json', str(path)], timeout=15))
    if info.get('backing-filename') or info.get('encrypted') or info.get('format') != fmt:
        raise ValueError('Eigenständiges, unverschlüsseltes Disk-Abbild erforderlich')
    if info['virtual-size'] < MIN_SIZE:
        raise ValueError('Virtuelle Disk kleiner als 64 GiB')
    return path, fmt


def tpm_support():
    if not shutil.which('swtpm'):
        raise ValueError('swtpm fehlt. Kein Zugriff auf das Host-TPM vorgesehen')
    caps = json.loads(subprocess.check_output(
        ['swtpm', 'socket', '--tpm2', '--print-capabilities'], timeout=10))
    if 'tpm-2.0' not in caps['features']:
        raise ValueError('swtpm meldet keine TPM-2.0-Unterstützung')
    return 'TPM 2.0'


def preflight(args):
    errors = []
    checks = {}
    for program in ('qemu-system-x86_64', 'qemu-img'):
        if not shutil.which(program):
            errors.append(f'{program} fehlt')
    if not os.access('/dev/kvm', os.R_OK | os.W_OK):
        errors.append('/dev/kvm fehlt oder ist nicht zugänglich')
    for key, check in [('Firmware', lambda: firmware(args.firmware)), ('TPM', tpm_support),
                       ('Image', lambda: inspect_image(args.image))]:
        try:
            checks[key] = check()
        except (OSError, ValueError, TypeError, KeyError, subprocess.SubprocessError) as exc:
            errors.append(f'{key}: {exc}')
    return checks, errors


def start_tpm(stack, root):
    state = root / 'tpm'
    state.mkdir(mode=0o700)
    ctrl = root / 'tpm.sock'
    proc = subprocess.Popen(['swtpm', 'socket', '--tpm2', '--terminate',
                             '--tpmstate', f'dir={state}', '--ctrl', f'type=unixio,path={ctrl}'])
    stack.callback(qemu['stop'], proc)
    for _ in range(100):
        if proc.poll() is not None:
            raise RuntimeError(f'swtpm vorzeitig beendet (Exit {proc.returncode})')
        if ctrl.is_socket():
            return ctrl
        time.sleep(.05)
    raise TimeoutError('swtpm hat keinen privaten Steuer-Socket angelegt')


def observe(checks, seconds):
    image, fmt = checks['Image']
    code, nvram = checks['Firmware']
    with tempfile.TemporaryDirectory(dir='/tmp') as tmp, ExitStack() as stack:
        root = Path(tmp)
        disk = root / 'windows.qcow2'
        qemu['overlay'](image, disk, fmt)
        (root / 'code.fd').symlink_to(code)
        shutil.copyfile(nvram, root / 'vars.fd')
        ctrl = start_tpm(stack, root)
        options = ['-machine', 'q35,smm=on', '-smp', '2,cores=2,threads=1,sockets=1',
                   '-global', 'driver=cfi.pflash01,property=secure,value=on',
                   '-drive', f'if=pflash,unit=0,format=raw,readonly=on,file={root}/code.fd',
                   '-drive', f'if=pflash,unit=1,format=raw,file={root}/vars.fd',
                   '-chardev', f'socket,id=tpmchar,path={ctrl}',
                   '-tpmdev', 'emulator,id=tpm0,chardev=tpmchar',
                   '-device', 'tpm-crb,tpmdev=tpm0', '-no-reboot']
        vm, _ = qemu['node'](stack, disk, 'kvm', 'Windows 11 · Demo', options,
                             memory=4096, sata=True)
        vm.preview.step('QEMU läuft · Windows-Start visuell prüfen')
        tpms = qemu['command'](vm, 'query-tpm')
        if not any(t['model'] == 'tpm-crb' and t['id'] == 'tpm0' for t in tpms):
            raise RuntimeError('QMP bestätigt kein TPM-CRB')
        frame = qemu['ROOT'] / (vm.preview.key + '.png')
        end = time.monotonic() + seconds
        while True:
            if not qemu['command'](vm, 'query-status')['running']:
                raise RuntimeError('QEMU läuft nicht mehr')
            remaining = end - time.monotonic()
            if remaining <= 0:
                break
            time.sleep(min(1, remaining))
        if not frame.is_file() or not frame.stat().st_size:
            raise RuntimeError('Keine Live-Vorschau empfangen')
        vm.preview.step('Beobachtung beendet · Windows-Start nicht automatisch bestätigt')
        print('QEMU lief mit TPM-CRB und Vorschau. Windows-Start und Migration nicht bestätigt.')


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--image', type=Path, help='Eigene Windows-11-Demo-Systemdisk')
    parser.add_argument('--firmware', type=Path, default=FIRMWARE, help='QEMU-OVMF-Deskriptor')
    parser.add_argument('--dry-run', action='store_true', help='Nur Voraussetzungen prüfen')
    parser.add_argument('--seconds', default=30, type=int, help='Beobachtung für 5 bis 120 Sekunden')
    args = parser.parse_args(argv)
    if not 5 <= args.seconds <= 120:
        parser.error('--seconds muss zwischen 5 und 120 liegen')
    if not args.dry_run and not args.image:
        parser.error('Kein Windows-Medium. --image angeben oder --dry-run verwenden')
    with ExitStack() as stack:
        if not args.dry_run:
            stack.enter_context(qemu['cluster_lock']())
        checks, errors = preflight(args)
        for key in checks:
            print(key, 'geprüft')
        for error in errors:
            print('Start blockiert:', error)
        if args.dry_run:
            print('Dry-Run: KVM/Q35, 2 vCPUs, 4096 MiB, SATA-Overlay, UEFI/SMM, TPM 2.0, kein Netz.')
            print('Kein Gast, kein TPM-Dienst, keine Änderungen am Image.')
            return 0
        if errors:
            return 2
        try:
            observe(checks, args.seconds)
        except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as exc:
            print('Windows-Demolauf abgebrochen:', exc, file=sys.stderr)
            return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
