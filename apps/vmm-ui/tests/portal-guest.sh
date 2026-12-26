#!/bin/bash
# Invoked only by tests/qemu/single.py inside a disposable Debian guest.
set -euo pipefail
test "$PWD" = /lab
test -b /dev/vdb
test "$(cat /sys/block/vdb/ro)" = 1
test "$(ls /sys/class/net)" = lo
umask 077
mkdir ui
tar -xzf portal.tar.gz -C ui
./ld-linux-x86-64.so.2 --library-path . ./vmm-cluster >controller.log 2>&1 &
controller=$!
trap 'kill "$controller" 2>/dev/null || true' EXIT
trap 'echo "Portal guest check failed at line $LINENO" >&2' ERR
set -E
base=http://127.0.0.1:9443
get() { curl --noproxy '*' -fsS --max-time 10 "$base$1" -o downloaded; }
for n in {1..60}; do
    kill -0 "$controller"
    if get /api/system/info 2>/dev/null; then break; fi
    sleep 1
done
grep -Eq '"mode" *: *"cluster"' downloaded
failed=0
get /
cmp ui/index.html downloaded
for path in /cluster/setup '/cluster/hosts/add?cluster=missing' '/operations/tasks?id=missing' /vms/missing; do
    status=$(curl --noproxy '*' -sS --max-time 10 "$base$path" -o downloaded -w '%{http_code}')
    if cmp -s ui/index.html downloaded; then
        echo "Deep link $path HTTP $status, body matches index.html"
    else
        echo "Deep link $path HTTP $status, unexpected body"
        failed=1
    fi
    if [ "$status" != 200 ]; then failed=1; fi
done
grep -q '/assets/.*\.js' ui/index.html
grep -q '/assets/.*\.css' ui/index.html
for path in $(grep -oE '/assets/[A-Za-z0-9._-]+\.(js|css)' ui/index.html) /icons/os/linux.png; do
    get "$path"
    cmp "ui$path" downloaded
done
echo 'Controller served the portal entry point, JS, CSS and OS icon byte-for-byte'
# Only the disposable lab controller's initial account. Never print tokens or response bodies.
api() {
    local expected="$1" path="$2" code
    local args=()
    if [ -n "${token:-}" ]; then args+=(-H "Authorization: Bearer $token"); fi
    if [ "$#" = 3 ]; then args+=(-H 'Content-Type: application/json' --data "$3"); fi
    code=$(curl --noproxy '*' -sS --max-time 20 -o response -w '%{http_code}' "${args[@]}" "$base/api/$path")
    if [ "$code" != "$expected" ]; then
        echo "Expected HTTP $expected for $path, got $code" >&2
        return 1
    fi
}
field() { sed -nE 's/.*"'"$1"'" *: *"([^"]+)".*/\1/p' response; }
api 200 auth/login '{"username":"admin","password":"admin"}'
token=$(field access_token)
test -n "$token"
api 200 clusters '{"name":"PortalLab","description":""}'
cluster=$(field id)
test -n "$cluster"
api 502 hosts '{"address":"https://127.0.0.1:1","cluster_id":"'"$cluster"'","admin_username":"test","admin_password":"unused"}'
grep -q 'Cannot reach host:' response
api 200 clusters
grep -Fq "$cluster" response
api 200 hosts
grep -Eq '^\[\]$' response
echo 'Unreachable host returned 502. Confirmed cluster persisted and no host was registered.'
if [ "$failed" != 0 ]; then
    echo 'Controller must return HTTP 200 and index.html for all portal deep links.' >&2
    exit 1
fi
