# PID 1 uses only fixed failure labels. No paths or device attributes on COM1.
check_driver() {
    sys=$1
    dev=$2
    driver_error=virtio_gpu_conflict
    [ ! -e "$sys/module/virtio_gpu" ] || return 1
    pci=
    for d in "$sys"/bus/pci/devices/*; do
        driver_error=pci_missing
        [ -d "$d" ] || return 1
        driver_error=pci_unreadable
        read -r vendor < "$d/vendor" || return 1
        read -r device < "$d/device" || return 1
        if [ "$vendor" = 0x1af4 ] && [ "$device" = 0x1050 ]; then
            driver_error=pci_ambiguous
            [ -z "$pci" ] || return 1
            pci=$d
        fi
    done
    driver_error=pci_missing
    [ -n "$pci" ] || return 1
    driver_error=pci_driver
    [ -L "$pci/driver" ] && [ -d "$pci/driver" ] &&
        [ "$("$bb" readlink -f "$pci/driver")" = "$sys/bus/pci/drivers/virtio-pci" ] || return 1
    set -- "$pci"/virtio[0-9]*
    driver_error=virtio_ambiguous
    [ "$#" = 1 ] || return 1
    driver_error=virtio_missing
    [ -d "$1" ] || return 1
    name=${1##*/}
    case ${name#virtio} in *[!0-9]*|'') return 1 ;; esac
    driver_error=virtio_driver
    [ -L "$1/driver" ] && [ -d "$1/driver" ] &&
        [ "$("$bb" readlink -f "$1/driver")" = "$sys/bus/virtio/drivers/corevm_cvg1" ] || return 1
    driver_error=device_node
    [ -c "$dev/cvg1-$name" ]
}
