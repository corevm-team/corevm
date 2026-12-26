#!/usr/bin/env python3
"""Read-only test viewer. No direct access to QMP, browser or agent control."""
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import ipaddress
import json
from pathlib import Path
import re
import time

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1] / 'dist/test-live'
KEY = r'[0-9a-f]{32}'
TTL = 86400


def recent(path):
    return not path.is_symlink() and path.is_file() and time.time() - path.stat().st_mtime < TTL


def snapshot():
    now = time.time()
    items = []
    for path in ROOT.glob('*.json'):
        if not re.fullmatch(KEY, path.stem):
            continue
        try:
            if not recent(path):
                continue
            data = json.loads(path.read_text())
            stamp = path.stat().st_mtime
            status = data['status']
            if status == 'running' and now - stamp > 12:
                status = 'stale'
            frame = path.with_suffix('.png')
            version = frame.stat().st_mtime_ns if recent(frame) else None
            items.append(dict(id=path.stem, name=data['name'], kind=data['kind'],
                              started=data['started'], updated=stamp, status=status,
                              step=data['step'], events=data['events'][-25:],
                              frame=str(version) if version else None))
        except (OSError, KeyError, TypeError, ValueError):
            continue
    agents = ROOT / 'agents.json'
    feed = dict(agents=[], messages=[])
    if recent(agents):
        feed = json.loads(agents.read_text())
        feed['stale'] = now - agents.stat().st_mtime > 30
    items.sort(key=lambda i: (i['status'] != 'running', -i['started']))
    return dict(now=now, tests=items[:100], **feed)


class Viewer(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if (ipaddress.ip_address(self.client_address[0]) not in self.server.network
                or self.headers.get_all('Host') not in self.server.allowed
                or (self.headers.get('Sec-Fetch-Site') == 'cross-site' and self.path != '/')):
            return self.send_error(403)
        path = self.path.partition('?')[0]
        try:
            if path in ('/', '/style.css', '/app.js'):
                filename, mime = {'/': ('index.html', 'text/html'), '/app.js': ('app.js', 'text/javascript'),
                                  '/style.css': ('style.css', 'text/css')}[path]
                body = (HERE / filename).read_bytes()
            elif path == '/api/live':
                body, mime = json.dumps(snapshot()).encode(), 'application/json'
            elif match := re.fullmatch('/frame/(' + KEY + ')', path):
                frame = ROOT / (match[1] + '.png')
                if not recent(frame) or not recent(frame.with_suffix('.json')):
                    return self.send_error(404)
                body, mime = frame.read_bytes(), 'image/png'
            else:
                return self.send_error(404)
            self.send_response(200)
            for key, value in {
                'Content-Type': mime, 'Content-Length': str(len(body)), 'Cache-Control': 'no-store',
                'Content-Security-Policy': "default-src 'self'; frame-ancestors 'none'; object-src 'none'; base-uri 'none'",
                'X-Content-Type-Options': 'nosniff', 'Cross-Origin-Resource-Policy': 'same-origin'
            }.items():
                self.send_header(key, value)
            self.end_headers()
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass
        except FileNotFoundError:
            self.send_error(404)


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--bind', default='127.0.0.1')
    parser.add_argument('--port', type=int, default=8793)
    parser.add_argument('--allow', default='127.0.0.0/8')
    parser.add_argument('--proxy')
    args = parser.parse_args()
    network = ipaddress.ip_network(args.allow)
    host = ipaddress.ip_address(args.bind)
    if host not in network or host.is_unspecified or not network.is_private or (args.proxy and not host.is_loopback):
        parser.error('Choose a private interface and its subnet. Proxy requires loopback.')
    server = ThreadingHTTPServer((args.bind, args.port), Viewer)
    server.network = network
    server.allowed = [[f'{host}:{args.port}']]
    if args.proxy:
        server.allowed.append([args.proxy])
    server.serve_forever()
