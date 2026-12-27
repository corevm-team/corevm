"""One ISO or CoreSAN run, monotonic phase timings and a credential-free JSONL event stream."""
from contextlib import contextmanager, ExitStack
from contextvars import ContextVar
from datetime import datetime
import hashlib
import json
import os
import re
import secrets
import subprocess
import time

# Independently pinned to the Debian Bookworm ovmf archive and its standard pair.
PRE_OVMF_ISO = '3885f83e979a38c516da834cfde872d21f23f8a4f9c34ec0bfa4829a6dea293f'
OVMF = {
    'source': 'https://deb.debian.org/debian/pool/main/e/edk2/ovmf_2022.11-6+deb12u2_all.deb',
    'suite': 'bookworm', 'component': 'main', 'package': 'ovmf', 'version': '2022.11-6+deb12u2',
    'architecture': 'all', 'layout': ['OVMF_VARS_4M.fd', 'OVMF_CODE_4M.fd'],
    'deb_sha256': 'e73d3d1a8799f7f6fc16b73501d913edcdd86237556fbff30693e747e6dc262e',
    'files': {
        'OVMF_CODE_4M.fd': dict(bytes=3653632, sha256='b157d97b1f69729514feb7f201d2cbe4957f23ab77920e361fe9f822ba49ca4c'),
        'OVMF_VARS_4M.fd': dict(bytes=540672, sha256='5d2ac383371b408398accee7ec27c8c09ea5b74a0de0ceea6513388b15be5d1e'),
        'OVMF.fd': dict(bytes=4194304, sha256='4d0ed399b440c4ffabcde75580ade2fa0e285f161af7f1f79dccf3b37f14989c'),
    },
}


_current = ContextVar('iso_run', default=None)
_active = ContextVar('iso_phase', default=None)


REGISTRATION_PHASES = ('coresan_boot', 'coresan_reboot', 'coresan_recheck', 'heartbeats',
                       'registered_before', 'registered_after')


class SerialFrameError(RuntimeError):
    pass


class RegistrationError(RuntimeError):
    """Only fixed diagnostic labels can enter the measurement stream."""
    def __init__(self, code, node):
        if code not in {'san_service_missing', 'san_not_reported', 'san_node_id_missing', 'san_serial_frame_invalid',
                        'san_node_id_invalid', 'san_node_id_duplicate', 'san_node_id_changed',
                        'san_heartbeat_missing', 'san_heartbeat_stale', 'san_assignment_changed',
                        'san_probe_import_failed', 'san_status_api_failed', 'san_status_timeout',
                        'san_database_unreadable', 'san_database_invalid', 'san_stored_id_mismatch',
                        'san_host_set_changed', 'san_boot_probe_failed', 'san_management_missing',
                        'san_persistence_missing', 'san_marker_remaining'} or node not in ('node1', 'node2', 'controller'):
            raise ValueError('Invalid registration diagnostic')
        self.code, self.node = code, node
        self.stage = None
        super().__init__(code, node)

    def label(self):
        stage = self.stage + ' / ' if self.stage in REGISTRATION_PHASES else ''
        return f'CoreSAN {stage}{self.node} / {self.code}'


def error_kind(exc):
    if isinstance(exc, SerialFrameError):
        return 'serial_frame_invalid'
    if isinstance(exc, RegistrationError):
        return exc.code
    if isinstance(exc, (TimeoutError, subprocess.TimeoutExpired)):
        return 'timeout'
    if isinstance(exc, (KeyboardInterrupt, SystemExit)):
        return 'interrupted'
    if isinstance(exc, (ValueError, KeyError, TypeError)):
        return 'invalid_data'
    if isinstance(exc, subprocess.CalledProcessError):
        return 'subprocess'
    if isinstance(exc, OSError):
        return 'io'
    return 'check_failed'


VOLUME_SCENARIO = 'restart_target_volumes'


def _volume_pair(volumes):
    # coresan_volumes imports coresan, which uses this module for its phases.
    from coresan_volumes import VolumePair
    try:
        return VolumePair(volumes)
    except RuntimeError as exc:
        raise ValueError('Expected two distinct canonical CoreSAN volume UUIDs') from exc


class Run:
    def __init__(self, args, stream):
        self.stream = stream
        self.start = time.monotonic_ns()
        self.failure = None
        self.launches = {}
        self.previews = {}
        self.installations = {}
        self.completed_installers = []
        self.cleaned = False
        self.registration_steps = []
        self.meta = dict(schema='corevm.iso.v2', run=secrets.token_hex(12), accel=args.accel,
                         started_unix_ms=time.time_ns() // 1_000_000,
                         boot='serial_kernel' if args.diagnose_network or args.no_slirp
                         else 'disk', slirp=not args.no_slirp)
        for flag in ('check_san_inventory', 'require_iso_sha256', 'check_guest_ovmf'):
            if getattr(args, flag, False):
                self.meta[flag] = True
        if getattr(args, 'require_first_boot_marker', False):
            self.meta['require_first_boot_marker'] = True
        if getattr(args, 'reboot_host', False):
            self.meta['reboot_host'] = True
        if getattr(args, 'coresan', None):
            self.meta.update(schema='corevm.coresan.v1', boot='debian_overlay', slirp=False,
                             interrupt_link=args.interrupt_link, migration='blocked', ha='blocked',
                             replication='unverified')
            volumes = getattr(args, 'coresan_volumes', None)
            if volumes is not None:
                if not getattr(args, 'coresan_pair', False):
                    raise ValueError('CoreSAN volumes require pair mode')
                _volume_pair(volumes)
                self.meta['scenario'] = VOLUME_SCENARIO
            elif getattr(args, 'coresan_pair', False):
                self.meta['scenario'] = 'restart_target_local_identity'
            elif getattr(args, 'generations', False):
                self.meta['scenario'] = 'generations'
            elif getattr(args, 'interrupt_before_put', False):
                self.meta['scenario'] = 'before_put'
            elif getattr(args, 'restart_target', False):
                self.meta['scenario'] = 'restart_target_agent' if getattr(args, 'coresan_agent', None) else 'restart_target'

        elif self.meta['boot'] == 'serial_kernel':
            self.meta['probe_protocol'] = 'framed-v1'

    def close_installer_cards(self):
        # The card status describes installation only. Resolve the pending
        # boot message after guest teardown, including a stop before launch.
        if not self.completed_installers:
            return
        if self.failure:
            outcome = ('Gesamttest abgebrochen' if self.failure['error'] == 'interrupted'
                       else 'Gesamttest fehlgeschlagen')
        else:
            outcome = 'Cluster-Anbindung geprüft'
        if self.failure and 'last_coresan_node' in self.failure:
            outcome += ' · CoreSAN zuletzt bestätigt auf ' + self.failure['last_coresan_node']
        cleanup = 'Testgäste beendet' if self.cleaned else 'Bereinigung unbestätigt'
        for preview in self.completed_installers:
            try:
                preview.step(f'Installation bestanden · {outcome} · {cleanup}')
            except OSError:
                pass  # Preserve the measured outcome if the monitor disappeared.

    def emit(self, fields):
        if self.meta['schema'] == 'corevm.iso.v2':
            if fields['event'] == 'phase':
                self.registration_steps.append(fields)
            elif fields['event'] == 'result' and self.failure:
                progress = registration_progress(self.registration_steps, self.failure, self.meta)
                if progress:
                    fields['registration_progress'] = progress
        line = json.dumps({**self.meta, **fields}, separators=(',', ':'))
        if self.stream is None:
            print('SAN_METRIC' if 'replication' in self.meta else 'ISO_METRIC', line, flush=True)
        else:
            print(line, file=self.stream, flush=True)


