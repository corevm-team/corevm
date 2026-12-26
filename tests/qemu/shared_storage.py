"""Stopped CoreVM handoff on a disposable controller-local NFSv4 export."""
import hashlib
import json
import re
import secrets
import subprocess
import time

from iso_metrics import phase

SIZE = 1024 * 1024


def serial_boot(root, disk):
    """Read the BIOS installer's ext4 /boot partition without any host mounts."""
    # The installer puts /boot at 2 MiB (512 MiB) and root on partition 4.
    # Only called with newly created, powered-off lab disks.
    boot = root / 'boot.ext4'
    subprocess.run(['qemu-img', 'dd', '-f', 'qcow2', '-O', 'raw', 'bs=1M', 'skip=2',
                    'count=514', f'if={disk}', f'of={boot}'], check=True, timeout=60)
    listing = subprocess.check_output(['debugfs', '-R', 'ls -p /', boot], text=True, timeout=10)
    versions = re.findall(r'/vmlinuz-([a-zA-Z0-9._+-]+)/', listing)
    if len(versions) != 1 or f'/initrd.img-{versions[0]}/' not in listing:
        raise RuntimeError('Expected exactly one installed kernel and matching initrd on vda2')
    options = []
    for option, prefix in [('-kernel', 'vmlinuz'), ('-initrd', 'initrd.img')]:
        target = root / f'{disk.stem}-{prefix}'
        subprocess.run(['debugfs', '-R', f'dump /{prefix}-{versions[0]} {target}', boot],
                       check=True, timeout=30)
        if not target.is_file() or not target.stat().st_size:
            raise RuntimeError(f'Cannot extract installed {prefix}')
        options.extend([option, str(target)])
    boot.unlink()
    return options + ['-append', 'root=/dev/vda4 ro quiet console=tty0 console=ttyS0,115200n8 '
                      'systemd.wants=serial-getty@ttyS0.service']


def provision_export(run, ips, export):
    # All commands go to the three ephemeral guest consoles, never a host shell.
    for index in (0, 1):
        with phase('nfs_tools', f'node{index+1}'):
            run(index, 'command -v mount.nfs && command -v findmnt && command -v sha256sum')
    run(2, f'command -v exportfs && command -v rpc.nfsd && mkdir -m 700 {export} && '
        f'chown 65534:65534 {export} && systemctl start nfs-server.service')
    for ip in ips[:2]:
        run(2, 'if command -v nft >/dev/null && nft list chain inet filter input >/dev/null 2>&1; '
            f'then nft insert rule inet filter input ip saddr {ip} tcp dport 2049 accept; fi && '
            f'exportfs -i -o rw,sync,fsid=0,no_subtree_check,all_squash {ip}:{export}')


def wait_mounts(api, store, cluster, ids, source, mount):
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        ds = api('storage/datastores/' + store)
        if (ds['id'], ds['cluster_id'], ds['store_type'], ds['mount_source'], ds['mount_path']) != (
                store, cluster, 'nfs', source, mount):
            raise RuntimeError('Wrong datastore identity')
        entries = ds['host_mounts']
        if any(m['mount_status'] == 'error' for m in entries):
            raise RuntimeError('Agent rejected NFS mount')
        if (len(entries) == 2 and {m['host_id'] for m in entries} == set(ids)
                and all(m['mounted'] is True and m['mount_status'] == 'mounted' for m in entries)):
            return
        time.sleep(1)
    raise TimeoutError('No confirmed NFS mount on both hosts')


