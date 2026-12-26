#!/bin/bash
# For tests/qemu/single.py only. Run the package test binary in the overlay.
set -euo pipefail
test "$PWD" = /lab
test "$(cat /sys/block/vdb/ro)" = 1
test "$(ls /sys/class/net)" = lo
ip link set lo up
fuse=(libfuse3.so.*)
if [[ ${fuse[0]} != libfuse3.so.4 ]]; then
    ln -s "${fuse[0]}" libfuse3.so.4
fi
binary=(./vmm_san-*)
test "${#binary[@]}" = 1
sha256sum "${binary[0]}"
./ld-linux-x86-64.so.2 --library-path . "${binary[0]}" --test-threads=1 --nocapture >results 2>&1 || {
    tail -65 results
    exit 1
}
grep -E 'CoreSAN load|local flushes while remote PUT stalled|stalled_peer_bounded_backlog_recovers_latest_after_restart|test result:' results
grep -q 'local flushes while remote PUT stalled' results
test -z "$(find . -maxdepth 1 -name '.san-test-*' -print -quit)"
./ld-linux-x86-64.so.2 --library-path . "${binary[0]}" --ignored --exact engine::disk_server::tests::guest::guest_uds_flush_restart --nocapture >uds.log 2>&1 || {
    tail -60 uds.log
    exit 1
}
grep -E 'CoreSAN UDS boot|Sanitize done|test result:' uds.log
grep -q 'CoreSAN UDS boot 3 killed after FLUSH and dirty WRITE' uds.log
grep -q 'CoreSAN UDS boot 5' uds.log
test -z "$(find . -maxdepth 1 -name '.san-test-*' -print -quit)"
