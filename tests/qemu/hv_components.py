"""One paused native VM, two vCPUs. No storage daemon or GPU worker."""
import argparse
from contextlib import contextmanager
import hashlib
import os
from pathlib import Path
import re
import signal
import subprocess
import sys

import single

TEST = 'backend::kvm::register_state::tests::kvm_paused_components_roundtrip'
TARGET = 'KVM RAM frame target UUID verified'
READBACK = 'KVM RAM frame register readback verified'
CPU = re.compile(r'vCPU ([01]) initial APIC ([0-9]{1,10}) TSC ([0-9]{1,10}) kHz, ([0-9]{1,6}) CPUID entries')
PANIC = re.compile(rb"^thread '" + re.escape(TEST.encode()) +
                   rb"'(?: \([0-9]+\))? panicked at (?:[^\r\n]*/)?src/backend/kvm/register_state\.rs:"
                   rb"([1-9][0-9]{0,5}):[0-9]+:\r?$", re.M)


class Failure(ValueError):
    """Only locally defined codes may cross the CLI or preview boundary."""


# Only the Debug shapes of RegisterError in backend/kvm/register_state.rs.
# Never interpolate the payload, ioctl operation, registry reason or errno.
REGISTER_ERRORS = {
    'NotPaused': rb'NotPaused',
    'Topology': rb'Topology',
    'DestinationUsed': rb'DestinationUsed',
    'Version': rb'Version',
    'Generation': rb'Generation',
    'Incompatible': rb'Incompatible',
    'Malformed': rb'Malformed',
    'Registry': rb'Registry\((?:InvalidHandle|StaleGeneration|Busy)\)',
    'IncompleteExit': rb'IncompleteExit\([0-9]{1,10}\)',
    'DebugCapability': rb'DebugCapability\(-?[0-9]{1,19}\)',
    'Readback': rb'Readback\([0-9]{1,10}\)',
    'Ioctl': rb'Ioctl \{ cpu: [0-9]{1,10}, operation: "[^"\r\n]+", rc: -?[0-9]{1,19} \}',
}
UNWRAP = b'called `Result::unwrap()` on an `Err` value: '


def test_failure(stderr):
    data = stderr or b''
    panic = PANIC.search(data)
    if not panic or data.count(b'panicked at ') != 1:
        return Failure('UNIT_TEST_FAILED')
    label = 'UNIT_TEST_FAILED register_state.rs:' + panic[1].decode('ascii')
    # Only the immediate panic message belongs to this location.
    message = data[panic.end():].partition(b'\n')[2].partition(b'\n')[0].removesuffix(b'\r')
    if message.startswith(UNWRAP):
        for name, pattern in REGISTER_ERRORS.items():
            if re.fullmatch(pattern, message[len(UNWRAP):]):
                return Failure(label + ' RegisterError::' + name)
    return Failure(label)


def evidence(out, err):
    if (out.splitlines().count('running 1 test') != 1 or out.count('test result:') != 1
            or out.splitlines().count(f'test {TEST} ... ok') != 1
            or not re.search(r'^test result: ok\. 1 passed; 0 failed; 0 ignored;', out, re.M)):
        raise Failure('PARSER_ERROR')
    lines = [line for line in err.splitlines() if line.startswith('vCPU ')]
    matches = [CPU.fullmatch(line) for line in lines]
    if not all(matches) or len(lines) > 2:
        raise Failure('PARSER_ERROR')
    if len(lines) < 2:
        raise Failure('CPU_LINES_MISSING')
    cpus = [tuple(map(int, match.groups())) for match in matches]
    if ({(i, apic) for i, apic, _, _ in cpus} != {(0, 0), (1, 1)}
            or cpus[0][2] != cpus[1][2]  # CpuProfile::checked requires a common TSC rate.
            or any(tsc <= 0 or entries <= 0 for _, _, tsc, entries in cpus)):
        raise Failure('CPU_PROFILE_MISMATCH')
    # A fixture string in the binary alone cannot attest to a completed import.
    if READBACK not in err and READBACK not in out:
        raise Failure('REGISTER_READBACK_MISSING')
    if (READBACK in out or err.count(READBACK) != 1
            or not re.search(r'^' + re.escape(READBACK) + r'\n', err, re.M)
            or err.index(READBACK) < err.rindex('vCPU ')):
        raise Failure('REGISTER_READBACK_INVALID')
    if TARGET not in err and TARGET not in out:
        raise Failure('TARGET_UUID_MISSING')
    if (TARGET in out or err.count(TARGET) != 1
            or not re.search(r'^' + re.escape(TARGET) + r'\n', err, re.M)
            or not err.rindex('vCPU ') < err.index(TARGET) < err.index(READBACK)):
        raise Failure('TARGET_UUID_INVALID')
    return cpus


