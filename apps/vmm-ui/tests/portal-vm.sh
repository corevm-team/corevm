#!/bin/bash
# From apps/vmm-ui after npm run build. The central helper owns locking and cleanup.
set -euo pipefail
cd "$(dirname "$0")/../../.."
dir=dist/qemu-lab/Portal
mkdir -p "$dir"
lib=/usr/lib/x86_64-linux-gnu
controller=dist/qemu-lab/target/debug/vmm-cluster
test -x "$controller"
test -s apps/vmm-ui/dist/index.html
tar czf "$dir/portal.tar.gz" -C apps/vmm-ui/dist index.html assets icons favicon.svg
sha256sum "$controller" apps/vmm-ui/dist/index.html
exec python3 -B tests/qemu/single.py --thread Portal --accel auto \
    apps/vmm-ui/tests/portal-guest.sh "$dir/portal.tar.gz" "$controller" \
    "$lib"/{libgcc_s.so.1,libm.so.6,libc.so.6,ld-linux-x86-64.so.2}
