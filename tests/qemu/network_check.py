"""Diagnostics for the three disposable ISO guests. Never log login bodies or tokens."""
import json
import re
import time

from iso_metrics import phase, http_status, failed_check


def ip_config(output, name, ip, mac):
    # The serial shell may prefix a CSI sequence before the JSON.
    match = re.search(r'\[\s*\{', output)
    if not match:
        raise RuntimeError(f'{name}: missing ip -j output')
    links, _ = json.JSONDecoder().raw_decode(output[match.start():])
    links = [nic for nic in links if nic['ifname'] != 'lo']
    if len(links) != 1 or links[0].get('address', '').lower() != mac:
        raise RuntimeError(f'{name}: unexpected NIC or MAC, expected {mac}')
    addresses = [(a['local'], a['prefixlen']) for a in links[0]['addr_info'] if a['family'] == 'inet']
    if addresses != [(ip, 24)]:
        raise RuntimeError(f'{name}: expected {ip}/24, got {addresses}')
    return links[0]['ifname']


def diagnose(run, names, ips, macs, wait=False, serial_only=False):
    errors = []
    if wait:
        try:
            wait_local(run, ips, names if serial_only else None)
        except TimeoutError as error:
            errors.append(str(error))
    for i, name in enumerate(names):
        out = run(i, 'ip -j address show')
        config = run(i,
              'hostname; cat /etc/systemd/network/10-management.network; ip -4 route; '
              'ss -lnt | grep -E ":(8443|9443) " || true; '
              'grep -Eh "^(bind|port) *=" /etc/vmm/vmm-server.toml '
              '/run/vmm-cluster/controller.toml 2>/dev/null || true')
        try:
            interface = ip_config(out, name, ips[i], macs[i])
            # Render only the validated network fields. Serial output can
            # include unrelated shell history, credentials or control codes.
            if not re.fullmatch(r'(?:ens|eth|enp)[0-9s.]+', interface):
                interface = 'guest'
            link = dict(ifname=interface, address=macs[i],
                        addr_info=[dict(family='inet', local=ips[i], prefixlen=24)])
            print(name, 'addresses', json.dumps([link]), flush=True)
            port = 9443 if i == 2 else 8443
            print(name, 'configuration', 'static_address', ips[i] + '/24' in config,
                  'listener', f':{port} ' in config, flush=True)
        except RuntimeError as err:
            errors.append(str(err))
    if errors:
        raise RuntimeError(errors)
    # No proxy. Check the same HTTP method, destination and body as register().
    for i, peer in [(2, 0), (2, 1), (0, 2), (1, 2), (0, 1), (1, 0)]:
        ip = ips[peer]
        port = 9443 if peer == 2 else 8443
        route = run(i, f'ip -4 route get {ip} || true')
        print(names[i], '->', names[peer], 'route', 'direct', ' via ' not in route,
              'source_matches', f'src {ips[i]}' in route, flush=True)
        if f'src {ips[i]}' not in route or ' via ' in route:
            errors.append(f'{names[i]}: unexpected route to {ip}')
        paths = ['system/info', 'auth/login'] if i == 2 else ['system/info']
        for path in paths:
            post = ''
            if path == 'auth/login':
                post = """-H 'Content-Type: application/json' --data '{"username":"admin","password":"admin"}' """
            cmd = ("curl -q --noproxy '*' -sS --connect-timeout 3 --max-time 8 -o /dev/null "
                   "-w 'HTTP=%{http_code} local=%{local_ip} remote=%{remote_ip} time=%{time_total} ' "
                   f"{post}http://{ip}:{port}/api/{path}; echo curl=$?")
            with phase('guest_login' if post else 'guest_http', names[i], peer=names[peer]):
                result = run(i, cmd)
                summary = re.search(r'HTTP=([0-9]{3}) local=([0-9.]*) remote=([0-9.]*) '
                                r'time=([0-9.]+) curl=([0-9]{1,3})\b', result)
                if summary:
                    http_status(int(summary[1]))
                print(names[i], '->', names[peer], path, summary[0] if summary else 'invalid response', flush=True)
                if not summary or summary.group(1, 2, 3, 5) != ('200', ips[i], ip, '0'):
                    errors.append(f'{names[i]} -> {names[peer]} {path}')
                    # Collect all six routes and both logins even after a failure.
                    failed_check()
        neighbor = run(i, f'ip -4 neigh show to {ip}')
        print(names[i], 'neighbor', ip, 'mac_matches', f'lladdr {macs[peer]} ' in neighbor.lower(), flush=True)
        if f'lladdr {macs[peer]} ' not in neighbor.lower():
            errors.append(f'{names[i]}: no matching MAC for {ip}, expected {macs[peer]}')
    if errors:
        raise RuntimeError('Guest network checks failed', errors)


def wait_local(run, ips, serial_names=None):
    pending = set(range(3))
    deadline = time.monotonic() + 150
    while pending and time.monotonic() < deadline:
        for i in list(pending):
            port = 9443 if i == 2 else 8443
            out = run(i, "curl -q --noproxy '*' -s -o /dev/null --max-time 2 -w 'HTTP=%{http_code}' "
                      f"http://{ips[i]}:{port}/api/system/info || true")
            if 'HTTP=200' in out:
                if serial_names:
                    with phase('api_ready', serial_names[i]):
                        http_status(200)
                pending.remove(i)
        if pending:
            time.sleep(1)
    if pending:
        with phase('api_ready' if serial_names else 'local_api',
                   serial_names[min(pending)] if serial_names else None):
            raise TimeoutError('No local API', [ips[i] for i in pending])
