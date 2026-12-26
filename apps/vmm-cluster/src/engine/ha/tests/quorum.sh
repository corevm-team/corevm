#!/bin/bash
# Run with the vmm-cluster test executable. No VM, real storage or agent.
set -euo pipefail
binary=$(realpath "${1:?pass the vmm-cluster test executable}")
lab="${HA_SEQUENCE_DIR:-dist/qemu-lab/High Availability}"
mkdir -p "$lab"
work=$(mktemp -d "$lab/quorum.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
runner=("$binary")
if [[ -x ./ld-linux-x86-64.so.2 && -b /dev/vdb ]]; then
    runner=("$PWD/ld-linux-x86-64.so.2" --library-path "$PWD" "$binary")
fi
for variant in confirmed uncertain; do
    mkdir "$work/$variant"
    (
        cd "$work/$variant"
        for phase in loss rejoin fresh late; do
            HA_VARIANT=$variant HA_PHASE=$phase "${runner[@]}" --ignored --exact --nocapture \
                engine::ha::tests::sequence::quorum_restart_and_old_writer | tee result
            grep -q "HA sequence $variant $phase checked" result
            test -s ha-sequence.sqlite
        done
    )
done
