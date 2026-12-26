# Sourced by the second initramfs before the first ioctl. Read-only sysfs checks.
check_driver() {
    sys=$1
    dev=$2
    [ ! -e "$sys/module/virtio_gpu" ] || return 1
    pci=
    for d in "$sys"/bus/pci/devices/*; do
        read -r vendor < "$d/vendor" || return 1
        read -r device < "$d/device" || return 1
        if [ "$vendor" = 0x1af4 ] && [ "$device" = 0x1050 ]; then
            [ -z "$pci" ] || return 1
            pci=$d
        fi
    done
    [ -n "$pci" ] && [ -L "$pci/driver" ] &&
        [ "$("$bb" readlink -f "$pci/driver")" = "$sys/bus/pci/drivers/virtio-pci" ] || return 1
    set -- "$pci"/virtio[0-9]*
    [ "$#" = 1 ] && [ -L "$1/driver" ] &&
        [ "$("$bb" readlink -f "$1/driver")" = "$sys/bus/virtio/drivers/corevm_cvg1" ] || return 1
    name=${1##*/}
    case ${name#virtio} in *[!0-9]*|'') return 1 ;; esac
    [ -c "$dev/cvg1-$name" ]
}
