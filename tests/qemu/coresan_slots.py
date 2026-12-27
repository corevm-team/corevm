"""Isolated two-image CoreSAN lab helpers. The existing single-image agent uses its own schema."""
from copy import deepcopy
from dataclasses import dataclass
import base64
import hashlib
import json
import re
import shlex

import coresan as san
import coresan_agent as agent


def _file_id(volume, path):
    digest = hashlib.sha256(f'{volume}/{path}'.encode()).digest()
    return int.from_bytes(digest[:8], 'little') & ((1 << 63) - 1)


@dataclass(frozen=True)
class LabDisk:
    """VM inventory, lab write and current checked source OPEN/FLUSH, independent of receipts."""
    slot: int
    volume: str
    rel_path: str
    file_id: int
    data: bytes
    version: int
    writer_epoch: int
    flush_id: str


def expected_pair(*, source, target, checkpoint, disks, confirmed, verified):
    """Build both agent expectations in VM order or reject the entire batch.

    confirmed and verified are ordered /confirm and target /verify responses.
    Never reorder by receipt fields or infer the expected source state from them.
    """
    for value in (source, target, checkpoint):
        san.identifier(value)
    san.require(source != target, 'Identical CoreSAN nodes')
    for pair in (disks, confirmed, verified):
        san.require(isinstance(pair, (list, tuple)) and len(pair) == 2, 'Expected two CoreSAN slots')

    result = []
    for slot, disk, receipt, current in zip((0, 2), disks, confirmed, verified):
        san.require(isinstance(disk, LabDisk) and type(disk.slot) is int and disk.slot == slot,
                    'Wrong CoreSAN VM slot order')
        volume = san.identifier(disk.volume)
        path = disk.rel_path
        san.require(isinstance(path, str) and len(path.encode()) <= 4096 and path.isprintable()
                    and all(part not in ('', '.', '..') for part in path.split('/')),
                    'Invalid CoreSAN relative path')
        # vmm-san storage::chunk::deterministic_file_id, independently of /confirm.
        fid = _file_id(volume, path)
        san.require(type(disk.file_id) is int and disk.file_id == fid, 'Wrong CoreSAN file ID')
        san.require(isinstance(disk.data, bytes) and san.CHUNK < san.OFFSET + len(disk.data) <= 2 * san.CHUNK,
                    'Expected two CoreSAN lab chunks')
        san.require(all(type(n) is int and 0 < n < 2**63 for n in (disk.version, disk.writer_epoch)),
                    'Invalid CoreSAN source generation')
        proof = dict(version=disk.version, writer_epoch=disk.writer_epoch, flush_id=san.identifier(disk.flush_id))
        request = dict(checkpoint_id=checkpoint, source_node=source, target_node=target,
                       volume_id=volume, rel_path=path, file_id=fid)
        san.require(isinstance(receipt, dict) and {'receipt_id', 'target_epoch', 'target_tick'} <= receipt.keys(),
                    'Incomplete CoreSAN confirmation')
        san.validate_receipt(receipt, request, proof, disk.data)
        san.require(san.canonical(current) == san.canonical(receipt), 'Changed CoreSAN verification')
        result.append(dict(slot=slot, source=source, target=target, checkpoint=checkpoint,
                           volume=volume, rel_path=path, file_id=fid, size_bytes=san.OFFSET + len(disk.data),
                           receipt=deepcopy(receipt)))

    a, b = disks
    san.require(a.file_id != b.file_id and a.rel_path != b.rel_path and a.flush_id != b.flush_id
                and confirmed[0]['receipt_id'] != confirmed[1]['receipt_id'], 'Duplicate CoreSAN evidence')
    return result


_PATHS = ('probe.raw', 'second.raw')
_LIMIT = 32 * 1024
_UNSET = 'unset http_proxy https_proxy all_proxy HTTP_PROXY HTTPS_PROXY ALL_PROXY VMM_SAN_SOCK_DIR'
_LOADER = '/lab/ld-linux-x86-64.so.2 --library-path /lab /lab/agent-tests'


def _guest(guest, index):
    san.require(guest.index == index and guest.name == ('node1', 'node2')[index]
                and re.fullmatch(r'/var/tmp/coresan\.[a-zA-Z0-9]{8}', guest.root or ''),
                'Wrong CoreSAN pair guest')


