#!/bin/bash
# Local conformance check. All files and test doubles stay under the GPU lab.
set -euo pipefail
cd "$(dirname "$0")"
lab=../../../dist/qemu-lab/GPU/guest
mkdir -p "$lab"
tmp=$(mktemp -d "$lab/fixture.XXXXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
flags=(-std=gnu11 -Wall -Wextra -Werror -O1)
cc "${flags[@]}" -static cvg1-test.c -o "$lab/cvg1-test"
cc "${flags[@]}" cvg1-test.c contract-test.c -Wl,--wrap=ioctl,--wrap=open,--wrap=close -o "$tmp/mock"
cc "${flags[@]}" -pthread -Wno-unused-parameter lifetime-test.c -o "$tmp/lifetime"
"$tmp/lifetime"
cc "${flags[@]}" probe-test.c -o "$tmp/probe"
"$tmp/probe"
touch "$tmp/input"
FAULT=none "$tmp/mock" "$tmp/input" >"$tmp/log"
grep -q 'verified frame=0 bytes=16384' "$tmp/log"
grep -q 'verified frame=1 bytes=16384' "$tmp/log"
cat "$tmp/log"
for fault in worker successor removed-final disconnect failed lost abi length header version reset alpha rgb reserved opcode short long empty backend invalid; do
    rc=0
    FAULT=$fault "$tmp/mock" "$tmp/input" >"$tmp/log" 2>&1 || rc=$?
    [[ $rc == 1 ]]
    if grep -q 'verified frame=1' "$tmp/log"; then exit 1; fi
    if [[ $fault == worker ]]; then grep -q WorkerUnavailable "$tmp/log"; fi
    case $fault in
        successor|removed-final)
            grep -q 'verified frame=0' "$tmp/log"
            grep -q '^CVG1_STATUS_V1:' "$tmp/log" ;;
        disconnect|failed|lost|version)
            ! grep -q 'verified frame=' "$tmp/log" || exit 1
            case $fault in
                disconnect) grep -q '^CVG1_STATUS_V1:' "$tmp/log" ;;
                failed) grep -q SessionFailed "$tmp/log" ;;
                lost) grep -q WorkerUnavailable "$tmp/log" ;;
                version) grep -q InvalidProbe "$tmp/log" ;;
            esac ;;
    esac
    echo "rejected $fault"
done
pci=$tmp/pci
mkdir "$pci"
expect() {
    local rc=0
    bash guest-test.sh --fixture "$pci" >"$tmp/log" 2>&1 || rc=$?
    [[ $rc == 1 ]]
    grep -Fx "CVG1 unavailable reason=$1" "$tmp/log"
}
expect MissingDevice
d=$pci/0000:00:02.0
mkdir "$d"
echo 0x1af4 >"$d/vendor"
echo 0x1050 >"$d/device"
expect MissingVirtioTransport
v=$d/virtio3
mkdir "$v"
echo 0x0000000f >"$v/status"
printf '%032d1%031d\n' 0 0 >"$v/features"
expect MissingFeature
printf '%023d1%040d\n' 0 0 >"$v/features"
expect MissingFeature
printf '%023d1%08d1%031d\n' 0 0 0 >"$v/features"
expect WorkerUnconfirmed
echo 0x0000000b >"$v/status"
expect DriverNotReady
echo "PASS mock ABI and fixture diagnostics"
