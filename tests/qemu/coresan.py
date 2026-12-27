"""Two disposable Debian nodes. UDS replication evidence never authorizes VM movement."""
import base64
import copy
import hashlib
import json
from pathlib import Path
import re
import secrets
import shlex
import struct
import subprocess
import tarfile
import time
import uuid

from contextlib import ExitStack, contextmanager, nullcontext

import coresan_agent
import iso_metrics
from iso_metrics import phase, http_status, evidence, link_observed, transfer_observed, generation_observed

IPS = ('10.77.0.11', '10.77.0.12')
BASE = tuple(f'http://{ip}:17443' for ip in IPS)
NODES = ('node1', 'node2')
DISK = 'probe.raw'
CHUNK = 4096
OFFSET = 4093
API = 'replication/v1/'
PAIR_DIR = '/run/vmm-san'
PAIR_DIR_OK = f'test ! -L /run && test ! -L {PAIR_DIR} && test -d {PAIR_DIR}'


def require(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def identifier(value):
    require(isinstance(value, str) and str(uuid.UUID(value)) == value and uuid.UUID(value).int,
            'Invalid CoreSAN identifier')
    return value


def canonical(obj):
    return json.dumps(obj, sort_keys=True, separators=(',', ':'), allow_nan=False)


def file_id(volume, path=DISK):
    digest = hashlib.sha256(f'{volume}/{path}'.encode()).digest()
    return int.from_bytes(digest[:8], 'little') & ((1 << 63) - 1)


def chunk_hashes(data):
    image = (bytes(OFFSET) + data).ljust(2 * CHUNK, b'\0')
    return [hashlib.sha256(image[i*CHUNK:(i+1)*CHUNK]).hexdigest() for i in range(2)]


def manifest_hash(fid, version, data):
    size = OFFSET + len(data)
    h = hashlib.sha256(b'CoreSAN-manifest-v1')
    h.update(struct.pack('<qqQQI', fid, version, size, CHUNK, 2))
    for i, digest in enumerate(chunk_hashes(data)):
        h.update(struct.pack('<IB', i, 1))
        h.update(digest.encode())
    return h.hexdigest()


def validate_open(proof, request, pid, version=1):
    expected = dict(format=1, transport='coresan-uds', client_pid=pid,
                    node_id=request['source_node'], volume_id=request['volume_id'],
                    rel_path=request['rel_path'], file_id=str(request['file_id']), version=version)
    for key in ('local_instance_id', 'session_id', 'flush_id'):
        expected[key] = identifier(proof[key])
    epoch = proof['writer_epoch']
    require(type(epoch) is int and 0 <= epoch < 2**63, 'Invalid writer epoch')
    require(canonical(proof) == canonical(dict(expected, writer_epoch=epoch)), 'Wrong UDS binding')


def validate_receipt(receipt, request, proof, data):
    manifest = dict(format=1, request=request, version=proof['version'], writer_epoch=proof['writer_epoch'],
                    flush_id=proof['flush_id'], size_bytes=OFFSET + len(data), chunk_size=CHUNK, chunk_count=2,
                    manifest_sha256=manifest_hash(request['file_id'], proof['version'], data))
    expected = dict(manifest=manifest, receipt_id=identifier(receipt['receipt_id']))
    for key in ('target_epoch', 'target_tick'):
        n = receipt[key]
        require(type(n) is int and 0 <= n < 2**63, 'Invalid target generation')
        expected[key] = n
    require(canonical(receipt) == canonical(expected), 'Unexpected CoreSAN manifest or receipt')


def unique(pairs):
    result = dict(pairs)
    require(len(result) == len(pairs), 'Duplicate JSON field')
    return result


class Guest:
    def __init__(self, index, vm, console, shell):
        self.index, self.vm = index, vm
        self.name, self.ip = NODES[index], IPS[index]
        self.shell = lambda script, timeout: shell(console, script, timeout)
        self.root = self.node = None
        self.pair = False

    def run(self, script, timeout=15):
        try:
            return self.shell(f'cd {self.root} && {{ {script}; }}', timeout)
        except (RuntimeError, OSError):
            raise RuntimeError('Private guest command failed') from None

    def start(self, key, cleanup, agent_hashes=None, pair=False):
        out = self.shell('umask 077; mkdir /lab && cd /lab && tar xf /dev/vdb && '
                         'mktemp -d /var/tmp/coresan.XXXXXXXX', 30)
        self.root = re.search(r'/var/tmp/coresan\.[a-zA-Z0-9]{8}\b', out)[0]
        self.run("test \"$(cat /sys/block/vdb/ro)\" = 1 && command -v curl && "
                 "dev=$(ls /sys/class/net | grep -vx lo) && ip link set \"$dev\" up && "
                 f'ip addr replace {self.ip}/24 dev "$dev" && hostname {self.name}')
        bind = self.ip
        if agent_hashes:
            coresan_agent.check_binaries(self, agent_hashes)
            if self.index == 1 or pair:
                # Only lo and the private QEMU stream exist. The agent requires 127.0.0.1.
                self.run('test "$(ls /sys/class/net | wc -l)" = 2 && ip link set lo up')
                bind = '0.0.0.0'
        config = (f'[server]\nbind="{bind}"\nport=17443\n[data]\ndata_dir="{self.root}/data"\n'
                  f'fuse_root="{self.root}/mounts"\n[peer]\nport=17444\nsecret="{key}"\n'
                  '[benchmark]\nenabled=false\n[dedup]\nenabled=false\n')
        # Backslash escapes, not literal newlines, on the interactive serial console.
        escaped = shlex.quote(config.replace('\n', r'\n'))
        dirs = 'data chunks mounts' if pair else 'data sock chunks mounts'
        self.run(f"umask 077; mkdir {dirs} && printf %b {escaped} >san.toml && "
                 f"printf 'X-CoreSAN-Secret: %s' {key} >header")
        self.pair = pair
        if pair:
            # Create once per disposable guest. Restart must reuse this real directory.
            self.run(f'umask 077; test ! -L /run && test -d /run && test ! -L {PAIR_DIR} && '
                     f'test ! -e {PAIR_DIR} && mkdir -m 700 {PAIR_DIR} && {PAIR_DIR_OK}')
        self.running = False
        cleanup.callback(self.stop)
        self.launch()

    def launch(self):
        setup = (f'{PAIR_DIR_OK} || exit 1; export VMM_SAN_SOCK_DIR={PAIR_DIR}; '
                 if self.pair else 'export VMM_SAN_SOCK_DIR="$PWD/sock"; ')
        self.run(setup +
                 '( /lab/ld-linux-x86-64.so.2 --library-path /lab /lab/vmm-san --config san.toml & '
                 'pid=$!; echo "$pid" >pid; wait "$pid"; echo $? >exit ) </dev/null >service.log 2>&1 & '
                 'for i in {1..50}; do test -s pid && exit 0; sleep .1; done; exit 1')
        self.running = True
        self.run(f"curl -q --noproxy '*' -sf --retry-connrefused --retry 8 --retry-delay 1 "
                 f"--max-time 2 {BASE[self.index]}/api/status >/dev/null", 25)
        status = self.api('status')
        self.node = identifier(status['node_id'])
        require(status['running'] is True and status['hostname'] == self.name, 'Incorrect CoreSAN instance')

    def stop(self, label='coresan_stop'):
        if not self.running:
            return
        with phase(label, self.name):
            self.run('kill -INT "$(cat pid)" && for i in {1..80}; do '
                     'if test -s exit; then test "$(cat exit)" = 0; exit $?; fi; sleep .1; done; exit 1')

            self.running = False

    def restart(self):
        self.stop('target_shutdown')
        with phase('target_restart', self.name):
            previous = self.node
            self.run('mv pid previous.pid && mv exit previous.exit')
            self.launch()
            self.run('test "$(cat pid)" != "$(cat previous.pid)"')
            require(previous == self.node, 'Target identity changed after restart')

    def api(self, path, body=None, expected=200, retry=False, reasons=()):
        post = '' if body is None else " -H 'Content-Type: application/json' --data " + shlex.quote(canonical(body))
        cmd = ("curl -q --noproxy '*' -sS --max-time 5 -H @header -o response -w 'CODE=%{http_code}'"
               + post + f' {BASE[self.index]}/api/{path} && printf " DATA=" && base64 -w0 response')
        raw = self.run(cmd, 8)
        match = re.search(r'CODE=(\d{3}) DATA=([A-Za-z0-9+/=]*)', raw)
        require(match, 'Missing CoreSAN response')
        status = int(match[1])
        http_status(status)
        if expected == 409:
            require(status == 409 and base64.b64decode(match[2], validate=True) in reasons,
                    'Missing explicit CoreSAN rejection')
            return None
        if retry and status == 409:
            return None
        require(status == expected, 'Unexpected CoreSAN response status')
        if not match[2]:
            return {}
        return json.loads(base64.b64decode(match[2], validate=True), object_pairs_hook=unique)

    def io(self, volume, data=None, series=False):
        path = f'sock/{identifier(volume)}.sock'
        self.run(f'for n in {{1..50}}; do test -S {path} && exit 0; sleep .1; done; exit 1')
        if data is not None:
            self.run(f'echo {data[15:].decode()} >nonce; '
                     f'( /lab/coresan-io source {path} <nonce; echo $? >io.exit ) >io.out 2>&1 & '
                     'for i in {1..80}; do grep -q "^IO " io.out && exit 0; '
                     'test ! -e io.exit || exit 1; sleep .1; done; exit 1')
            out = self.run('cat io.out')
        else:
            mode = 'target-series' if series else 'target'
            out = self.run(f'/lab/coresan-io {mode} {path}')
            require('CLOSED' in out, 'Target CLOSE failed')
        return self.parse_io(volume, out, 143 if series else 47)

    def advance(self, volume, version, data):
        require(version in (2, 3) and re.fullmatch(b'[0-9a-f]+', data), 'Invalid generation')
        out = self.run(f'printf %s {data.decode()} >pending && mv pending generation{version} && '
                       f'for n in {{1..80}}; do if test "$(grep -c "^IO " io.out)" = {version}; '
                       'then tail -n 1 io.out; exit $?; fi; test ! -e io.exit || exit 1; sleep .1; done; exit 1')
        return self.parse_io(volume, out, len(data))

    @staticmethod
    def parse_io(volume, out, size):
        found = re.search(rf'IO (\d+) (\d+) ([0-9a-f]{{{size*2}}})\b', out)
        require(found and int(found[1]) == file_id(volume), 'Wrong UDS file ID')
        return int(found[2]), bytes.fromhex(found[3])

    def release(self):
        self.run('touch release && for i in {1..80}; do if test -s io.exit; then '
                 'test "$(cat io.exit)" = 0 && grep -q CLOSED io.out; exit $?; fi; sleep .1; done; exit 1')


def quorum(guests):
    deadline = time.monotonic() + 35
    while time.monotonic() < deadline:
        ready = True
        for a, b in (guests, guests[::-1]):
            status = a.api('status')
            peers = a.api('peers')
            require(status['node_id'] == a.node, 'Replaced CoreSAN instance')
            ready &= (status['quorum_status'] == 'active' and len(peers) == 1
                      and peers[0]['node_id'] == b.node and peers[0]['address'] == BASE[b.index]
                      and peers[0]['status'] == 'online')
        if ready:
            return
        time.sleep(1)
    raise TimeoutError('No two-node CoreSAN quorum')


def provision(guests, key, volume, *, second=None):
    a, b = guests
    require(a.node != b.node, 'Duplicate node identity')
    with phase('coresan_join'):
        for local, peer in (guests, guests[::-1]):
            local.api('peers/join', dict(address=BASE[peer.index], node_id=peer.node, hostname=peer.name,
                                         peer_port=17444, secret=key), expected=201)
        quorum(guests)
    for g in guests:
        with phase('coresan_volume', g.name):
            backends = [(volume, '/chunks')]
            if second is not None:
                backends.append((second, '/chunks-2'))
            for uid, directory in backends:
                reply = g.api('volumes/sync', dict(id=uid, name='lab-'+uid, ftt=1,
                                                   chunk_size_bytes=CHUNK, local_raid='stripe'))
                require(reply['synced'] is True and reply['already_exists'] is False, 'Volume was not new')
                path = g.root + directory
                backend = g.api(f'volumes/{uid}/backends', dict(path=path), expected=201)
                require(backend['node_id'] == g.node and backend['path'] == path
                        and backend['status'] == 'online', 'Unexpected chunk store')
    with phase('coresan_empty_source', a.name):
        a.api('file-meta/sync', dict(volume_id=volume, rel_path=DISK, size_bytes=0, version=0,
                                     chunk_count=0, chunk_size_bytes=CHUNK))


def check_transfers(guests, volume, data, state):
    """The read-only map exposes SQLite chunk_replicas joined to file_chunks."""
    a, b = guests
    snapshot = a.api(f'volumes/{volume}/chunk-map')
    require(snapshot['volume_id'] == volume and snapshot['chunk_size_bytes'] == CHUNK
            and snapshot['used_bytes'] == OFFSET + len(data), 'Wrong chunk map')
    expected = {(node, index): (digest, status)
                for node, status in ((a.node, 'synced'), (b.node, state))
                for index, digest in enumerate(chunk_hashes(data))}
    for row in snapshot['chunks']:
        index = row['chunk_index']
        require(type(index) is int and type(row['file_id']) is int
                and row['file_id'] == file_id(volume) and row['rel_path'] == DISK
                and expected.pop((row['node_id'], index), None) == (row['sha256'], row['state']),
                'Incorrect replica state or checksum')
    require(not expected, 'Missing replica rows')
    transfer_observed(state, 2)


def outage_rejection(guests, request, data):
    a, b = guests
    volume = request['volume_id']
    with phase('pending_before', a.name, peer=b.name):
        check_transfers(guests, volume, data, 'stale')
    with phase('peer_offline', a.name, peer=b.name):
        deadline = time.monotonic() + 35
        while time.monotonic() < deadline:
            peers = a.api('peers')
            require(len(peers) == 1 and peers[0]['node_id'] == b.node
                    and peers[0]['address'] == BASE[b.index], 'Unexpected peer')
            if peers[0]['status'] == 'offline':
                break
            time.sleep(1)
        else:
            raise TimeoutError('CoreSAN did not observe the peer outage')
    with phase('confirm_rejected', a.name, peer=b.name):
        reasons = (b'peer offline or address changed', b'cluster quorum unavailable')
        require(a.api(API+'confirm', request, expected=409, reasons=reasons) is None,
                'Unexpected receipt during outage')
    with phase('pending_after', a.name, peer=b.name):
        check_transfers(guests, volume, data, 'stale')


def confirm_generation(guests, request, path, proof, data, series=False, slot_suffix=None):
    a, b = guests
    version = proof['version']
    suffix = slot_suffix if slot_suffix is not None else ('' if version == 1 else f'_{version}')
    with phase('replication_confirm'+suffix, a.name, peer=b.name):
        deadline = time.monotonic() + 60
        while time.monotonic() + 5 <= deadline:
            receipt = a.api(API+'confirm', request, retry=True)
            if receipt is not None:
                break
            time.sleep(.5)
        else:
            raise TimeoutError('No target confirmation')
        validate_receipt(receipt, request, proof, data)
    with phase('replication_verify'+suffix, b.name):
        b.vm.preview.step(f'CoreSAN · Zielbeleg für Generation {version} prüfen')
        verified = b.api(API+'verify', receipt)
        require(canonical(verified) == canonical(receipt), 'Target receipt changed')
        require(canonical(a.api(path)) == canonical(proof), 'Source FLUSH changed')
        if series:
            generation_observed(version, len(data), hashlib.sha256(data).hexdigest(),
                                receipt['manifest']['manifest_sha256'])
    return receipt


def more_generations(guests, request, path, initial, pid, first):
    a, b = guests
    history = [first]
    flushes = {initial['flush_id']}
    for version, size in [(2, 79), (3, 143)]:
        data = str(version).encode() + secrets.token_hex((size-1)//2).encode()
        with phase(f'uds_source_{version}', a.name):
            a.vm.preview.step(f'CoreSAN · Generation {version}, {size} Byte')
            writer, result = a.advance(request['volume_id'], version, data)
            require(writer == pid and result == data, 'Unexpected writer or source data')
            proof = a.api(path)
            validate_open(proof, request, pid, version)
            require(all(proof[k] == initial[k] for k in ('session_id', 'local_instance_id', 'writer_epoch'))
                    and proof['flush_id'] not in flushes, 'Replaced session or reused FLUSH')
            flushes.add(proof['flush_id'])
        request = dict(request, checkpoint_id=str(uuid.uuid4()))
        receipt = confirm_generation(guests, request, path, proof, data, series=True)
        with phase(f'reject_previous_{version}', b.name):
            for old in history:
                require(receipt['receipt_id'] != old['receipt_id']
                        and old['manifest']['request']['checkpoint_id'] != request['checkpoint_id'],
                        'Reused receipt or checkpoint')
                # VERIFY rejects a superseded pin before rebuilding the manifest.
                require(b.api(API+'verify', old, expected=409,
                              reasons=(b'missing or superseded receipt',)) is None,
                        'Superseded generation accepted')
            history.append(receipt)
    return receipt, data


def replicate(guests, volume, before_put=False, restart=False, series=False, agent_hashes=None):
    require(not agent_hashes or restart, 'Agent requires target restart')
    a, b = guests
    data = b'across-boundary' + secrets.token_hex(16).encode()
    request = dict(checkpoint_id=str(uuid.uuid4()), source_node=a.node, target_node=b.node,
                   volume_id=volume, rel_path=DISK, file_id=file_id(volume))
    path = API + f"open-disks/{volume}/{request['file_id']}"
    a.vm.preview.step('CoreSAN UDS · OPEN, WRITE, FLUSH, READ')
    opened = False
    try:
        with link_outage(guests) if before_put else nullcontext():
            with phase('uds_source', a.name):
                pid, readback = a.io(volume, data)
                opened = True
                require(readback == data, 'Source readback mismatch')
            with phase('open_proof', a.name):
                proof = a.api(path)
                validate_open(proof, request, pid)
            if before_put:
                outage_rejection(guests, request, data)
        if before_put:
            with phase('recovered_flush', a.name):
                require(canonical(a.api(path)) == canonical(proof), 'Changed FLUSH after outage')
        receipt = confirm_generation(guests, request, path, proof, data, series=series)
        if series:
            receipt, data = more_generations(guests, request, path, proof, pid, receipt)
        if restart:
            # Supersede a genuine receipt without changing the open writer or bytes.
            with phase('new_checkpoint', a.name, peer=b.name):
                old = receipt
                request = dict(request, checkpoint_id=str(uuid.uuid4()))
                receipt = a.api(API+'confirm', request)
                validate_receipt(receipt, request, proof, data)
                require(old['receipt_id'] != receipt['receipt_id']
                        and old['manifest']['request']['checkpoint_id'] != request['checkpoint_id'],
                        'Checkpoint did not replace receipt')
                require(canonical(b.api(API+'verify', receipt)) == canonical(receipt),
                        'Replacement receipt mismatch')
                require(canonical(a.api(path)) == canonical(proof), 'Source FLUSH changed')
    finally:
        if opened:
            with phase('uds_close', a.name):
                a.release()
    if before_put:
        with phase('transfer_synced', a.name, peer=b.name):
            check_transfers(guests, volume, data, 'synced')
    if restart:
        b.vm.preview.step('CoreSAN · Zieldienst neu starten und Beleg erneut prüfen')
        b.restart()
        with phase('restart_quorum', b.name):
            quorum(guests)
        with phase('reject_superseded', b.name):
            require(b.api(API+'verify', old, expected=409, reasons=(b'missing or superseded receipt',))
                    is None, 'Superseded receipt accepted')
        with phase('reject_other_volume', b.name):
            foreign = copy.deepcopy(receipt)
            foreign['manifest']['request']['volume_id'] = str(uuid.uuid4())
            require(b.api(API+'verify', foreign, expected=409, reasons=(b'invalid disk or node binding',))
                    is None, 'Incorrect volume accepted')
        with phase('restart_verify', b.name):
            require(canonical(b.api(API+'verify', receipt)) == canonical(receipt),
                    'Target receipt changed after restart')
            if agent_hashes:
                document = canonical(dict(source=a.node, target=b.node, checkpoint=request['checkpoint_id'],
                                          volume=volume, file_id=file_id(volume), size_bytes=OFFSET + len(data),
                                          receipt=receipt)).encode()
                iso_metrics.agent_input(hashlib.sha256(document).hexdigest())
        if agent_hashes:
            with phase('agent_verify', b.name):
                b.vm.preview.step('CoreSAN · aktuellen Beleg über den Zielagenten prüfen')
                digest = coresan_agent.verify(b, agent_hashes, document)
                iso_metrics.agent_input(digest, coresan_agent.MARKER)
    with phase('uds_target', b.name):
        _, readback = b.io(volume, series=True) if series else b.io(volume)
        require(readback == data, 'Target readback mismatch')
        digest = hashlib.sha256(readback).hexdigest()
        evidence(digest, receipt['manifest']['manifest_sha256'])
        print('CoreSAN replication verified, payload SHA-256', digest, flush=True)


def network(root, i):
    endpoint = root / 'san-lan'
    return ['-netdev', f"stream,id=lan,server={'on' if i == 0 else 'off'},addr.type=unix,addr.path={endpoint}",
            '-device', f'virtio-net-pci,id=sanport,netdev=lan,mac=52:54:00:77:00:{11+i}']


def set_link(stream, up):
    # Match the reply explicitly, including after a lost down acknowledgement.
    tag = 'san-up' if up else 'san-down'
    request = dict(execute='set_link', arguments=dict(name='sanport', up=up), id=tag)
    stream.write(canonical(request).encode() + b'\n')
    stream.flush()
    while True:
        response = json.loads(stream.readline())
        if 'event' in response or (up and response.get('id') == 'san-down'):
            continue
        require(response == {'id': tag, 'return': {}}, 'QMP link command failed')
        return


def interrupt_link(guests, command=set_link):
    """Network observation only, after both UDS sessions closed. No HA action."""
    with link_outage(guests, command):
        pass


@contextmanager
def link_outage(guests, command=None):
    if command is None:
        command = set_link
    a, b = guests

    def observe(up):
        carrier = int(up)
        # A failed HTTP request alone could be a service error. Wait for
        # virtio carrier convergence and accept only transport failures.
        script = ('dev=$(ls /sys/class/net | grep -vx lo) && '
                  'for i in {1..30}; do state=$(cat "/sys/class/net/$dev/carrier") || exit 1; '
                  f'test "$state" = {carrier} && break; sleep .1; done; '
                  f'test "$state" = {carrier} || exit 1; '
                  "curl -q --noproxy '*' -s --max-time 2 -o /dev/null "
                  f"-w 'HTTP=%{{http_code}}' {BASE[1]}/api/status; echo RC=$?")
        for _ in range(6 if up else 1):
            out = a.run(script)
            if up and out.endswith('HTTP=200RC=0'):
                link_observed(carrier, 200)
                return
            if not up and out.endswith(('HTTP=000RC=7', 'HTTP=000RC=28')):
                link_observed(carrier, 0)
                return
            if up:
                time.sleep(.5)
        raise RuntimeError('Unexpected peer connectivity')

    with phase('link_baseline', a.name, peer=b.name):
        a.vm.preview.step('CoreSAN · Private Verbindung prüfen')
        observe(True)
    try:
        with phase('link_down', a.name, peer=b.name):
            a.vm.preview.step('CoreSAN · Private Verbindung kurz unterbrechen')
            command(a.vm, up=False)
            observe(False)
        yield
    finally:
        with phase('link_restore', a.name, peer=b.name):
            command(a.vm, up=True)
            observe(True)
            quorum(guests)
            a.vm.preview.step('CoreSAN · Verbindung und Quorum wiederhergestellt')


def pack(root, binary, agent=None):
    helper = root / 'coresan-io'
    require(binary.is_file() and not binary.is_symlink(), 'Expected regular vmm-san binary')
    if agent is not None:
        require(agent.is_file() and not agent.is_symlink() and not agent.samefile(binary),
                'Expected a separate regular agent test binary')
    subprocess.run(['cc', '-static', '-Wall', '-Wextra', '-Werror', '-O2',
                    Path(__file__).with_name('coresan_io.c'), '-o', helper], check=True, timeout=60)
    lib = Path('/usr/lib/x86_64-linux-gnu')
    files = [lib / n for n in ('ld-linux-x86-64.so.2', 'libc.so.6', 'libgcc_s.so.1', 'libm.so.6', 'libfuse3.so.4')]
    with tarfile.open(root / 'tools.tar', 'w', dereference=True) as tar:
        tar.add(binary, 'vmm-san', recursive=False)
        if agent is not None:
            tar.add(agent, 'agent-tests', recursive=False)
        for file in [helper, *files]:
            tar.add(file, file.name, recursive=False)


def run(root, stack, args, qemu, shell):
    from iso_metrics import identify
    pair = getattr(args, 'coresan_pair', False)
    inventory = getattr(args, 'volume_pair', None)
    if getattr(args, 'coresan_volumes', None) is not None:
        require(pair and inventory and [d.volume for d in inventory.bindings] == args.coresan_volumes,
                'Missing pinned CoreSAN lab volumes')
    with phase('coresan_payload'):
        agent = getattr(args, 'coresan_agent', None)
        pack(root, args.coresan, agent)
        agent_hashes = None
        if agent is not None:
            agent_hashes = coresan_agent.payload_hashes(root / 'tools.tar')
            iso_metrics.agent_payload(*agent_hashes)
        else:
            identify(args.coresan, 'san_sha256')
        disks = [root / (name + '.qcow2') for name in NODES]
        for disk in disks:
            qemu['overlay'](args.image, disk)
    guests = []
    consoles = []
    for i, disk in enumerate(disks):
        with phase('launch', NODES[i]):
            options = [*network(root, i), '-no-reboot', '-drive',
                       f'file={root}/tools.tar,if=virtio,format=raw,readonly=on']
            vm, console = qemu['node'](stack, disk, args.accel, 'CoreSAN · '+NODES[i], options)
            guests.append(Guest(i, vm, console, shell))
            consoles.append(console)

    key = secrets.token_hex(32)
    volume = inventory.bindings[0].volume if inventory else str(uuid.uuid4())
    with ExitStack() as cleanup:
        for guest, console in zip(guests, consoles):
            with phase('coresan_start', guest.name):
                guest.vm.preview.step('Privates Gastnetz und CoreSAN starten')
                qemu['login'](console)
                console.sendall(b"stty -echo; PS1=''; echo SHELL-$$\r")
                qemu['expect'](console, rb'SHELL-\d+', 15)
                guest.start(key, cleanup, agent_hashes, pair=pair)
        if inventory:
            from coresan_volume_setup import provision_volumes
            provision_volumes(guests, key, inventory)
        else:
            provision(guests, key, volume)
        if pair:
            from coresan_pair import replicate_pair
            replicate_pair(guests, volume, agent_hashes, inventory=inventory)
        else:
            replicate(guests, volume, args.interrupt_before_put, args.restart_target, args.generations, agent_hashes)
        if args.interrupt_link:
            interrupt_link(guests)
    for guest in guests:
        guest.vm.preview.finish(True, 'Replikation geprüft, Migration und HA gesperrt')
