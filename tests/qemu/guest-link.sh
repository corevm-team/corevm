#!/bin/bash
# Run only through single.py inside its ephemeral Debian guest.
set -euo pipefail
test "$PWD" = /lab
test -b /dev/vdb
test "$(cat /sys/block/vdb/ro)" = 1
test "$(ls /sys/class/net)" = lo
test ! -e /dev/virtio-ports/lab

modprobe tun
ip netns add peer
pids=()
cleanup() {
    for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
    wait || true
    ip netns del peer
}
trap cleanup EXIT
./serial-pair >ports &
pids+=("$!")
for i in {1..50}; do test -s ports && break; sleep .1; done
read -r left right <ports
./link "$left" &
pids+=("$!")
ip netns exec peer ./link "$right" &
pids+=("$!")
for i in {1..50}; do
    if ip link show lab0 >/dev/null 2>&1 && ip -n peer link show lab0 >/dev/null 2>&1; then
        break
    fi
    sleep .1
done
# Neither test shell sets the TAP up. The guest helper must do that itself.
ip -o link show lab0 | grep -w UP
ip -n peer -o link show lab0 | grep -w UP
ip addr add 10.77.0.11/24 dev lab0
ip -n peer addr add 10.77.0.12/24 dev lab0
./busybox ping -c 2 -W 5 -s 1472 10.77.0.12
ip netns exec peer ./busybox ping -c 2 -W 5 10.77.0.11
ip neigh show 10.77.0.12 dev lab0 | grep lladdr
ip -n peer neigh show 10.77.0.11 dev lab0 | grep lladdr
# Closing the serial endpoints must release both ephemeral TAPs.
kill "${pids[0]}"
for pid in "${pids[@]:1}"; do
    rc=0
    wait "$pid" || rc=$?
    test "$rc" = 4
done
pids=()
if ip link show lab0 2>/dev/null || ip -n peer link show lab0 2>/dev/null; then exit 1; fi
echo 'Guest TAP startup, bidirectional Ethernet and disconnect cleanup passed'
