"""Read-only guest probe for a freshly installed Bookworm appliance."""
import http.client
import json
import os
from pathlib import Path
import stat
import sqlite3
from contextlib import closing
import subprocess
import sys
import time
import tomllib
import uuid


def require(ok, reason):
    if not ok:
        raise RuntimeError(reason)


def systemctl(*args):
    return subprocess.check_output(['systemctl', *args, 'vmm-san.service'], text=True,
                                   timeout=5, stderr=subprocess.DEVNULL).strip()


def status():
    connection = http.client.HTTPConnection('127.0.0.1', 7443, timeout=4)
    try:
        connection.request('GET', '/api/status')
        response = connection.getresponse()
        require(response.status == 200, 'api')
        return json.load(response)
    finally:
        connection.close()


def inspect_boot(role, name, root=Path('/')):
    config = root / 'etc/vmm'
    require(tomllib.loads((config/'appliance.toml').read_text())['role'] == role
            and role in ('Server', 'Cluster'), 'role')
    try:
        require(systemctl('is-enabled') == 'enabled', 'unit')
        for _ in range(60):
            if systemctl('show', '-p', 'ActiveState', '--value') == 'active':
                break
            time.sleep(1)
        else:
            raise RuntimeError('unit')
    except subprocess.SubprocessError:
        raise RuntimeError('unit') from None
    pid = systemctl('show', '-p', 'MainPID', '--value')
    require(pid.isdecimal() and int(pid) > 1, 'pid')
    proc = root / 'proc' / pid
    require(os.readlink(proc/'exe') == '/opt/vmm/vmm-san', 'process')
    settings = tomllib.loads((config/'vmm-san.toml').read_text())
    require(settings['data']['data_dir'] == '/var/lib/vmm-san' and settings['server']['port'] == 7443,
            'config')
    data = root / 'var/lib/vmm-san'
    db = data / 'vmm-san.db'
    marker = data / '.corevm-first-boot'
    require(data.resolve(strict=True) == data and db.is_file() and not db.is_symlink()
            and db.stat().st_size >= 512, 'persistence')
    try:
        marker.lstat()
    except FileNotFoundError:
        pass
    else:
        raise RuntimeError('marker')
    try:
        with db.open('rb') as stream:
            require(stream.read(16) == b'SQLite format 3\0', 'header')
    except OSError:
        raise RuntimeError('db_read') from None
    targets = set()
    for fd in (proc/'fd').iterdir():
        try:
            targets.add(os.readlink(fd))
        except FileNotFoundError:
            pass  # Short-lived connections can close during enumeration.
    require('/var/lib/vmm-san/vmm-san.db' in targets, 'active_db')
    runtime = root / 'run/vmm-san'
    sock = runtime / 'mgmt.sock'
    require(runtime.resolve(strict=True) == runtime and stat.S_ISSOCK(sock.lstat().st_mode)
            and list(runtime.glob('*.sock')) == [sock], 'sockets')
    listeners = [line.split() for line in (root/'proc/net/unix').read_text().splitlines()]
    require(any(row[3:6] == ['00010000', '0001', '01'] and row[7:] == ['/run/vmm-san/mgmt.sock']
                and f'socket:[{row[6]}]' in targets for row in listeners), 'management')
    tcp = [line.split() for line in (root/'proc/net/tcp').read_text().splitlines()]
    require(any(len(row) > 9 and row[1] == '00000000:1D13' and row[3] == '0A'
                and f'socket:[{row[9]}]' in targets for row in tcp), 'tcp')
    try:
        info = status()
        require(isinstance(info, dict), 'api')
    except TimeoutError:
        # ExecStartPost gates activation. A slow response after active carries
        # no identity evidence. Never retry a returned but contradictory ID.
        raise RuntimeError('api_timeout') from None
    except (OSError, http.client.HTTPException, ValueError):
        raise RuntimeError('api') from None
    require(info.get('running') is True, 'unit')
    require(info.get('hostname') == name and info.get('volumes') == [], 'identity')
    require(isinstance(info.get('node_id'), str) and info['node_id'].strip(), 'missing_id')
    try:
        node = uuid.UUID(info['node_id'])
    except ValueError:
        raise RuntimeError('node_id') from None
    require(node.int and str(node) == info['node_id'], 'node_id')
    # Read the committed setting through SQLite, including any live WAL.
    # immutable=1 would silently ignore recent commits in the WAL.
    try:
        with closing(sqlite3.connect(db.as_uri() + '?mode=ro', uri=True, timeout=3)) as conn:
            conn.execute('PRAGMA query_only=ON')
            saved = conn.execute("SELECT value FROM node_settings WHERE key='node_id'").fetchall()
    except sqlite3.Error:
        raise RuntimeError('db_read') from None
    require(saved == [(str(node),)], 'stored_id')
    require(systemctl('show', '-p', 'MainPID', '--value') == pid, 'unstable')
    return str(node)


if __name__ == '__main__':
    try:
        print('SAN-BOOT', inspect_boot(sys.argv[1], sys.argv[2]))
    except Exception as exc:
        # Never print configuration, raw API results or OS exception details.
        print('SAN-FAIL', str(exc) if type(exc) is RuntimeError else 'unavailable')
        sys.exit(1)
