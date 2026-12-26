#!/bin/bash
# Build the Worker tests once. The shared helper handles VM locks and teardown.
set -euo pipefail
cd "$(dirname "$0")/../.."
source dist/env
lab=dist/qemu-lab/GPU
mkdir -p "$lab"
cargo test --manifest-path apps/vmm-vgpu/Cargo.toml --offline --locked -j 3 \
    --no-run --message-format=json >"$lab/build.jsonl"
exe=$(python3 - "$lab/build.jsonl" <<'PY'
import json, sys
with open(sys.argv[1]) as f:
    artifacts = [a["executable"] for a in map(json.loads, f)
                 if a.get("executable") and a["target"]["name"] == "vmm-vgpu"
                 and a["profile"]["test"]]
if len(artifacts) != 1:
    raise SystemExit("Expected a single vmm-vgpu test executable")
print(artifacts[0])
PY
)
strip --strip-debug -o "$lab/vgpu-tests" "$exe"
sha256sum "$lab/vgpu-tests"
lib=/usr/lib/x86_64-linux-gnu
exec python3 -B tests/qemu/single.py --thread GPU --accel auto \
    apps/vmm-vgpu/guest-test.sh "$lab/vgpu-tests" \
    "$lib"/{libgcc_s.so.1,libm.so.6,libc.so.6,ld-linux-x86-64.so.2}
