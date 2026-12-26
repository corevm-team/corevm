"""One ISO or CoreSAN run, monotonic phase timings and a credential-free JSONL event stream."""
from contextlib import contextmanager, ExitStack
from contextvars import ContextVar
import hashlib
import json
import os
import re
import secrets
import subprocess
import time

_current = ContextVar('iso_run', default=None)
_active = ContextVar('iso_phase', default=None)


def error_kind(exc):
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


class Run:
    def __init__(self, args, stream):
        self.stream = stream
        self.start = time.monotonic_ns()
        self.failure = None
        self.launches = {}
        self.meta = dict(schema='corevm.iso.v2', run=secrets.token_hex(12), accel=args.accel,
                         started_unix_ms=time.time_ns() // 1_000_000,
                         boot='serial_kernel' if args.diagnose_network or args.no_slirp
                         else 'disk', slirp=not args.no_slirp)
        if getattr(args, 'coresan', None):
            self.meta.update(schema='corevm.coresan.v1', boot='debian_overlay', slirp=False,
                             interrupt_link=args.interrupt_link, migration='blocked', ha='blocked',
                             replication='unverified')
            if getattr(args, 'interrupt_before_put', False):
                self.meta['scenario'] = 'before_put'
            elif getattr(args, 'restart_target', False):
                self.meta['scenario'] = 'restart_target'

    def emit(self, fields):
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


def identify(iso, field="iso_sha256"):
    run = _current.get()
    if run:
        with iso.open('rb') as stream:
            run.meta[field] = hashlib.file_digest(stream, 'sha256').hexdigest()


def evidence(payload, manifest):
    run = _current.get()
    if run:
        run.meta.update(replication='verified', payload_sha256=payload, manifest_sha256=manifest)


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


def failed_check(error='check_failed'):
    fields = _active.get()
    if fields is None:
        return
    fields.update(status='failed', error=error)
    run = _current.get()
    if run.failure is None:
        run.failure = {key: fields[key] for key in ('phase', 'node', 'peer', 'error', 'http') if key in fields}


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
        error = 'busy' if name == 'lock' and isinstance(exc, SystemExit) else error_kind(exc)
        failed_check(error)
        raise
    finally:
        _active.reset(token)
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


def verify(rows, *, require_scenario=None, require_accel=None):
    """Check one completed acceptance stream without trusting a lone result line."""
    if len(rows) < 3 or rows[0]['event'] != 'start' or rows[-1]['event'] != 'result':
        raise ValueError('Missing start or result')
    result = rows[-1]
    san = result['schema'] == 'corevm.coresan.v1'
    if result['schema'] not in ('corevm.iso.v2', 'corevm.coresan.v1') or result['status'] != 'passed' or result['failure'] is not None:
        raise ValueError('Lab acceptance did not pass')
    if require_scenario and scenario_name(result) != require_scenario:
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

    if san:
        a, b = 'node1', 'node2'
        expected = [require('lock'), require('setup'), require('coresan_payload')]
        for name in ('launch', 'coresan_start'):
            expected.extend(require(name, node) for node in (a, b))
        expected.append(require('coresan_join'))
        expected.extend(require('coresan_volume', node) for node in (a, b))
        scenario = result.get('scenario', 'baseline')
        if scenario not in ('baseline', 'before_put', 'restart_target') or (
                scenario != 'baseline' and result['interrupt_link']):
            raise ValueError('Invalid CoreSAN scenario')

        def link(name):
            row = require(name, a, b)
            observation = (row.get('carrier'), row.get('peer_http'))
            if (any(type(n) is not int for n in observation)
                    or observation != ((0, 0) if name == 'link_down' else (1, 200))):
                raise ValueError('Missing carrier or peer HTTP observation')
            expected.append(row)

        expected.append(require('coresan_empty_source', a))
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
        if scenario == 'restart_target':
            expected.append(require('new_checkpoint', a, b))
        expected.append(require('uds_close', a))
        if scenario == 'before_put':
            expected.append(require('transfer_synced', a, b))
        if scenario == 'restart_target':
            expected.extend(require(name, b) for name in
                            ('target_shutdown', 'target_restart', 'restart_quorum',
                             'reject_superseded', 'reject_other_volume', 'restart_verify'))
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
            elif name == 'new_checkpoint':
                required = {'200': 3}
            elif name in ('confirm_rejected', 'reject_superseded', 'reject_other_volume'):
                required = {'409': 1}
            elif name == 'coresan_volume':
                required = {'200': 1, '201': 1}
            elif name == 'replication_confirm':
                required = {'200': 1}
                if '409' in responses:
                    required['409'] = responses['409']
            elif name == 'replication_verify':
                required = {'200': 2}
            elif name in ('coresan_start', 'coresan_empty_source', 'open_proof',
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
    if result['boot'] == 'serial_kernel':
        require('guest_network')
        require('local_disk', 'node1')
        for guest in guests:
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
    parser.add_argument('--require-scenario', choices=('baseline', 'before_put', 'after_close', 'restart_target', 'iso'))
    parser.add_argument('--require-accel', choices=('kvm', 'tcg'))
    args = parser.parse_args()
    try:
        lines = args.log.read_text().splitlines()
        events = [line.split(' ', 1)[1] for line in lines if line.startswith(('ISO_METRIC ', 'SAN_METRIC '))]
        result = verify([json.loads(line, object_pairs_hook=unique_fields) for line in events or lines],
                        require_scenario=args.require_scenario, require_accel=args.require_accel)
    except (OSError, KeyError, TypeError, ValueError, AttributeError):
        parser.error('Failed or incomplete lab run. Inspect phase and result records.')
    if result['schema'] == 'corevm.coresan.v1':
        print('CoreSAN replication verified, migration and HA blocked', scenario_name(result),
              result['accel'], result['duration_ms'], 'ms')
    else:
        print('ISO acceptance passed', result['iso_sha256'], result['duration_ms'], 'ms')
