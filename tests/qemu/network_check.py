"""Diagnostics for the three disposable ISO guests. Never log login bodies or tokens."""
import json
import re
import time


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


def diagnose(run, names, ips, macs, wait=False):
    errors = []
    if wait:
        try:
            wait_local(run, ips)
        except TimeoutError as error:
            errors.append(str(error))
    for i, name in enumerate(names):
        out = run(i, 'ip -j address show')
        print(name, 'addresses', out, flush=True)
        print(name, 'configuration', run(i,
              'hostname; cat /etc/systemd/network/10-management.network; ip -4 route; '
              'ss -lnt | grep -E ":(8443|9443) " || true; '
              'grep -Eh "^(bind|port) *=" /etc/vmm/vmm-server.toml '
              '/run/vmm-cluster/controller.toml 2>/dev/null || true'), flush=True)
        try:
            ip_config(out, name, ips[i], macs[i])
        except RuntimeError as err:
            errors.append(str(err))
    if errors:
        raise RuntimeError(errors)
    # No proxy. Check the same HTTP method, destination and body as register().
    for i, peer in [(2, 0), (2, 1), (0, 2), (1, 2), (0, 1), (1, 0)]:
        ip = ips[peer]
        port = 9443 if peer == 2 else 8443
        route = run(i, f'ip -4 route get {ip} || true')
        print(names[i], '->', names[peer], 'route', route, flush=True)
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
            result = run(i, cmd)
            print(names[i], '->', names[peer], path, result, flush=True)
            if f'HTTP=200 local={ips[i]} remote={ip} ' not in result or 'curl=0' not in result:
                errors.append(f'{names[i]} -> {names[peer]} {path}')
        neighbor = run(i, f'ip -4 neigh show to {ip}')
        print(names[i], 'neighbor', neighbor, flush=True)
        if f'lladdr {macs[peer]} ' not in neighbor.lower():
            errors.append(f'{names[i]}: no matching MAC for {ip}, expected {macs[peer]}')
    if errors:
        raise RuntimeError('Guest network checks failed', errors)


def wait_local(run, ips):
    pending = set(range(3))
    deadline = time.monotonic() + 150
    while pending and time.monotonic() < deadline:
        for i in list(pending):
            port = 9443 if i == 2 else 8443
            out = run(i, "curl -q --noproxy '*' -s -o /dev/null --max-time 2 -w 'HTTP=%{http_code}' "
                      f"http://{ips[i]}:{port}/api/system/info || true")
            if 'HTTP=200' in out:
                pending.remove(i)
        if pending:
            time.sleep(1)
    if pending:
        raise TimeoutError('No local API', [ips[i] for i in pending])
