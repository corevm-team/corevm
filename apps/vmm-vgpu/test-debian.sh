#!/bin/bash
# Build the Worker tests once. The shared helper handles VM locks and teardown.
set -euo pipefail
cd "$(dirname "$0")/../.."
if [[ $# -gt 1 || ( $# -eq 1 && $1 != --build-only ) ]]; then
    echo "Usage: bash apps/vmm-vgpu/test-debian.sh [--build-only]" >&2
    exit 2
fi
if [[ -f dist/env ]]; then source dist/env; fi
lab=dist/qemu-lab/GPU/worker
mkdir -p "$lab"
manifest=apps/vmm-vgpu/Cargo.toml
if [[ ! -f apps/vmm-vgpu/Cargo.lock ]]; then
    cargo generate-lockfile --manifest-path "$manifest" --offline || {
        echo "Prime Cargo's local cache with cargo fetch --manifest-path $manifest first." >&2
        exit 1
    }
fi
cargo test --manifest-path "$manifest" --offline --locked -j 1 \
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
bash apps/vmm-vgpu/guest-test.sh --list "$lab/vgpu-tests"
if [[ ${1:-} == --build-only ]]; then exit 0; fi
exec python3 -B tests/qemu/single.py --thread GPU --accel auto \
    apps/vmm-vgpu/guest-test.sh "$lab/vgpu-tests"
