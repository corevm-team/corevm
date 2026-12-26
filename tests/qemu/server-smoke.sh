#!/bin/bash
# This script belongs in the disposable Debian guest, alongside a test build.
set -euo pipefail
test -b /dev/vdb
test "$(cat /sys/block/vdb/ro)" = 1
test "$(ls /sys/class/net)" = lo
./ld-linux-x86-64.so.2 --library-path . ./vmm-server >server.log 2>&1 &
server=$!
trap 'kill "$server" 2>/dev/null || true' EXIT
for n in {1..60}; do
    kill -0 "$server"
    if curl --noproxy '*' --max-time 2 -fs http://127.0.0.1:8443/api/system/info >info.json; then
        grep -q '"mode":"standalone"' info.json
        grep -q '"platform":"linux"' info.json
        echo 'Standalone CoreVM server answered on guest loopback'
        exit 0
    fi
    sleep 1
done
echo 'Server did not become ready' >&2
exit 1