def confirm_handoff(api, vm, ids, task):
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        job = api('tasks/' + task)
        if (job['id'], job['task_type'], job['target_type'], job['target_id']) != (
                task, 'vm.migrate', 'vm', vm):
            raise RuntimeError('Wrong migration task')
        if job['status'] == 'completed' and job['progress_pct'] == 100:
            break
        if job['status'] not in ('pending', 'running'):
            raise RuntimeError('Migration did not complete', job['status'], job.get('error'))
        time.sleep(.5)
    else:
        raise TimeoutError('Migration did not finish')

    status = api(f'vms/{vm}/migration/status')
    if (status['vm_id'] != vm or status['migration_type'] != 'cold'
            or status['status'] != 'completed' or status['owner_host_id'] != ids[1]
            or status['migration_blocked'] is not False or status['vm_operation_active'] is not False
            or status['last_confirmed_step'] != 'source_retired'
            or status['task'] != dict(task_id=task, task_status='completed', progress_pct=100)):
        raise RuntimeError('Unconfirmed cold migration or unresolved operation')
    # This lab always creates a fresh migration. Legacy checkpoints alone
    # cannot prove that the stopped definition was never started.
    details = json.loads(job.get('details_json') or '{}')
    migration = status.get('migration_id')
    if (type(migration) is not int or migration < 1 or details.get('migration_id') != migration
            or details.get('ack_journal_version') != 1 or details.get('migration_type') != 'cold'
            or (details.get('source_host'), details.get('target_host')) != tuple(ids)):
        raise RuntimeError('Migration task does not match the recorded handoff')
    journal = status.get('ack_journal') or {}
    entries = journal.get('entries', [])
    expected = ('reserved target_absent check_target_intent target_checked '
                'check_source_intent source_checked preflight_stopped source_stopped '
                'fence_intent source_fenced install_intent target_installed '
                'target_assigned target_stopped retire_intent source_retired').split()
    if (journal.get('format') != 'v1' or status.get('pending_step', 'missing') is not None
            or [(e.get('seq'), e.get('step')) for e in entries] != list(enumerate(expected, 1))):
        raise RuntimeError('No complete stopped handoff journal')
    recovery = status.get('recovery') or {}
    if (recovery.get('cluster_start_blocked') is not False or recovery.get('ha_blocked') is not False
            or recovery.get('next_checks') != []):
        raise RuntimeError('Unresolved migration recovery checks', recovery.get('next_checks'))
    for label, host, defined, runtime in [('source', ids[0], False, 'absent'),
                                          ('target', ids[1], True, 'stopped')]:
        side = status[label]
        obs = side['observation']
        if (side['host_id'] != host or side['error'] is not None or not obs
                or obs['node'] != host or obs['vm'] != vm or obs['defined'] is not defined
                or obs['runtime'] != runtime or obs['fence'] != {'state': 'clear'}):
            raise RuntimeError(f'Unexpected {label} definition, runtime or fence')
        action, eligibility = ('install', 'possible') if defined else ('retire', 'undefined')
        if (side.get('local_start') != eligibility or side.get('receipt_matches_task') is not True
                or obs.get('receipt') != dict(cold_v1=action, task=task, node=host, vm=vm)):
            raise RuntimeError(f'Unexpected {label} receipt or local start eligibility')
    print('Stopped handoff confirmed', migration, 'source retired, target installed,',
          len(entries), 'journal entries, no pending checks', flush=True)


def migrate(api, run, ips, cluster, ids, template):
    tag = secrets.token_hex(8)
    export = '/srv/corevm-' + tag
    mount = '/mnt/corevm-' + tag
    source = ips[2] + ':/'
    disk = mount + '/test.raw'
    with phase('nfs_export', 'controller'):
        provision_export(run, ips, export)
    with phase('nfs_mounts'):
        store = api('storage/datastores', dict(name='nfs-' + tag, cluster_id=cluster,
                    store_type='nfs', mount_source=source, mount_path=mount,
                    mount_opts='vers=4.2,proto=tcp,rw,hard,actimeo=0,retry=0'))['id']
        wait_mounts(api, store, cluster, ids, source, mount)

    def verify_mount(index):
        run(index, f'test "$(findmnt -rn -o TARGET,SOURCE,FSTYPE -T {mount})" = '
            f'"{mount} {source} nfs4"')

    def check_bytes(content):
        expected = hashlib.sha256(content).hexdigest()
        for index, path in enumerate([disk, disk, export + '/test.raw']):
            if index < 2:
                verify_mount(index)
            out = run(index, f'test -f {path} && test ! -L {path} && sha256sum {path}')
            if not re.search(rf'(?m)^{expected}  {re.escape(path)}\r?$', out):
                raise RuntimeError(f'Disk content mismatch on {ips[index]}')
        return expected

    with phase('nfs_content'):
        for index in (0, 1):
            verify_mount(index)
        # Create on the source, then change the last sector only from the target.
        first, last = secrets.token_hex(32), secrets.token_hex(32)
        run(0, f'set -C; printf %s {first} > {disk} && truncate -s {SIZE} {disk} && sync -f {disk}')
        content = first.encode().ljust(SIZE, b'\0')
        check_bytes(content)
        run(1, f'printf %s {last} | dd of={disk} bs=1 seek={SIZE-len(last)} '
            'conv=notrunc,fsync status=none')
        content = content[:-len(last)] + last.encode()
        digest = check_bytes(content)
        print('Shared NFS verified on both hosts and controller, SHA-256', digest, flush=True)

    config = dict(template, name='shared-' + tag, uuid=secrets.token_hex(16), disk_images=[disk])
    with phase('shared_provision', 'node1'):
        created = api('vms', dict(name=config['name'], cluster_id=cluster, host_id=ids[0], config=config))
        vm = created['id']
        path = 'vms/' + vm

    def inventory(owner):
        view = api(path)
        row = view['vm']
        if ((row['id'], row['cluster_id'], row['host_id'], row['state']) !=
                (vm, cluster, owner, 'stopped') or view['config'] != config):
            raise RuntimeError('Changed VM configuration, owner or power state')

    with phase('cold_handoff', 'node1', peer='node2'):
        inventory(ids[0])
        started = api(path + '/migrate', dict(target_host_id=ids[1], migration_type='cold'))
        if (started['ok'] is not True or started['action'] != 'migration_started'
                or started['migration_type'] != 'cold' or not started['task_id']):
            raise RuntimeError('No cold migration task')
        confirm_handoff(api, vm, ids, started['task_id'])
    with phase('target_content'):
        inventory(ids[1])
        wait_mounts(api, store, cluster, ids, source, mount)
        check_bytes(content)
    print('Stopped cold migration verified node1 -> node2 SHA-256', digest, flush=True)