def _upload(guest, document):
    """Publish once, after validating all bytes. A failed transfer cannot start a test."""
    san.require(isinstance(document, bytes) and 0 < len(document) <= _LIMIT, 'Invalid pair input size')
    guest.run('umask 077; set -C; test -f header && test ! -L header && '
              'for f in pair.part pair.json ready.tmp ready.json release pair.abort pair.exit pair.pid pair.out pair.err pair.supervisor opened.json; do '
              'test ! -e "$f" && test ! -L "$f" || exit 1; done && : >pair.part')
    for offset in range(0, len(document), 2048):
        chunk = base64.b64encode(document[offset:offset+2048]).decode('ascii')
        guest.run(f'test -f pair.part && test ! -L pair.part && '
                  f'test "$(wc -c <pair.part)" = {offset} && printf %s {chunk} | base64 -d >>pair.part')
    digest = hashlib.sha256(document).hexdigest()
    result = guest.run('test -f pair.part && test ! -L pair.part && '
                       f'test "$(wc -c <pair.part)" = {len(document)} && '
                       f'printf "%s  pair.part\\n" {digest} | sha256sum -c --status && '
                       'ln -T pair.part pair.json && rm pair.part && echo PAIR_INPUT_OK')
    san.require(result == 'PAIR_INPUT_OK', 'Unconfirmed CoreSAN pair input')


def _prepare(guest, hashes, document, index, inventory=None):
    _guest(guest, index)
    san.require(len(hashes) == 2 and hashes[0] != hashes[1]
                and all(re.fullmatch('[a-f0-9]{64}', value) for value in hashes), 'Invalid pair hashes')
    san.require(isinstance(document, bytes) and 0 < len(document) <= _LIMIT, 'Invalid pair input size')
    try:
        obj = json.loads(document.decode('utf-8'), object_pairs_hook=san.unique)
        fields = {'source', 'target', 'volumes' if inventory else 'volume', 'checkpoint', 'data'}
        if index:
            fields.add('slots')
        san.require(isinstance(obj, dict) and obj.keys() == fields, 'Wrong pair fields')
        if inventory:
            volumes = [pin.volume for pin in inventory.bindings]
            san.require(obj['volumes'] == volumes, 'Wrong pair volume order')
        else:
            volumes = [san.identifier(obj['volume'])] * 2
        for field in ('source', 'target', 'checkpoint'):
            san.identifier(obj[field])
        data = obj['data']
        san.require(obj['source'] != obj['target'] and obj[('source', 'target')[index]] == guest.node
                    and isinstance(data, list) and len(data) == 2 and data[0] != data[1]
                    and all(re.fullmatch('[a-fA-F0-9]{48}', value) for value in data), 'Wrong pair data')
        if index:
            slots = obj['slots']
            san.require(isinstance(slots, list) and len(slots) == 2, 'Wrong pair slots')
            flushes, receipts = set(), set()
            for i, item in enumerate(slots):
                san.require(item.keys() == {'slot', 'source', 'target', 'volume', 'checkpoint',
                                           'file_id', 'rel_path', 'size_bytes', 'receipt'}
                            and all(item[k] == obj[k] for k in ('source', 'target', 'checkpoint'))
                            and item['volume'] == volumes[i]
                            and type(item['slot']) is int and item['slot'] == 2*i
                            and item['rel_path'] == _PATHS[i]
                            and type(item['size_bytes']) is int and item['size_bytes'] == san.OFFSET + 48
                            and type(item['file_id']) is int and item['file_id'] > 0
                            and item['file_id'] == _file_id(volumes[i], _PATHS[i]), 'Wrong pair slot')
                # Check the serialized bindings. Only expected_pair can compare
                # against independent source OPENs and live target replies.
                receipt = item['receipt']
                manifest = receipt['manifest']
                request = dict(checkpoint_id=obj['checkpoint'], source_node=obj['source'],
                               target_node=obj['target'], volume_id=volumes[i],
                               rel_path=_PATHS[i], file_id=item['file_id'])
                for key in ('version', 'writer_epoch'):
                    n = manifest[key]
                    san.require(type(n) is int and 0 < n < 2**63, 'Invalid pair generation')
                san.validate_receipt(receipt, request, manifest, data[i].encode())
                flushes.add(san.identifier(manifest['flush_id']))
                receipts.add(receipt['receipt_id'])
            san.require(len(flushes) == len(receipts) == 2, 'Repeated pair evidence')
    except (ValueError, KeyError, TypeError, AttributeError, RecursionError, RuntimeError):
        raise RuntimeError('Invalid CoreSAN pair document') from None
    guest.run(f'printf "%s  /lab/vmm-san\\n%s  /lab/agent-tests\\n" {hashes[0]} {hashes[1]} '
              '| sha256sum -c --status', 30)
    _upload(guest, document)
    return obj


def _command(role):
    return (f'{_LOADER} --exact agent::open_guest::guest_coresan_pair_{role} '
            '--ignored --nocapture --test-threads=1')


