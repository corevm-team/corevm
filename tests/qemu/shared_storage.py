"""Boot extraction and independent cold-migration journal checks."""
import json
from pathlib import Path
import re
import struct
import subprocess
import tempfile
import time


def check_first_boot_marker(root, disk):
    """Read only the powered-off disposable install. No host mount or device."""
    with tempfile.TemporaryDirectory(dir=root) as tmp:
        header = Path(tmp) / 'gpt'
        image = Path(tmp) / 'root.ext4'
        subprocess.run(['qemu-img', 'dd', '-f', 'qcow2', '-O', 'raw', 'bs=512', 'count=34',
                        f'if={disk}', f'of={header}'], check=True, timeout=15)
        table = header.read_bytes()
        # The installer uses a standard GPT with root on vda4 after variable swap.
        if (len(table) != 34*512 or table[512:520] != b'EFI PART'
                or struct.unpack_from('<QII', table, 512+72) != (2, 128, 128)):
            raise RuntimeError('Unexpected installer GPT')
        entry = table[1024+3*128:1024+4*128]
        first, last = struct.unpack_from('<QQ', entry, 32)
        length = (last-first+1)*512
        if (entry[56:].decode('utf-16-le').rstrip('\0') != 'root' or first < 34
                or not 0 < length <= 8*1024**3 or last >= 16*1024**3//512):
            raise RuntimeError('Unexpected installed root partition')
        source = dict(driver='raw', offset=first*512, size=length,
                      file=dict(driver='qcow2', file=dict(driver='file', filename=str(disk.resolve()))))
        subprocess.run(['qemu-img', 'convert', '-m', '1', '-O', 'raw', 'json:'+json.dumps(source), image],
                       check=True, timeout=180)
        listing = subprocess.check_output(['debugfs', '-R', 'ls -p /var/lib/vmm-san', image],
                                          text=True, timeout=15)
        validate_marker_listing(listing)


def validate_marker_listing(listing):
    # debugfs ls -p emits /inode/mode/uid/gid/name/size/ including hidden entries.
    entries = []
    for line in listing.splitlines():
        if not line:
            continue
        row = re.fullmatch(r'/[1-9][0-9]*/([0-7]{6})/[0-9]+/[0-9]+/([^/]+)/([0-9]*)/', line)
        if not row:
            raise RuntimeError('Invalid CoreSAN directory listing')
        if row[2] not in ('.', '..'):
            entries.append(row.groups())
    if (len(entries) != 1 or not entries[0][0].startswith('100')
            or entries[0][1:] != ('.corevm-first-boot', '0')):
        raise RuntimeError('Expected only one empty regular CoreSAN installer marker')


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
    return status