@contextmanager
def measurements(args):
    with ExitStack() as stack:
        stream = None
        if args.metrics:
            fd = os.open(args.metrics, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
            stream = stack.enter_context(os.fdopen(fd, 'w', encoding='utf-8'))
        run = Run(args, stream)
        stack.callback(_current.reset, _current.set(run))
        run.emit(dict(event='start'))
        try:
            yield
        except BaseException as exc:
            if run.failure is None:
                run.failure = dict(phase='setup', node=None, error=error_kind(exc))
            raise
        finally:
            run.emit(dict(event='result', status='failed' if run.failure else 'passed',
                          duration_ms=(time.monotonic_ns() - run.start) // 1_000_000,
                          failure=run.failure))
            run.close_installer_cards()


def identify(iso, field="iso_sha256"):
    run = _current.get()
    if run:
        with iso.open('rb') as stream:
            run.meta[field] = hashlib.file_digest(stream, 'sha256').hexdigest()
        if run.meta.get('check_guest_ovmf') and run.meta[field] == PRE_OVMF_ISO:
            raise ValueError('ISO 9342500 predates guest OVMF')


def validate_stamp(stamp):
    if not isinstance(stamp, str) or not re.fullmatch(r'[0-9]{8}T[0-9]{6}Z', stamp):
        raise ValueError('Missing builder timestamp')
    datetime.strptime(stamp, '%Y%m%dT%H%M%SZ')


def check_publication(iso):
    # Match the exact single-file sha256sum format emitted by tools/build-iso.sh.
    sidecar = iso.with_name(iso.name+'.sha256')
    if sidecar.is_symlink() or not sidecar.is_file() or sidecar.stat().st_size > 1024:
        raise ValueError('Missing builder checksum')
    data = sidecar.read_bytes()
    run = _current.get()
    digest = run.meta['iso_sha256']
    prefix = f'{digest}  {iso.name}\n# BUILD_TIMESTAMP='
    text = data.decode('utf-8')
    if not text.startswith(prefix) or not text.endswith('\n') or text.count('\n') != 2:
        raise ValueError('ISO publication mismatch')
    stamp = text[len(prefix):-1]
    validate_stamp(stamp)
    run.meta.update(build_timestamp=stamp, checksum_iso_sha256=digest,
                    sidecar_sha256=hashlib.sha256(data).hexdigest())
    return stamp


def firmware_observed():
    fields = _active.get()
    if fields is not None:
        fields.update(firmware=OVMF, scope='files_only')


def installed_stamp(stamp):
    fields = _active.get()
    if fields is not None:
        fields['installed_timestamp'] = stamp


def inventory_observed(count):
    fields = _active.get()
    if fields is not None:
        fields.update(volume_count=count, inventory='empty' if not count else 'listed', disk_io='untested')


def agent_payload(service, agent):
    run = _current.get()
    if run:
        run.meta.update(san_sha256=service, agent_sha256=agent)


def agent_input(digest, marker=None):
    fields = _active.get()
    if fields is not None:
        fields['agent_input_sha256'] = digest
        if marker is not None:
            fields['agent_marker'] = marker


def pair_digests(payloads, manifests):
    fields = _active.get()
    if fields is not None:
        fields.update(slots=[0, 2], slot_payloads=payloads, slot_manifests=manifests)


def _identity_digests(values):
    return [hashlib.sha256(str(value).encode('ascii')).hexdigest() for value in values]


def pair_identities(volumes, files):
    """Record measured slot identities, never substitute expected IDs for observations."""
    fields = _active.get()
    if fields is None:
        return
    if (_current.get().meta.get('scenario') != VOLUME_SCENARIO
            or (fields['phase'], fields['node']) not in (('open_proof', 'node1'), ('uds_target', 'node2'))
            or 'volume_digests' in fields):
        raise ValueError('Unexpected or repeated CoreSAN identities')
    if not isinstance(volumes, (list, tuple)):
        raise ValueError('Expected ordered CoreSAN volumes')
    _volume_pair(list(volumes))
    if (not isinstance(files, (list, tuple)) or len(files) != 2 or files[0] == files[1]
            or any(type(fid) is not int or not 0 < fid < 2**63 for fid in files)):
        raise ValueError('Wrong CoreSAN file IDs')
    fields.update(slots=[0, 2], volume_digests=_identity_digests(volumes),
                  file_id_digests=_identity_digests(files))


def pair_opens(records, checkpoint):
    fields = _active.get()
    if fields is not None:
        def digest(value):
            return hashlib.sha256(value.encode()).hexdigest()
        fields.update(checkpoint_digest=digest(checkpoint),
                      session_digests=[digest(r['session_id']) for r in records],
                      flush_digests=[digest(r['flush_id']) for r in records])


def verify_drain(rows, require):
    first, last = (require(name, 'node1') for name in ('open_proof', 'source_drain'))
    keys = {'session_digests', 'flush_digests', 'checkpoint_digest'}
    for row in rows:
        if row not in (first, last):
            if keys.intersection(row):
                raise ValueError('Misplaced CoreSAN drain evidence')
            continue
        if not keys.issubset(row):
            raise ValueError('Incomplete CoreSAN drain evidence')
        for key in ('session_digests', 'flush_digests'):
            if not isinstance(row[key], list) or len(row[key]) != 2:
                raise ValueError('Incomplete CoreSAN OPEN set')
    values = first['session_digests'] + first['flush_digests'] + last['flush_digests']
    values += [first['checkpoint_digest'], last['checkpoint_digest']]
    if (first['session_digests'] != last['session_digests']
            or any(not isinstance(v, str) or not re.fullmatch('[a-f0-9]{64}', v) for v in values)
            or len(set(values)) != len(values)):
        raise ValueError('Changed session or reused CoreSAN drain evidence')


def pair_receipts(replies):
    fields = _active.get()
    if fields is not None:
        fields['receipt_digests'] = [
            hashlib.sha256(json.dumps(r, sort_keys=True, separators=(',', ':')).encode()).hexdigest()
            for r in replies
        ]


def _reject_volume_evidence(rows, require_volumes):
    if require_volumes is not None or any('volume_digests' in r or 'file_id_digests' in r for r in rows):
        raise ValueError('Unexpected CoreSAN volume evidence')


def verify_pair(rows, require, *, require_volumes=None):
    source = require('uds_source', 'node1')
    close = require('uds_close', 'node1')
    receipts = require('restart_verify', 'node2')
    target = require('uds_target', 'node2')
    result = rows[-1]
    bound = ()
    multi = result.get('scenario') == VOLUME_SCENARIO
    opening = require('open_proof', 'node1') if multi else None
    if multi:
        from coresan_volume_metrics import verify_volume_digests
        pins = _volume_pair(require_volumes).bindings
        verify_volume_digests(rows, volumes=_identity_digests(p.volume for p in pins),
                              files=_identity_digests(p.file_id for p in pins))
    else:
        _reject_volume_evidence(rows, require_volumes)
    if multi or result.get('scenario') in ('restart_target_confirm', 'restart_target_drain',
                                          'restart_target_local_identity'):
        sent = require('agent_confirm', 'node1', 'node2')
        checked = require('new_checkpoint', 'node1', 'node2')
        bound = (sent, checked, receipts)
        values = sent.get('receipt_digests')
        if (not isinstance(values, list) or len(values) != 2 or values[0] == values[1]
                or any(not isinstance(v, str) or not re.fullmatch('[a-f0-9]{64}', v) for v in values)
                or any(row.get('receipt_digests') != values for row in bound)):
            raise ValueError('Missing or changed source agent receipts')
    for row in rows:
        if ('receipt_digests' in row) != (row in bound):
            raise ValueError('Wrong receipt evidence phase')
        if ('agent_input_sha256' in row) != (row in (source, close, receipts, target)):
            raise ValueError('Wrong pair input phase')
        if ('agent_marker' in row) != (row in (close, target)):
            raise ValueError('Wrong pair agent phase')
        for key in ('slots', 'slot_payloads', 'slot_manifests'):
            allowed = row in (receipts, target) or (key == 'slots' and row is opening)
            if (key in row) != allowed:
                raise ValueError('Wrong pair evidence phase')
    target_role = 'TARGET_LOCAL_IDENTITY_V1' if result.get('scenario') == 'restart_target_local_identity' else 'TARGET'
    source_role = 'SOURCE'
    if multi:
        source_role, target_role = 'SOURCE_VOLUMES_V1', 'TARGET_VOLUMES_V1'
    for start, end, name in ((source, close, source_role), (receipts, target, target_role)):
        digest = start['agent_input_sha256']
        if (not re.fullmatch('[a-f0-9]{64}', digest) or end['agent_input_sha256'] != digest
                or end['agent_marker'] != f'AGENT_PAIR_{name}_OK slots=2'):
            raise ValueError('Missing two-slot agent proof')
    if source['agent_input_sha256'] == target['agent_input_sha256']:
        raise ValueError('Missing target receipts')
    for row in (receipts, target):
        if row['slots'] != [0, 2] or any(type(slot) is not int for slot in row['slots']):
            raise ValueError('Wrong sparse disk order')
    for key, final in (('slot_payloads', 'payload_sha256'), ('slot_manifests', 'manifest_sha256')):
        values = receipts[key]
        if (not isinstance(values, list) or len(values) != 2 or values[0] == values[1]
                or any(not isinstance(v, str) or not re.fullmatch('[a-f0-9]{64}', v) for v in values)
                or values != target[key]
                or hashlib.sha256(bytes.fromhex(''.join(values))).hexdigest() != result[final]):
            raise ValueError('Mismatched pair digest')


def evidence(payload, manifest):
    run = _current.get()
    if run:
        run.meta.update(replication='verified', payload_sha256=payload, manifest_sha256=manifest)


def generation_observed(version, size, payload, manifest):
    fields = _active.get()
    if fields is not None:
        fields.update(version=version, write_bytes=size, write_sha256=payload, generation_sha256=manifest)


def registration_observed(identities, samples, first):
    fields = _active.get()
    if fields is not None:
        fields['heartbeat'] = [beat.isoformat() for beat in samples]
        if first:
            fields['first_after_boot'] = [beat.isoformat() for beat in first]
        fields['registered_sha256'] = [hashlib.sha256(value.encode()).hexdigest() for value in identities]


def marker_observed():
    fields = _active.get()
    if fields is not None:
        fields['first_boot_marker'] = 'sole_empty_file'


def boot_observed(role, identity):
    fields = _active.get()
    if fields is not None:
        if _current.get().meta.get('require_first_boot_marker'):
            fields['first_boot_marker'] = 'absent'
        fields.update(role=role, node_sha256=identity, stored_node_sha256=identity, unit='active', persistence='open',
                      management_uds='listening', disk_uds='absent', volumes=0)
        http_status(200)


def transfer_observed(state, count):
    fields = _active.get()
    if fields is not None:
        fields.update(replica_state=state, chunks=count)


def link_observed(carrier, peer_http):
    fields = _active.get()
    if fields is not None:
        fields.update(carrier=carrier, peer_http=peer_http)


def http_status(code):
    fields = _active.get()
    if fields is not None and type(code) is int and 100 <= code <= 599:
        counts = fields.setdefault('http', {})
        counts[code] = counts.get(code, 0) + 1


def bind_appliance_preview(preview, role, serial):
    """Bind the install and installed-guest cards by role and private disk serial."""
    run, fields = _current.get(), _active.get()
    if not run:
        return
    node = fields['node']
    key = preview.key
    if not isinstance(key, str) or not re.fullmatch('[a-f0-9]{32}', key):
        raise ValueError('Missing preview ID')
    fields.update(role=role, disk_serial=serial, preview_id=key)
    if fields['phase'] == 'install':
        run.installations[node] = preview
    else:
        fields['installer_preview_id'] = run.installations[node].key
        run.previews[node] = preview


def report_appliance_failure(run, fields):
    labels = {'guest_ovmf': 'OVMF-Dateien oder Herkunft nicht bestätigt',
              'register': 'Registrierung fehlgeschlagen',
              'heartbeats': 'Registrierung ohne bestätigten Heartbeat',
              'registered_before': 'Registrierung vor Neustart fehlt',
              'host_reboot': 'Neustart nicht bestätigt',
              'coresan_recheck': 'Gespeicherte CoreSAN-Identität nach Neustart abweichend',
              'coresan_reboot': 'CoreSAN nach Neustart nicht bestätigt',
              'registered_after': 'Registrierung nach Neustart fehlt',
              'managed_identity': 'Controller-Zuordnung fehlt'}
    node = fields['node']
    preview = run.previews.get(node)
    label = labels.get(fields['phase'])
    if fields['phase'] in REGISTRATION_PHASES and fields.get('error') in (
            'san_node_id_missing', 'san_node_id_invalid', 'san_stored_id_mismatch'):
        diagnostic = RegistrationError(fields['error'], node)
        diagnostic.stage = fields['phase']
        label = diagnostic.label()
    if fields.get('error') == 'san_status_timeout':
        label = 'CoreSAN aktiv · Zeitlimit der Statusabfrage erreicht'
    if 'last_coresan_node' in fields:
        preview = preview or run.previews.get('controller')
        label = 'Serielle Prüfung fehlgeschlagen · CoreSAN zuletzt bestätigt auf ' + fields['last_coresan_node']
    if preview and label:
        # Never pass guest data, HTTP bodies or exception strings to the web UI.
        try:
            preview.finish(False, label)
        except OSError:
            pass  # Keep the original lab failure if the monitor is unavailable.


def failed_check(error='check_failed'):
    fields = _active.get()
    if fields is None:
        return
    fields.update(status='failed', error=error)
    run = _current.get()
    if run.failure is None:
        run.failure = {key: fields[key] for key in ('phase', 'node', 'peer', 'error', 'http') if key in fields}
        if error in ('san_serial_frame_invalid', 'serial_frame_invalid'):
            for step in reversed(run.registration_steps):
                if step['status'] != 'passed':
                    continue
                if step['phase'] == 'heartbeats':
                    break
                if (step['phase'] == 'coresan_boot' and step['node'] in ('node1', 'node2', 'controller')
                        and step.get('node_sha256') and step['node_sha256'] == step.get('stored_node_sha256')):
                    fields['last_coresan_node'] = run.failure['last_coresan_node'] = step['node']
                    break
        report_appliance_failure(run, fields)


@contextmanager
def phase(name, node=None, *, peer=None):
    # All labels are lab constants. Never serialize exception messages, paths,
    # headers, guest output, response data or CLI arguments.
    run = _current.get()
    if not run:
        yield
        return
    start = time.monotonic_ns()
    if name == 'launch':
        run.launches[node] = start
    if name == 'api_ready':
        start = run.launches.get(node, start)
    fields = dict(event='phase', phase=name, node=node, status='passed',
                  offset_ms=(start - run.start) // 1_000_000)
    if peer is not None:
        fields['peer'] = peer
    token = _active.set(fields)
    try:
        yield
    except BaseException as exc:
        if isinstance(exc, RegistrationError):
            fields['node'] = exc.node
            if exc.stage is None and name in REGISTRATION_PHASES:
                exc.stage = name
        error = 'busy' if name == 'lock' and isinstance(exc, SystemExit) else error_kind(exc)
        failed_check(error)
        raise
    finally:
        _active.reset(token)
        if name == 'install' and fields['status'] == 'passed' and node in run.installations:
            run.completed_installers.append(run.installations[node])
        if name == 'cleanup':
            run.cleaned = fields['status'] == 'passed'
        if fields['phase'] != 'install' and fields['node'] in run.previews:
            fields['preview_id'] = run.previews[fields['node']].key
        fields['duration_ms'] = (time.monotonic_ns() - start) // 1_000_000
        run.emit(fields)


class GuestStack(ExitStack):
    def __exit__(self, *exc):
        with phase('cleanup'):
            return super().__exit__(*exc)


def scenario_name(result):
    if result['schema'] != 'corevm.coresan.v1':
        return 'iso'
    return 'after_close' if result['interrupt_link'] else result.get('scenario', 'baseline')


def verify(rows, *, require_scenario=None, require_accel=None, require_first_boot_marker=False, require_iso_sha256=False,
           check_san_inventory=False, check_guest_ovmf=False, require_volumes=None):
    """Check one completed acceptance stream without trusting a lone result line."""
    if len(rows) < 3 or rows[0]['event'] != 'start' or rows[-1]['event'] != 'result':
        raise ValueError('Missing start or result')
    result = rows[-1]
    san = result['schema'] == 'corevm.coresan.v1'
    if result['schema'] not in ('corevm.iso.v2', 'corevm.coresan.v1') or result['status'] != 'passed' or result['failure'] is not None:
        raise ValueError('Lab acceptance did not pass')
    if not san:
        _reject_volume_evidence(rows, require_volumes)
    marked = result.get('require_first_boot_marker', False)
    if (type(marked) is not bool or (require_first_boot_marker and not marked)
            or any(r.get('require_first_boot_marker', False) is not marked for r in rows)
            or (marked and (san or result['boot'] != 'serial_kernel' or result.get('reboot_host') is not True))):
        raise ValueError('Missing or inconsistent installer marker contract')
    if require_scenario == 'iso_reboot':
        if scenario_name(result) != 'iso' or result.get('reboot_host') is not True:
            raise ValueError('Missing host reboot')
    elif require_scenario == 'iso_serial':
        if scenario_name(result) != 'iso' or result['boot'] != 'serial_kernel':
            raise ValueError('Missing installed guest-local checks')
    elif require_scenario and scenario_name(result) != require_scenario:
        raise ValueError('Wrong acceptance scenario')
    if require_accel and result['accel'] != require_accel:
        raise ValueError('Wrong accelerator')
    keys = ('run', 'schema', 'accel', 'boot', 'slirp', 'started_unix_ms')
    if any(row[key] != result[key] for row in rows for key in keys):
        raise ValueError('Mixed runs or settings')
    digest = 'san_sha256' if san else 'iso_sha256'
    if len(bytes.fromhex(result[digest])) != 32:
        raise ValueError('Missing binary digest')
    phases = {}
    for row in rows[1:-1]:
        key = (row['phase'], row['node'], row.get('peer'))
        if (row['event'] != 'phase' or row['status'] != 'passed' or key in phases
                or min(row['offset_ms'], row['duration_ms']) < 0
                or row['offset_ms'] + row['duration_ms'] > result['duration_ms']
                or row.get(digest, result[digest]) != result[digest]):
            raise ValueError('Invalid, failed or duplicate phase')
        phases[key] = row

    def require(name, node=None, peer=None):
        if (name, node, peer) not in phases:
            raise ValueError(f'Missing phase {name} {node or ""} {peer or ""}')
        return phases[name, node, peer]

    publication = result.get('require_iso_sha256', False)
    inventory = result.get('check_san_inventory', False)
    firmware = result.get('check_guest_ovmf', False)
    for flag, enabled, mandatory in [('check_guest_ovmf', firmware, check_guest_ovmf),
                                     ('require_iso_sha256', publication, require_iso_sha256),
                                     ('check_san_inventory', inventory, check_san_inventory)]:
        if (type(enabled) is not bool or mandatory and not enabled or enabled and san
                or any(row.get(flag, False) is not enabled for row in rows)):
            raise ValueError('Missing or inconsistent ISO options')
    if publication:
        validate_stamp(result['build_timestamp'])
        if (not re.fullmatch('[a-f0-9]{64}', result['sidecar_sha256'])
                or result['checksum_iso_sha256'] != result['iso_sha256']
                or list(phases)[:3] != [('lock', None, None), ('setup', None, None), ('iso_check', None, None)]):
            raise ValueError('Invalid ISO publication')
        for row in rows[3:]:  # iso_check through result, after start, lock and setup
            if any(row.get(key) != result[key] for key in
                   ('iso_sha256', 'checksum_iso_sha256', 'build_timestamp', 'sidecar_sha256')):
                raise ValueError('Inconsistent builder checksum evidence')
        if result['boot'] == 'serial_kernel':
            checks = [require('installed_build', name) for name in ('node1', 'node2', 'controller')]
            if result.get('reboot_host'):
                checks.append(require('reboot_build', 'node1'))
            if any(row.get('installed_timestamp') != result['build_timestamp'] for row in checks):
                raise ValueError('Missing installed timestamp')
    if firmware:
        if not publication or result['boot'] != 'serial_kernel' or result['iso_sha256'] == PRE_OVMF_ISO:
            raise ValueError('OVMF requires a newer published serial ISO')
        order = list(phases)
        expected = [('guest_ovmf', name, None) for name in ('node1', 'node2', 'controller')]
        if [key for key in order if key[0] == 'guest_ovmf'] != expected:
            raise ValueError('Missing firmware phase')
        for key in expected:
            row = phases[key]
            if (row.get('scope') != 'files_only' or row.get('firmware') != OVMF
                    or not order.index(('installed_build', key[1], None)) < order.index(key)
                    < order.index(('local_disk', 'node1', None))):
                raise ValueError('Incorrect firmware evidence')
    if inventory:
        if result.get('reboot_host') is not True:
            raise ValueError('Missing inventory reboot')
        checks = [require('san_inventory', name) for name in ('controller', 'node1', 'node2')]
        count = checks[0].get('volume_count')
        if type(count) is not int or count < 0:
            raise ValueError('Invalid volume count')
        expected = 'empty' if count == 0 else 'listed'
        for row in checks:
            if (row.get('inventory') != expected or row.get('disk_io') != 'untested'
                    or type(row.get('volume_count')) is not int or row['volume_count'] != count
                    or row.get('http') != {'200': 1}):
                raise ValueError('Inconsistent inventory results')
        sequence = [require('registered_after', 'node1'), *checks, require('management')]
        if [row for row in phases.values() if row['phase'] in
                ('registered_after', 'san_inventory', 'management')] != sequence:
            raise ValueError('Inventory must follow registration')
    elif any(name == 'san_inventory' for name, _, _ in phases):
        raise ValueError('Unexpected inventory results')

    observations = [(r.get('phase'), r.get('node'), r.get('peer'), r.get('first_boot_marker'))
                    for r in rows if 'first_boot_marker' in r or r.get('phase') == 'installer_marker']
    if marked:
        guests = ('node1', 'node2', 'controller')
        expected_markers = [('installer_marker', name, None, 'sole_empty_file') for name in guests]
        expected_markers.extend(('coresan_boot', name, None, 'absent') for name in guests)
        expected_markers.append(('coresan_reboot', 'node1', None, 'absent'))
        expected_markers.extend(('coresan_recheck', name, None, 'absent') for name in guests[1:])
        if observations != expected_markers:
            raise ValueError('Incomplete first-boot marker evidence')
        order = list(phases)
        for guest in guests:
            sequence = ['install', 'installer_marker', 'extract_kernel', 'launch', 'coresan_boot']
            if guest == 'node1':
                sequence += ['host_reboot', 'coresan_reboot']
            if [name for name, node, _ in order if node == guest and name in sequence] != sequence:
                raise ValueError('Incorrect installer marker phase order')
            prior = 0
            for name in sequence:
                row = require(name, guest)
                if row['offset_ms'] < prior or row.get('iso_sha256') != result['iso_sha256']:
                    raise ValueError('Inconsistent marker timing or ISO identity')
                prior = row['offset_ms'] + row['duration_ms']
    elif observations:
        raise ValueError('Unexpected installer marker observations')

    if san:
        a, b = 'node1', 'node2'
        expected = [require('lock'), require('setup'), require('coresan_payload')]
        for name in ('launch', 'coresan_start'):
            expected.extend(require(name, node) for node in (a, b))
        expected.append(require('coresan_join'))
        expected.extend(require('coresan_volume', node) for node in (a, b))
        scenario = result.get('scenario', 'baseline')
        drain = scenario in ('restart_target_drain', 'restart_target_local_identity', VOLUME_SCENARIO)
        confirm = drain or scenario == 'restart_target_confirm'
        pair = confirm or scenario == 'restart_target_pair'
        if (not pair and scenario not in ('baseline', 'before_put', 'restart_target', 'restart_target_agent', 'generations')
                or scenario != 'baseline' and result['interrupt_link']):
            raise ValueError('Invalid CoreSAN scenario')
        if not drain and any({'session_digests', 'flush_digests', 'checkpoint_digest'}.intersection(r) for r in rows):
            raise ValueError('Unexpected CoreSAN drain proof')
        if not pair:
            _reject_volume_evidence(rows, require_volumes)
        if not pair and any({'slots', 'slot_payloads', 'slot_manifests', 'receipt_digests'}.intersection(r) for r in rows):
            raise ValueError('Unexpected pair proof')

        def link(name):
            row = require(name, a, b)
            observation = (row.get('carrier'), row.get('peer_http'))
            if (any(type(n) is not int for n in observation)
                    or observation != ((0, 0) if name == 'link_down' else (1, 200))):
                raise ValueError('Missing carrier or peer HTTP observation')
            expected.append(row)

        expected.append(require('coresan_empty_source', a))
        if pair:
            expected.append(require('pair_prepare', a))
        if scenario == 'before_put':
            link('link_baseline')
            link('link_down')
        expected.extend([require('uds_source', a), require('open_proof', a)])
        if scenario == 'before_put':
            expected.extend(require(name, a, b) for name in
                            ('pending_before', 'peer_offline', 'confirm_rejected', 'pending_after'))
            link('link_restore')
            expected.append(require('recovered_flush', a))
        expected.extend([require('replication_confirm', a, b), require('replication_verify', b)])
        if pair:
            expected.extend([require('replication_confirm_slot2', a, b), require('replication_verify_slot2', b)])
        if drain:
            expected.append(require('source_drain', a))
            verify_drain(rows, require)
        if confirm:
            expected.append(require('agent_confirm', a, b))
        if scenario == 'generations':
            generation_keys = {'version', 'write_bytes', 'write_sha256', 'generation_sha256'}
            if any(generation_keys.intersection(row) and row.get('phase') not in
                   ('replication_verify', 'replication_verify_2', 'replication_verify_3') for row in rows):
                raise ValueError('Unexpected generation evidence')
            seen = set()
            for version, size in enumerate((47, 79, 143), 1):
                suffix = '' if version == 1 else f'_{version}'
                row = require('replication_verify'+suffix, b)
                if version > 1:
                    expected.extend([require('uds_source'+suffix, a),
                                     require('replication_confirm'+suffix, a, b), row,
                                     require('reject_previous'+suffix, b)])
                if (type(row.get('version')) is not int or row['version'] != version
                        or type(row.get('write_bytes')) is not int or row['write_bytes'] != size):
                    raise ValueError('Wrong write generation')
                for key in ('write_sha256', 'generation_sha256'):
                    value = row.get(key, '')
                    if not re.fullmatch('[a-f0-9]{64}', value) or value in seen:
                        raise ValueError('Missing or repeated generation digest')
                    seen.add(value)
            if row['write_sha256'] != result['payload_sha256'] or row['generation_sha256'] != result['manifest_sha256']:
                raise ValueError('Target read did not match final generation')
        if pair or scenario in ('restart_target', 'restart_target_agent'):
            expected.append(require('new_checkpoint', a, b))
        expected.append(require('uds_close', a))
        if scenario == 'before_put':
            expected.append(require('transfer_synced', a, b))
        if pair or scenario in ('restart_target', 'restart_target_agent'):
            expected.extend(require(name, b) for name in
                            ('target_shutdown', 'target_restart', 'restart_quorum', 'reject_superseded'))
            if not pair:
                expected.append(require('reject_other_volume', b))
            expected.append(require('restart_verify', b))
        if pair or scenario == 'restart_target_agent':
            binary = result.get('agent_sha256', '')
            if not re.fullmatch('[a-f0-9]{64}', binary) or binary == result[digest]:
                raise ValueError('Missing agent binary identity')
            if pair:
                verify_pair(rows, require, require_volumes=require_volumes)
            else:
                agent = require('agent_verify', b)
                expected.append(agent)
                document = agent.get('agent_input_sha256', '')
                if (not re.fullmatch('[a-f0-9]{64}', document)
                        or require('restart_verify', b).get('agent_input_sha256') != document
                        or agent.get('agent_marker') != 'AGENT_VERIFY_OK slots=1'):
                    raise ValueError('Missing target agent proof')
            for row in rows:
                phase_name = row.get('phase')
                if row.get('agent_sha256') != (None if row is rows[0] or phase_name in ('lock', 'setup') else binary):
                    raise ValueError('Mixed agent binaries')
                if not pair and (('agent_marker' in row) != (row is agent)
                                or ('agent_input_sha256' in row) != (phase_name in ('restart_verify', 'agent_verify'))):
                    raise ValueError('Mixed agent proof')
        elif any({'agent_sha256', 'agent_marker', 'agent_input_sha256'}.intersection(row) for row in rows):
            raise ValueError('Unexpected agent proof')
        expected.append(require('uds_target', b))
        if result['interrupt_link']:
            for name in ('link_baseline', 'link_down', 'link_restore'):
                link(name)
        expected.extend([require('coresan_stop', b), require('coresan_stop', a), require('cleanup')])
        if expected != rows[1:-1]:
            raise ValueError('Invalid CoreSAN phase order')
        digests = ('payload_sha256', 'manifest_sha256')
        if any(not re.fullmatch('[a-f0-9]{64}', result[k]) for k in (digest, *digests)):
            raise ValueError('Invalid CoreSAN digest')
        if (result['accel'] not in ('kvm', 'tcg') or not re.fullmatch('[a-f0-9]{24}', result['run'])
                or type(result['duration_ms']) is not int or type(result['started_unix_ms']) is not int):
            raise ValueError('Invalid CoreSAN run identity or timing')
        verified = False
        end = 0
        for row in rows:
            name = row.get('phase')
            verified |= name == 'uds_target'
            if (row['migration'] != 'blocked' or row['ha'] != 'blocked' or row['slirp'] is not False
                    or row['boot'] != 'debian_overlay' or type(row['interrupt_link']) is not bool
                    or row['interrupt_link'] is not result['interrupt_link']
                    or row.get('scenario', 'baseline') != scenario
                    or row['replication'] != ('verified' if verified else 'unverified')
                    or any((row.get(k) != result[k]) if verified else k in row for k in digests)
                    or 'error' in row or row.get('failure') is not None):
                raise ValueError('Invalid replication proof or migration permission')
            if name:
                if (type(row['offset_ms']) is not int or type(row['duration_ms']) is not int
                        or row['offset_ms'] < end or (name not in ('lock', 'setup') and row.get(digest) != result[digest])):
                    raise ValueError('Overlapping phases or missing service digest')
                end = row['offset_ms'] + row['duration_ms']
        for row in expected:
            name = row['phase']
            responses = row.get('http', {})
            if any(type(n) is not int or n <= 0 for n in responses.values()):
                raise ValueError('Invalid HTTP counts')
            if name in ('coresan_join', 'link_restore', 'restart_quorum'):
                # Each complete quorum observation queries status and peers on both nodes.
                count = responses.get('200', 0)
                required = {'200': count}
                if name == 'coresan_join':
                    required['201'] = 2
                if count < 4 or count % 4:
                    raise ValueError('Missing two-node quorum check')
            elif name in ('pending_before', 'pending_after', 'transfer_synced'):
                state = 'synced' if name == 'transfer_synced' else 'stale'
                if row.get('replica_state') != state or row.get('chunks') != 2 or type(row['chunks']) is not int:
                    raise ValueError('Missing durable transfer observation')
                required = {'200': 1}
            elif name == 'peer_offline':
                if '200' not in responses:
                    raise ValueError('Missing offline observation')
                required = {'200': responses['200']}
            elif name == 'new_checkpoint' and confirm:
                # The agent sends both CONFIRMs. The lab sees two VERIFYs and two OPENs.
                required = {'200': 4}
            elif name == 'new_checkpoint':
                required = {'200': 6 if pair else 3}
            elif pair and name == 'reject_superseded':
                required = {'409': 2}
            elif pair and name in ('open_proof', 'source_drain', 'restart_verify'):
                required = {'200': 2}
            elif name in ('confirm_rejected', 'reject_superseded', 'reject_other_volume'):
                required = {'409': 1}
            elif name == 'coresan_volume':
                count = 2 if scenario == VOLUME_SCENARIO else 1
                required = {'200': count, '201': count}
            elif name in ('reject_previous_2', 'reject_previous_3'):
                required = {'409': int(name[-1])-1}
            elif name in ('uds_source_2', 'uds_source_3'):
                required = {'200': 1}
            elif name.startswith('replication_confirm'):
                required = {'200': 1}
                if '409' in responses:
                    required['409'] = responses['409']
            elif name.startswith('replication_verify'):
                required = {'200': 2}
            elif name in ('coresan_start', 'coresan_empty_source', 'pair_prepare', 'open_proof',
                          'recovered_flush', 'target_restart', 'restart_verify'):
                required = {'200': 1}
            else:
                required = {}
            if responses != required:
                raise ValueError('Missing successful proof responses')
        return result

    nodes = {'controller_login': 'controller', 'cluster_create': 'controller', 'local_provision': 'node1'}
    for name in ('lock', 'setup', 'iso_check', 'controller_login', 'cluster_create', 'heartbeats',
                 'local_provision', 'local_migration_guard', 'management', 'preview_finish', 'cleanup'):
        require(name, nodes.get(name))
    if require('local_migration_guard')['http'] != {'409': 1, '200': 1}:
        raise ValueError('Missing local rejection or source check')
    hosts = ('node1', 'node2')
    guests = (*hosts, 'controller')
    if any('preview_id' in row for row in rows):
        used = set()
        for index, guest in enumerate(guests, 1):
            install, launch = require('install', guest), require('launch', guest)
            for record in (install, launch):
                key = record.get('preview_id', '')
                if (not re.fullmatch('[a-f0-9]{32}', key) or key in used
                        or record.get('role') != ('Cluster' if guest == 'controller' else 'Server')
                        or record.get('disk_serial') != f'corevm-test{index}'):
                    raise ValueError('Incorrect ISO monitor role or serial')
                used.add(key)
            if launch.get('installer_preview_id') != install['preview_id']:
                raise ValueError('Wrong installation card')
            for (name, node, _), row in phases.items():
                if node == guest and name not in ('install', 'extract_kernel', 'installer_marker'):
                    if row.get('preview_id') != launch['preview_id']:
                        raise ValueError('Incorrect installed guest card')
    for guest in guests:
        for name in ('install', 'launch', 'api_ready'):
            require(name, guest)
    for host in hosts:
        require('register', host)
        require('managed_identity', host)
        if result['slirp']:
            require('server_login', host)
    if result['slirp']:
        require('services')
    reboot = result.get('reboot_host', False)
    if type(reboot) is not bool or any(r.get('reboot_host', False) is not reboot for r in rows):
        raise ValueError('Inconsistent host reboot settings')
    stages = REBOOT_STAGES
    names = [name for name, _ in stages]
    if [(p, n, peer) for p, n, peer in phases if p in names] != (
            [(p, n, None) for p, n in stages] if reboot else []):
        raise ValueError('Unexpected host reboot sequence')
    if reboot:
        if result['boot'] != 'serial_kernel':
            raise ValueError('Missing reboot console')
        order = [r['phase'] for r in phases.values()]
        sequence = ['heartbeats', 'local_migration_guard', *names, 'management']
        if [p for p in order if p in sequence] != sequence:
            raise ValueError('Unexpected registration order')
        for guest in guests:
            before = require('coresan_boot', guest)
            after = require('coresan_reboot' if guest == 'node1' else 'coresan_recheck', guest)
            if before.get('stored_node_sha256') != before['node_sha256']:
                raise ValueError('Missing stored CoreSAN identity')
            for field in ('node_sha256', 'stored_node_sha256', 'role', 'unit', 'persistence',
                          'management_uds', 'disk_uds', 'volumes', 'http'):
                if before[field] != after.get(field):
                    raise ValueError('Changed CoreSAN boot evidence')
    if result['boot'] == 'serial_kernel':
        require('guest_network')
        require('local_disk', 'node1')
        hashes = [require('coresan_boot', host).get('node_sha256') for host in hosts]
        records = [require('heartbeats')]
        if reboot:
            records.extend(require(name, 'node1') for name in ('registered_before', 'registered_after'))
        for record in records:
            counts = record.get('http', {})
            minimum = 1 if record['phase'] == 'registered_before' else 2
            if (record.get('registered_sha256') != hashes or set(counts) != {'200'}
                    or type(counts['200']) is not int or counts['200'] < minimum):
                raise ValueError('Missing fresh two-host CoreSAN registration')
        if reboot:
            def beats(record, key='heartbeat'):
                values = record.get(key)
                if (not isinstance(values, list) or len(values) != 2 or
                        not all(isinstance(s, str) and datetime.fromisoformat(s).isoformat() == s
                                and len(s) == 19 for s in values)):
                    raise ValueError('Missing controller heartbeat samples')
                return values
            initial, prior, final = map(beats, records)
            observed = beats(records[-1], 'first_after_boot')
            if not all(a <= b <= c < d for a, b, c, d in zip(initial, prior, observed, final)):
                raise ValueError('Stale controller heartbeat after reboot')
        identities = set()
        for guest in guests:
            row = require('coresan_boot', guest)
            identity = row.get('node_sha256', '')
            role = 'Cluster' if guest == 'controller' else 'Server'
            if (row.get('role') != role or row.get('http') != {'200': 1}
                    or row.get('unit') != 'active' or row.get('persistence') != 'open'
                    or row.get('management_uds') != 'listening' or row.get('disk_uds') != 'absent'
                    or type(row.get('volumes')) is not int or row['volumes'] != 0
                    or not re.fullmatch('[a-f0-9]{64}', identity) or identity in identities):
                raise ValueError('Missing or inconsistent installed CoreSAN boot evidence')
            identities.add(identity)
            require('extract_kernel', guest)
            require('serial_login', guest)
            for other in guests:
                if guest != other:
                    require('guest_http', guest, other)
        for host in hosts:
            require('guest_login', 'controller', host)
    elif result['boot'] != 'disk' or not result['slirp']:
        raise ValueError('Inconsistent boot mode')
    return result


REBOOT_STAGES = (('registered_before', 'node1'), ('host_reboot', 'node1'), ('coresan_reboot', 'node1'),
              ('coresan_recheck', 'node2'), ('coresan_recheck', 'controller'), ('registered_after', 'node1'))


def registration_progress(phases, failure, meta):
    """Distinguish initial registration from confirmation after a completed reboot."""
    stage = failure.get('phase')
    node = failure.get('node')
    boot = meta.get('boot')
    # measurements() uses setup for an interrupt outside any active phase.
    # Only the ordered records can establish how far the run actually got.
    gap = failure == dict(phase='setup', node=None, error='interrupted')
    after = gap or stage == 'registered_after'
    if after and (boot != 'serial_kernel' or meta.get('reboot_host') is not True):
        return None
    if stage == 'registered_after' and node != REBOOT_STAGES[-1][1]:
        return None
    if not gap and (stage not in ('register', 'registered_after') or node not in ('node1', 'node2')):
        return None
    if boot not in ('disk', 'serial_kernel'):
        return None
    expected = []
    if boot == 'serial_kernel':
        expected.extend(('coresan_boot', guest, 'passed') for guest in ('node1', 'node2', 'controller'))
    if after:
        expected.extend([('register', 'node1', 'passed'), ('register', 'node2', 'passed'),
                         ('heartbeats', None, 'passed')])
        expected.extend((name, guest, 'passed') for name, guest in REBOOT_STAGES[:-1])
    elif node == 'node2':
        expected.append(('register', 'node1', 'passed'))
    if not gap:
        expected.append((stage, node, 'failed'))
    stages = ('coresan_boot', 'register', 'heartbeats', 'registered_before', 'host_reboot',
              'coresan_reboot', 'coresan_recheck', 'registered_after', 'cleanup')
    actual = [(r.get('phase'), r.get('node'), r.get('status')) for r in phases if r.get('phase') in stages]
    if (actual[:-1] != expected or actual[-1] not in [('cleanup', None, 'passed'), ('cleanup', None, 'failed')]
            or phases[-1].get('phase') != 'cleanup'):
        return None
    if gap:
        if phases[-2].get('phase') != 'coresan_recheck' or any(r.get('status') != 'passed' for r in phases[:-1]):
            return None
        return dict(registered_after='unobserved', host_reboot='passed', cleanup=actual[-1][2],
                    last_successful_coresan=dict(phase='coresan_recheck', node='controller'))
    if phases[-2].get('phase') != stage or any(phases[-2].get(k) != failure.get(k) for k in ('error', 'http')):
        return None
    if after:
        return dict(failed_node=node, failed_phase='registered_after', host_reboot='passed',
                    last_successful_coresan=dict(phase='coresan_recheck', node='controller'), cleanup=actual[-1][2])
    last = dict(phase='coresan_boot', node='controller') if boot == 'serial_kernel' else None
    return dict(failed_node=node, last_successful_coresan=last, host_reboot='not_started', cleanup=actual[-1][2])


def controller_failure_summary(rows):
    if len(rows) < 4:
        return None
    result = rows[-1]
    failure = result.get('failure')
    if (result.get('schema') != 'corevm.iso.v2' or result.get('event') != 'result'
            or result.get('status') != 'failed' or not isinstance(failure, dict)
            or rows[0].get('event') != 'start'
            or not result.get('run') or any(r.get('event') != 'phase' for r in rows[1:-1])
            or any(r['iso_sha256'] != result.get('iso_sha256') for r in rows if 'iso_sha256' in r)
            or any(r.get(k) != result.get(k) for r in rows
                   for k in ('schema', 'run', 'started_unix_ms', 'boot', 'reboot_host', 'slirp'))):
        return None
    summary = registration_progress(rows[1:-1], failure, result)
    return summary if result.get('registration_progress', summary) == summary else None


def registration_diagnostic(rows):
    """Report only matching, allowlisted phase and result labels."""
    if not rows:
        return None
    result = rows[-1]
    if (result.get('schema') != 'corevm.iso.v2' or result.get('event') != 'result'
            or result.get('status') != 'failed' or not isinstance(result.get('failure'), dict)):
        return None
    failure = result['failure']
    stage = failure.get('phase')
    if stage not in REGISTRATION_PHASES:
        return None
    try:
        diagnostic = RegistrationError(failure.get('error'), failure.get('node'))
    except (ValueError, TypeError):
        return None
    if any(row.get('event') == 'phase' and row.get('status') == 'failed'
           and row.get('run') == result.get('run') and row.get('schema') == result['schema']
           and all(row.get(key) == failure[key] for key in ('phase', 'node', 'error'))
           for row in rows[:-1]):
        diagnostic.stage = stage
        return diagnostic.label()
    return None


def boot_failure_summary(rows):
    """Report only observed steps, never infer acceptance from login or cleanup."""
    if not registration_diagnostic(rows) or rows[-1]['failure']['phase'] != 'coresan_boot':
        return None
    result = rows[-1]
    if (rows[0].get('event') != 'start' or not result.get('run')
            or any(r.get(k) != result.get(k) for r in rows
                   for k in ('run', 'schema', 'probe_protocol'))
            or any(r.get('event') != 'phase' for r in rows[1:-1])):
        return None
    phases = rows[1:-1]
    def outcome(stage, node):
        states = [r.get('status') for r in phases if r.get('phase') == stage and r.get('node') == node]
        return states[0] if states in (['passed'], ['failed']) else 'untested'

    summary = {name: outcome('coresan_boot', name) for name in ('node1', 'node2', 'controller')}
    summary['registration'] = 'attempted' if any(r.get('phase') == 'register' for r in phases) else 'skipped'
    summary['cleanup'] = outcome('cleanup', None) if phases[-1].get('phase') == 'cleanup' else 'untested'
    if result['failure']['error'] == 'san_node_id_invalid' and result.get('probe_protocol') != 'framed-v1':
        summary['cause'] = 'legacy_probe_or_uuid'
    return summary


def check_pair_hashes(rows, agent, service):
    """Additional independent pins for a fully verified two-slot CoreSAN run."""
    result = rows[-1]
    if (result.get('schema') != 'corevm.coresan.v1'
            or scenario_name(result) not in ('restart_target_pair', 'restart_target_confirm',
                                             'restart_target_drain', 'restart_target_local_identity', VOLUME_SCENARIO)
            or agent == service):
        raise ValueError('Expected a CoreSAN pair and two distinct binary hashes')
    for key, expected in (('agent_sha256', agent), ('san_sha256', service)):
        if (not re.fullmatch('[0-9a-f]{64}', expected) or result.get(key) != expected
                or any(key in row and row[key] != expected for row in rows)):
            raise ValueError('CoreSAN pair binary hash mismatch')


def unique_fields(pairs):
    fields = dict(pairs)
    if len(fields) != len(pairs):
        raise ValueError('Duplicate metric field')
    return fields


if __name__ == '__main__':
    import argparse
    from pathlib import Path

    parser = argparse.ArgumentParser(description='Verify one ISO or CoreSAN JSONL file or one lab log with ISO_METRIC lines.')
    parser.add_argument('log', type=Path)
    parser.add_argument('--require-scenario', choices=('baseline', 'before_put', 'after_close', 'restart_target', 'restart_target_agent', 'restart_target_pair', 'restart_target_confirm', 'restart_target_drain', 'restart_target_local_identity', VOLUME_SCENARIO, 'generations', 'iso', 'iso_serial', 'iso_reboot'))
    parser.add_argument('--require-iso-sha256', action='store_true', help='Require verified builder checksum')
    parser.add_argument('--check-guest-ovmf', action='store_true', help='Require installed Bookworm firmware files')
    parser.add_argument('--check-san-inventory', action='store_true', help='Require read-only inventory comparison')
    parser.add_argument('--require-first-boot-marker', action='store_true',
                        help='Require pre-boot installer marker and confirmed absence after both boots')
    parser.add_argument('--require-accel', choices=('kvm', 'tcg'))
    parser.add_argument('--require-pair-sha256', nargs=2, action='append', metavar=('AGENT', 'SAN'),
                        help='Require both independent lowercase SHA256 values (agent-tests, vmm-san)')
    parser.add_argument('--require-volumes', nargs=2, action='append', metavar=('A', 'B'),
                        help='Mandatory for restart_target_volumes only. Independent UUIDs in Disk(0), Disk(2) order.')
    args = parser.parse_args()
    if args.require_volumes and len(args.require_volumes) != 1:
        parser.error('Supply --require-volumes exactly once')
    if args.require_pair_sha256 and len(args.require_pair_sha256) != 1:
        parser.error('Supply --require-pair-sha256 exactly once')
    try:
        lines = args.log.read_text().splitlines()
        events = [line.split(' ', 1)[1] for line in lines if line.startswith(('ISO_METRIC ', 'SAN_METRIC '))]
        rows = [json.loads(line, object_pairs_hook=unique_fields) for line in events or lines]
        progress = controller_failure_summary(rows)
        diagnostic = registration_diagnostic(rows)
        if progress:
            label = diagnostic or 'Controller registration unconfirmed'
            parser.error(label + ' ' + json.dumps(progress, separators=(',', ':')))
        if diagnostic:
            summary = boot_failure_summary(rows)
            if summary:
                diagnostic += ' ' + json.dumps(summary, separators=(',', ':'))
            parser.error(diagnostic)
        if (rows and isinstance(rows[-1], dict) and rows[-1].get('scenario') == VOLUME_SCENARIO
                and not args.require_volumes):
            parser.error('restart_target_volumes requires --require-volumes A B')
        result = verify(rows, require_scenario=args.require_scenario, require_accel=args.require_accel,
                        require_volumes=args.require_volumes[0] if args.require_volumes else None,
                        require_first_boot_marker=args.require_first_boot_marker,
                        require_iso_sha256=args.require_iso_sha256, check_san_inventory=args.check_san_inventory,
                        check_guest_ovmf=args.check_guest_ovmf)
    except (OSError, KeyError, TypeError, ValueError, AttributeError):
        parser.error('Failed or incomplete lab run. Inspect phase and result records.')
    if args.require_pair_sha256:
        try:
            check_pair_hashes(rows, *args.require_pair_sha256[0])
        except ValueError as exc:
            parser.error(str(exc))
    if result['schema'] == 'corevm.coresan.v1':
        print('CoreSAN replication verified, migration and HA blocked', scenario_name(result),
              result['accel'], result['duration_ms'], 'ms')
    else:
        if result.get('require_iso_sha256'):
            print('ISO builder checksum matched', result['build_timestamp'])
        if result.get('check_guest_ovmf'):
            print('Bookworm OVMF templates verified on three appliances. UEFI boot and Windows untested.')
        if result.get('check_san_inventory'):
            inventory = next(row for row in rows if row.get('phase') == 'san_inventory')
            print('CoreSAN inventory', inventory['inventory'], inventory['volume_count'], 'disk I/O untested')
        if result.get('require_first_boot_marker'):
            print('CoreSAN installer marker verified before boot and absent after first boot and reboot')
        print('ISO acceptance passed', result['boot'], result['iso_sha256'], result['duration_ms'], 'ms')