def _check(guest, role, prefix, timeout, inventory=None):
    marker = {'source': 'AGENT_PAIR_SOURCE_OK slots=2',
              'target': 'AGENT_PAIR_TARGET_LOCAL_IDENTITY_V1_OK slots=2'}[role]
    if inventory:
        marker = f'AGENT_PAIR_{role.upper()}_VOLUMES_V1_OK slots=2'
    check = (agent.CHECK.replace(agent.TEST, f'agent::open_guest::guest_coresan_pair_{role}')
             .replace(agent.MARKER, marker).replace('agent.out', 'pair.out'))
    result = guest.run(prefix + ' && test -f pair.err && { grep -q AGENT_ pair.err; test "$?" = 1; }'
                       ' && ' + check, timeout)
    san.require(result == marker, 'Missing CoreSAN pair marker')
    return result


def _opens(raw, obj, inventory=None):
    try:
        pid, encoded = raw.split()
        records = json.loads(base64.b64decode(encoded, validate=True).decode('utf-8'),
                             object_pairs_hook=san.unique)
        san.require(isinstance(records, list) and len(records) == 2 and re.fullmatch('[1-9][0-9]*', pid),
                    'Wrong pair readiness')
        volumes = [pin.volume for pin in inventory.bindings] if inventory else [obj['volume']] * 2
        for path, volume, proof in zip(_PATHS, volumes, records):
            expected = dict(format=1, transport='coresan-uds', client_pid=int(pid), node_id=obj['source'],
                            volume_id=volume, rel_path=path, file_id=str(_file_id(volume, path)))
            for key in ('local_instance_id', 'session_id', 'flush_id'):
                expected[key] = san.identifier(proof[key])
            for key in ('version', 'writer_epoch'):
                n = proof[key]
                san.require(type(n) is int and 0 < n < 2**63, 'Wrong pair generation')
                expected[key] = n
            san.require(san.canonical(proof) == san.canonical(expected), 'Wrong pair OPEN')
        for key in ('session_id', 'flush_id'):
            san.require(records[0][key] != records[1][key], 'Repeated pair identity')
        return records
    except (TypeError, ValueError, KeyError, RecursionError, RuntimeError):
        raise RuntimeError('Invalid CoreSAN pair readiness') from None


def abort_source(guest):
    """For the orchestrator's finally block if it fails between start and finish."""
    _guest(guest, 0)
    guest.run('test -s pair.exit || { umask 077; set -C; { test -f pair.abort || : >pair.abort; } && '
              'for i in {1..50}; do test -s pair.exit && exit 0; sleep .1; done; exit 1; }', 8)


def start_source(guest, hashes, document, inventory=None):
    obj = _prepare(guest, hashes, document, 0, inventory)
    # A private bash owns one job. Never signal a PID read from a guest file.
    # GNU timeout bounds the entire process group even on a lost serial link.
    supervisor = (_command('source') + ' >pair.out 2>pair.err & child=$!; echo "$child" >pair.pid; '
                  'while kill -0 "$child"; do '
                  'if test -e pair.abort; then kill -KILL %1; break; fi; sleep .1; done; wait "$child"')
    try:
        raw = guest.run(f'umask 077; {_UNSET}; ( timeout -k 2 180 bash -c {shlex.quote(supervisor)}; '
                        'echo $? >pair.exit ) </dev/null >pair.supervisor 2>&1 & '
                        'for i in {1..300}; do test ! -e pair.exit || exit 1; '
                        'if test -f ready.json; then test ! -L ready.json && '
                        'test "$(wc -c <ready.json)" -le 32768 && cat pair.pid && base64 -w0 ready.json; '
                        'exit $?; fi; sleep .1; done; exit 1', 38)
        return _opens(raw, obj, inventory)
    except BaseException:
        abort_source(guest)
        raise


def finish_source(guest, inventory=None):
    _guest(guest, 0)
    try:
        _check(guest, 'source', 'umask 077; set -C; test ! -e pair.exit && : >release && '
               'for i in {1..300}; do test -s pair.exit && break; sleep .1; done && '
               'test "$(cat pair.exit)" = 0', 38, inventory)
    except BaseException:
        abort_source(guest)
        raise


def check_target(guest, hashes, document, inventory=None):
    _prepare(guest, hashes, document, 1, inventory)
    return _check(guest, 'target', f'umask 077; {_UNSET}; timeout -k 2 30 {_command("target")} '
           '>pair.out 2>pair.err', 38, inventory)


def opened_identities(guest, inventory):
    # The target agent publishes the observed OPEN IDs only after both CLOSEs.
    _guest(guest, 1)
    raw = guest.run('test -f opened.json && test ! -L opened.json && '
                    'test "$(wc -c <opened.json)" -le 256 && head -c 257 opened.json | base64 -w0')
    try:
        records = json.loads(base64.b64decode(raw, validate=True).decode('ascii'))
        expected = [[pin.volume, pin.file_id] for pin in inventory.bindings]
        san.require(san.canonical(records) == san.canonical(expected), 'Unexpected target OPEN IDs')
        return [r[0] for r in records], [r[1] for r in records]
    except (ValueError, TypeError, RecursionError):
        raise RuntimeError('Invalid target OPEN records') from None
