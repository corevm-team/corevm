#!/bin/bash
# Run only through tests/qemu/single.py, using a local Rust test executable.
set -euo pipefail
test -b /dev/vdb
test "$(cat /sys/block/vdb/ro)" = 1
test "$(ls /sys/class/net)" = lo
test -x ./vgpu-tests
export TMPDIR="$PWD"
./ld-linux-x86-64.so.2 --library-path . ./vgpu-tests --test-threads=1 --skip lavapipe_sessions