def execute(fd):
    try:
        result = subprocess.run([f'/proc/self/fd/{fd}', '--exact', TEST, '--ignored',
                                 '--nocapture', '--test-threads=1', '--color=never'],
                                pass_fds=(fd,), stdin=subprocess.DEVNULL, capture_output=True,
                                timeout=90, check=True)
    except subprocess.TimeoutExpired:
        raise Failure('TIMEOUT') from None
    except subprocess.CalledProcessError as exc:
        raise test_failure(exc.stderr) from None
    except (OSError, subprocess.SubprocessError):
        raise Failure('PROCESS_START_FAILED') from None
    try:
        return evidence(result.stdout.decode(), result.stderr.decode())
    except UnicodeError:
        raise Failure('PARSER_ERROR') from None


@contextmanager
def checked_binary(binary, digest):
    try:
        stream = binary.open('rb')
    except OSError:
        raise Failure('PROCESS_START_FAILED') from None
    with stream:
        if not os.access(binary, os.X_OK):
            raise Failure('PROCESS_START_FAILED')
        checksum = hashlib.sha256()
        missing = {READBACK.encode(), TARGET.encode()}
        overlap = max(map(len, missing)) - 1
        tail = b''
        while block := stream.read(1024 * 1024):
            checksum.update(block)
            if missing:
                window = tail + block
                missing = {marker for marker in missing if marker not in window}
                tail = block[-overlap:]
        if checksum.hexdigest() != digest:
            raise Failure('BINARY_MISMATCH')
        if READBACK.encode() in missing:
            raise Failure('BINARY_READBACK_MARKER_MISSING')
        if TARGET.encode() in missing:
            raise Failure('BINARY_TARGET_UUID_MARKER_MISSING')
        yield stream.fileno()


def run(binary, digest):
    with single.reservation('Allgemein', single.qemu['LOCK']), checked_binary(binary, digest) as fd:
        single.accelerator('kvm')
        with single.qemu['VMPreview']('Allgemein · KVM-Komponenten') as view:
            view.step('Pausierter Gast · Register und RAM prüfen')
            try:
                cpus = execute(fd)
            except Failure as exc:
                view.finish(False, str(exc))
                raise
            view.finish(True, 'Ziel-UUID und Registerimport auf beiden vCPUs bestätigt')
    for cpu, apic, tsc, entries in cpus:
        print(f'vCPU {cpu} initial APIC {apic} TSC {tsc} kHz, {entries} CPUID entries', flush=True)
    print(TARGET, file=sys.stderr)
    print(READBACK, file=sys.stderr)
    print('verified_register_import_target=true')
    print('verified_register_import=true')


def cli():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--authorized-kvm', action='store_true')
    mode.add_argument('--check-binary', action='store_true', help='Offline digest and marker check only')
    parser.add_argument('--binary', type=Path, required=True)
    parser.add_argument('--sha256', required=True)
    args = parser.parse_args()
    try:
        if args.check_binary:
            with checked_binary(args.binary, args.sha256):
                print('BINARY_TARGET_UUID_MARKER_PRESENT')
                print('BINARY_READBACK_MARKER_PRESENT')
            return
        for sig in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
            signal.signal(sig, single.interrupt)
        run(args.binary, args.sha256)
    except Failure as exc:
        raise SystemExit(str(exc)) from None
    except (OSError, ValueError):
        raise SystemExit('LAB_IO_FAILED') from None


if __name__ == '__main__':
    cli()
