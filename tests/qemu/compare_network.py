"""Offline comparison of two lab.py diagnostic logs. No QEMU or network access."""
import argparse
import re
from pathlib import Path

from lab import IPS, MACS, NAMES
from network_check import ip_config


def results(log, probe):
    modes = re.findall(r'^SLIRP (\S+)', log, re.M)
    if modes != (['10.77.0.2,'] if probe else ['disabled']):
        raise ValueError('Missing, duplicate or unexpected SLIRP configuration')
    for name, ip, mac in zip(NAMES, IPS, MACS):
        section = re.search(rf'^{name} addresses (.*?)^{name} configuration ', log, re.M | re.S)
        if not section:
            raise ValueError(f'Missing configuration for {name}')
        ip_config(section[1], name, ip, mac)

    paths = {}
    pattern = (r'^(\w+) -> (\w+) (system/info|auth/login) .*?'
               r'HTTP=(\d{3}) local=(\S*) remote=(\S*) time=\S+ curl=(\d+)')
    for src, dst, path, status, local, remote, curl in re.findall(pattern, log, re.M | re.S):
        key = (src, dst, path)
        if key in paths:
            raise ValueError(f'Duplicate probe {key}')
        if status == '200' and (local, remote) != (IPS[NAMES.index(src)], IPS[NAMES.index(dst)]):
            raise ValueError(f'Unexpected HTTP endpoints for {key}')
        paths[key] = (status, curl)
    expected = {(a, b, 'system/info') for a in NAMES for b in NAMES if a != b}
    expected.update(('controller', b, 'auth/login') for b in NAMES[:2])
    if paths.keys() != expected:
        raise ValueError('Expected six directed HTTP checks and two controller logins')
    return paths


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('with_slirp', type=Path)
    parser.add_argument('without_slirp', type=Path)
    args = parser.parse_args()
    try:
        before = results(args.with_slirp.read_text(), True)
        after = results(args.without_slirp.read_text(), False)
    except (OSError, ValueError, RuntimeError) as exc:
        parser.error(str(exc))
    print('source target path | SLIRP HTTP/curl | direct HTTP/curl')
    for key in sorted(before):
        print(*key, '|', '/'.join(before[key]), '|', '/'.join(after[key]))
    raise SystemExit(0 if all(value == ('200', '0') for value in after.values()) else 1)
