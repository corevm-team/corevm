#!/bin/bash
# Compile only. No installation, signing, binding or loading.
set -euo pipefail
if (( $# != 2 )); then
    echo "Usage: bash build-guest.sh GUEST_KERNEL_BUILD_DIR GUEST_KERNEL_RELEASE" >&2
    exit 2
fi
headers=$(realpath "$1")
cd "$(dirname "$0")"
uts=$headers/include/generated/utsrelease.h
release=$2
[[ $release =~ ^[a-zA-Z0-9._+-]+$ && $release != . && $release != .. ]] || exit 2
[[ -s $headers/Module.symvers && -r $uts ]] || {
    echo "Missing prepared guest headers or Module.symvers" >&2
    exit 1
}
actual=$(awk '$1 == "#define" && $2 == "UTS_RELEASE" {print $3}' "$uts")
[[ $actual == "\"$release\"" ]] || {
    echo "Guest kernel release mismatch" >&2
    exit 1
}
bash check.sh
lab=../../../dist/qemu-lab/GPU/guest
out=$(mktemp -d "$lab/$release.XXXXXXXX")
cp Makefile corevm_cvg1.c cvg1_io.h cvg1_diag.h cvg1_probe.h cvg1_wire.h cvg1_uapi.h guest-test.sh "$lab/cvg1-test" "$out/"
make -s -j1 -C "$headers" M="$(realpath "$out")" CC="${CC:-gcc}" modules
magic=$(modinfo -F vermagic "$out/corevm_cvg1.ko")
[[ ${magic%% *} == "$release" ]] || {
    echo "Guest module vermagic mismatch: $magic" >&2
    exit 1
}
echo "Guest vermagic: $magic"
(cd "$out" && sha256sum corevm_cvg1.ko cvg1-test guest-test.sh >SHA256SUMS)
echo "Guest artifacts: $(realpath "$out")"
