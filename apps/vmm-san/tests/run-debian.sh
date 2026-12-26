#!/bin/bash
# From the repository root. single.py owns both reservations and guest cleanup.
set -eo pipefail
source dist/env
export CARGO_BUILD_JOBS=2
cargo build -p vmm-san
binary=$(cargo test -p vmm-san --no-run --message-format=json | python3 -c '
import json, sys
paths = [m["executable"] for m in map(json.loads, sys.stdin)
         if m.get("executable") and m["target"]["name"] == "vmm-san"]
if len(paths) != 1:
    sys.exit("Expected one CoreSAN test binary")
print(paths[0])')
lib=/usr/lib/x86_64-linux-gnu
sha256sum "$binary" target/debug/vmm-san
python3 -B tests/qemu/single.py --thread CoreSAN --accel kvm --timeout 180 \
    apps/vmm-san/tests/debian-replication.sh "$binary" target/debug/vmm-san \
    "$lib"/{libgcc_s.so.1,libm.so.6,libc.so.6,ld-linux-x86-64.so.2} \
    "$(readlink -f "$lib/libfuse3.so.4")"
