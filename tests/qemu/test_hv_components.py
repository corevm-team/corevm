"""Offline-only checks for the paused component test."""
import hashlib
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import MagicMock, call, patch

import hv_components as hv

OUT = f'running 1 test\ntest {hv.TEST} ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored;'
PROFILES = ''.join(f'vCPU {n} initial APIC {n} TSC 3450000 kHz, 14 CPUID entries\n' for n in (0, 1))

MARKER = 'KVM RAM frame register readback verified\n'
TARGET = 'KVM RAM frame target UUID verified\n'
ERR = PROFILES + TARGET + MARKER
BINARY = b'fixture' + MARKER.encode() + TARGET.encode()


class Components(unittest.TestCase):
    def test_cpu_measurements(self):
        self.assertEqual(len(hv.evidence(OUT, ERR)), 2)
        for text in ('', ERR * 2, ERR.replace('APIC 1', 'APIC 0'), ERR.replace('3450000', '0')):
            with self.assertRaises(ValueError):
                hv.evidence(OUT, text)
        with self.assertRaises(ValueError):
            hv.evidence(OUT.replace(hv.TEST, 'other'), ERR)

    def test_marker_requires_one_complete_stderr_line_after_profiles(self):
        for out, err in [(OUT + '\n' + MARKER, PROFILES), (OUT + '\n' + MARKER, ERR),
                         (OUT, MARKER + PROFILES), (OUT, ERR + MARKER), (OUT, ERR.rstrip()),
                         (OUT, PROFILES + 'secret ' + MARKER), (OUT, ERR.rstrip() + ' extra\n'),
                         (OUT, PROFILES + MARKER.replace('\n', '\r\n'))]:
            with self.assertRaisesRegex(hv.Failure, '^REGISTER_READBACK_INVALID$'):
                hv.evidence(out, err)
        with self.assertRaisesRegex(hv.Failure, '^REGISTER_READBACK_MISSING$'):
            hv.evidence(OUT, PROFILES)

    def test_target_uuid_required_once_before_readback(self):
        with self.assertRaisesRegex(hv.Failure, '^TARGET_UUID_MISSING$'):
            hv.evidence(OUT, PROFILES + MARKER)
        for out, err in [(OUT, PROFILES + MARKER + TARGET), (OUT, ERR + TARGET),
                         (OUT, TARGET + PROFILES + MARKER), (OUT + TARGET, PROFILES + MARKER),
                         (OUT + TARGET, ERR), (OUT, PROFILES + 'secret ' + TARGET + MARKER),
                         (OUT, PROFILES + TARGET.rstrip() + ' extra\n' + MARKER)]:
            with self.assertRaisesRegex(hv.Failure, '^TARGET_UUID_INVALID$'):
                hv.evidence(out, err)

    def test_preflight_cannot_claim_import_or_start_kvm(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(hv.single, 'accelerator') as kvm, \
                patch.object(hv, 'execute') as execute, patch('builtins.print') as output, \
                patch.dict(hv.single.qemu, LOCK=Path(tmp)/'cluster.lock', VMPreview=MagicMock()) as qemu:
            binary = Path(tmp)/'fake'
            binary.write_bytes(b'old')
            binary.chmod(0o700)
            args = ['hv_components.py', '--check-binary', '--binary', str(binary), '--sha256']
            digest = hashlib.sha256(b'old').hexdigest()
            with patch('sys.argv', args + [digest]), self.assertRaises(SystemExit) as exc:
                hv.cli()
            self.assertEqual(exc.exception.code, 'BINARY_READBACK_MARKER_MISSING')
            self.assertFalse(qemu['LOCK'].exists())
            with self.assertRaisesRegex(hv.Failure, '^BINARY_READBACK_MARKER_MISSING$'):
                hv.run(binary, digest)
            binary.write_bytes(MARKER.encode())
            digest = hashlib.sha256(MARKER.encode()).hexdigest()
            with patch('sys.argv', args + [digest]), self.assertRaises(SystemExit) as exc:
                hv.cli()
            self.assertEqual(exc.exception.code, 'BINARY_TARGET_UUID_MARKER_MISSING')
            with self.assertRaisesRegex(hv.Failure, '^BINARY_TARGET_UUID_MARKER_MISSING$'):
                hv.run(binary, digest)
            output.assert_not_called()
            # The marker may straddle a block boundary in the executable.
            data = bytes(1024 * 1024 - 10) + BINARY
            binary.write_bytes(data)
            with patch('sys.argv', args + [hashlib.sha256(data).hexdigest()]):
                hv.cli()
            self.assertEqual(output.call_args_list, [call('BINARY_TARGET_UUID_MARKER_PRESENT'),
                                                     call('BINARY_READBACK_MARKER_PRESENT')])
            execute.assert_not_called()
            kvm.assert_not_called()
            qemu['VMPreview'].assert_not_called()

    def test_isolated_mock(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(hv.single, 'accelerator') as kvm, \
                patch.dict(hv.single.qemu, LOCK=Path(tmp)/'cluster.lock', VMPreview=MagicMock()) as qemu, \
                patch.object(subprocess, 'run') as invoke, patch('builtins.print') as output:
            binary = Path(tmp)/'fake'
            binary.write_bytes(BINARY)
            binary.chmod(0o700)
            with self.assertRaises(ValueError):
                hv.run(binary, '0'*64)
            invoke.assert_not_called()
            kvm.assert_not_called()
            invoke.return_value.stdout, invoke.return_value.stderr = OUT.encode(), ERR.encode()
            hv.run(binary, hashlib.sha256(BINARY).hexdigest())
            output.assert_any_call('verified_register_import=true')
            self.assertEqual(output.call_args_list[2:], [
                call(TARGET.rstrip(), file=sys.stderr), call(MARKER.rstrip(), file=sys.stderr),
                call('verified_register_import_target=true'), call('verified_register_import=true')])
            self.assertEqual(invoke.call_args.args[0][1:4], ['--exact', hv.TEST, '--ignored'])
            self.assertTrue(invoke.call_args.kwargs['check'])
            self.assertTrue(qemu['VMPreview'].return_value.__enter__.return_value.finish.call_args.args[0])

    def test_fixed_diagnostics(self):
        panic = (f"thread '{hv.TEST}' (123) panicked at "
                 "/secret-path/src/backend/kvm/register_state.rs:1209:5:\nsecret-detail").encode()
        def failed(data):
            return subprocess.CalledProcessError(101, 'secret-command', b'secret-body', data)
        def completed(err):
            return subprocess.CompletedProcess('fixture', 0, OUT.encode(), err)
        cases = [
            (FileNotFoundError('secret-path'), 'PROCESS_START_FAILED'),
            (failed(panic), 'UNIT_TEST_FAILED register_state.rs:1209'),
            (failed(panic.replace(b'register_state.rs', b'foreign.rs')), 'UNIT_TEST_FAILED'),
            (failed(panic.replace(hv.TEST.encode(), b'foreign')), 'UNIT_TEST_FAILED'),
            (failed(panic + b'\n' + panic), 'UNIT_TEST_FAILED'),
            (failed(b'\xffsecret'), 'UNIT_TEST_FAILED'),
            (failed(ERR.encode()), 'UNIT_TEST_FAILED'),
            (subprocess.CompletedProcess('fixture', 0, OUT.replace('... ok', '... FAILED').encode(),
                                         ERR.encode()), 'PARSER_ERROR'),
            (completed(PROFILES.encode()), 'REGISTER_READBACK_MISSING'),
            (subprocess.TimeoutExpired('secret-command', 90, b'secret-body'), 'TIMEOUT'),
            (completed(b'secret-detail'), 'CPU_LINES_MISSING'),
            (completed(ERR.splitlines()[0].encode()), 'CPU_LINES_MISSING'),
            (completed(b'vCPU secret-detail'), 'PARSER_ERROR'),
            (completed(b'\xffsecret-detail'), 'PARSER_ERROR'),
            (completed(ERR.replace('3450000', '3450001', 1).encode()), 'CPU_PROFILE_MISMATCH'),
            (completed(ERR.replace('APIC 1', 'APIC 0').encode()), 'CPU_PROFILE_MISMATCH'),
            (subprocess.CompletedProcess('fixture', 0, b'secret', ERR.encode()), 'PARSER_ERROR'),
        ]
        for result, code in cases:
            with self.subTest(code=code), patch.object(subprocess, 'run', side_effect=[result]), \
                    self.assertRaises(hv.Failure) as failure:
                hv.execute(9)
            self.assertEqual(str(failure.exception), code)

    def test_cli_and_monitor_hide_raw_failure(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(hv.single, 'accelerator'), \
                patch.dict(hv.single.qemu, LOCK=Path(tmp)/'cluster.lock', VMPreview=MagicMock()) as qemu, \
                patch.object(hv.signal, 'signal'), patch('builtins.print') as output, \
                patch.object(subprocess, 'run', side_effect=subprocess.TimeoutExpired('secret', 90)):
            binary = Path(tmp)/'fixture'
            binary.write_bytes(BINARY)
            binary.chmod(0o700)
            with patch('sys.argv', ['hv_components.py', '--authorized-kvm', '--binary', str(binary),
                                    '--sha256', hashlib.sha256(BINARY).hexdigest()]), self.assertRaises(SystemExit) as exc:
                hv.cli()
            self.assertEqual(exc.exception.code, 'TIMEOUT')
            output.assert_not_called()
            qemu['VMPreview'].return_value.__enter__.return_value.finish.assert_called_once_with(False, 'TIMEOUT')
            with hv.single.reservation('Allgemein', qemu['LOCK']):
                pass

    def test_only_known_register_error_names(self):
        header = f"thread '{hv.TEST}' (123) panicked at /private/src/backend/kvm/register_state.rs:1186:30:\n".encode()
        message = b'called `Result::unwrap()` on an `Err` value: '
        location = 'UNIT_TEST_FAILED register_state.rs:1186'
        samples = {
            'NotPaused': b'NotPaused', 'Topology': b'Topology', 'DestinationUsed': b'DestinationUsed',
            'Version': b'Version', 'Generation': b'Generation', 'Incompatible': b'Incompatible',
            'Malformed': b'Malformed', 'Registry': b'Registry(StaleGeneration)',
            'DebugCapability': b'DebugCapability(-5)', 'Readback': b'Readback(3)',
            'IncompleteExit': b'IncompleteExit(8)',
            'Ioctl': b'Ioctl { cpu: 7, operation: "secret-operation", rc: -19 }',
        }
        self.assertEqual(samples.keys(), hv.REGISTER_ERRORS.keys())
        for name, value in samples.items():
            with self.subTest(name=name):
                panic = header + message + value + b'\nsecret backtrace'
                self.assertEqual(str(hv.test_failure(panic)), location + ' RegisterError::' + name)
        for payload in (b'Topology extra', b'Other', b'Registry(secret)', b'Ioctl { secret }',
                        b'\xffTopology', b'\n' + message + b'Topology'):
            self.assertEqual(str(hv.test_failure(header + message + payload)), location)
        valid = header + message + b'Topology\n'
        failed = subprocess.CalledProcessError(101, 'secret-command', b'secret-body', valid.replace(b'\n', b'\r\n'))
        with patch.object(subprocess, 'run', side_effect=failed), self.assertRaises(hv.Failure) as failure:
            hv.execute(9)
        self.assertEqual(str(failure.exception), location + ' RegisterError::Topology')
        foreign = valid.replace(b'register_state.rs', b'foreign.rs')
        for data in (valid + foreign, foreign + valid, valid + valid, foreign):
            self.assertEqual(str(hv.test_failure(data)), 'UNIT_TEST_FAILED')
