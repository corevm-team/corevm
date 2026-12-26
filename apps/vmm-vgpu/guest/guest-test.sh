#!/bin/bash
# Run only inside the isolated native Linux guest with the test driver.
set -euo pipefail
unavailable() {
    echo "CVG1 unavailable reason=$1" >&2
    exit 1
}
root=/sys/bus/pci/devices
if [[ ${1:-} == --fixture ]]; then root=${2:?fixture directory}; fi
[[ -d $root ]] || unavailable PciUnavailable
shopt -s nullglob
devices=()
for d in "$root"/*; do
    [[ -r $d/vendor && -r $d/device ]] || unavailable PciUnreadable
    if [[ $(<"$d/vendor") == 0x1af4 && $(<"$d/device") == 0x1050 ]]; then
        devices+=("$d")
    fi
done
(( ${#devices[@]} )) || unavailable MissingDevice
(( ${#devices[@]} == 1 )) || unavailable AmbiguousDevice
v=( "${devices[0]}"/virtio[0-9]* )
(( ${#v[@]} == 1 )) || unavailable MissingVirtioTransport
[[ -r $v/features && -r $v/status ]] || unavailable MissingVirtioAttributes
bits=$(<"$v/features")
[[ $bits =~ ^[01]{64,}$ ]] || unavailable InvalidFeatures
[[ ${bits:23:1} == 1 && ${bits:32:1} == 1 ]] || unavailable MissingFeature
status=$(<"$v/status")
[[ $status =~ ^0x0*[fF]$ ]] || unavailable DriverNotReady
[[ ${1:-} != --fixture ]] || unavailable WorkerUnconfirmed
node="/dev/cvg1-${v##*/}"
[[ -c $node ]] || unavailable MissingGuestUAPI
exec ./cvg1-test "$node"
