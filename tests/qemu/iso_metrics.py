"""One ISO run, monotonic phase timings and a credential-free JSONL event stream."""
from contextlib import contextmanager, ExitStack
from contextvars import ContextVar
import hashlib
import json
import os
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
        self.meta = dict(schema='corevm.iso.v1', run=secrets.token_hex(12), accel=args.accel,
                         started_unix_ms=time.time_ns() // 1_000_000,
                         boot='serial_kernel' if args.diagnose_network or args.no_slirp or args.shared_nfs
                         else 'disk', slirp=not args.no_slirp, shared_nfs=args.shared_nfs)

    def emit(self, fields):
        line = json.dumps({**self.meta, **fields}, separators=(',', ':'))
        if self.stream is None:
            print('ISO_METRIC', line, flush=True)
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


def identify(iso):
    run = _current.get()
    if run:
        with iso.open('rb') as stream:
            run.meta['iso_sha256'] = hashlib.file_digest(stream, 'sha256').hexdigest()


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


def verify(rows):
    """Check one completed acceptance stream without trusting a lone result line."""
    if len(rows) < 3 or rows[0]['event'] != 'start' or rows[-1]['event'] != 'result':
        raise ValueError('Missing start or result')
    result = rows[-1]
    if result['schema'] != 'corevm.iso.v1' or result['status'] != 'passed' or result['failure'] is not None:
        raise ValueError('ISO acceptance did not pass')
    keys = ('run', 'schema', 'accel', 'boot', 'slirp', 'shared_nfs', 'started_unix_ms')
    if any(row[key] != result[key] for row in rows for key in keys):
        raise ValueError('Mixed runs or settings')
    if len(bytes.fromhex(result['iso_sha256'])) != 32:
        raise ValueError('Missing ISO digest')
    phases = {}
    for row in rows[1:-1]:
        key = (row['phase'], row['node'], row.get('peer'))
        if (row['event'] != 'phase' or row['status'] != 'passed' or key in phases
                or min(row['offset_ms'], row['duration_ms']) < 0
                or row['offset_ms'] + row['duration_ms'] > result['duration_ms']
                or row.get('iso_sha256', result['iso_sha256']) != result['iso_sha256']):
            raise ValueError('Invalid, failed or duplicate phase')
        phases[key] = row

    def require(name, node=None, peer=None):
        if (name, node, peer) not in phases:
            raise ValueError(f'Missing phase {name} {node or ""} {peer or ""}')
        return phases[name, node, peer]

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
    elif result['boot'] != 'disk' or result['shared_nfs'] or not result['slirp']:
        raise ValueError('Inconsistent boot mode')
    if result['shared_nfs']:
        for host in hosts:
            require('nfs_tools', host)
        require('nfs_export', 'controller')
        require('shared_provision', 'node1')
        require('cold_handoff', 'node1', 'node2')
        for name in ('shared_migration', 'nfs_mounts', 'nfs_content', 'target_content'):
            require(name)
    return result


if __name__ == '__main__':
    import argparse
    from pathlib import Path

    parser = argparse.ArgumentParser(description='Verify one ISO JSONL file or one lab log with ISO_METRIC lines.')
    parser.add_argument('log', type=Path)
    try:
        lines = parser.parse_args().log.read_text().splitlines()
        events = [line.removeprefix('ISO_METRIC ') for line in lines if line.startswith('ISO_METRIC ')]
        result = verify([json.loads(line) for line in events or lines])
    except (OSError, KeyError, TypeError, ValueError, AttributeError):
        parser.error('Failed or incomplete ISO run. Inspect phase and result records.')
    print('ISO acceptance passed', result['iso_sha256'], result['duration_ms'], 'ms')
