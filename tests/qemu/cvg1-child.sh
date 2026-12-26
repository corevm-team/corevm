# Failure-only snapshot. An unbound PCI parent may have already lost its child.
# Never infer the presence of a child from another slot or a loaded module.
child_reason() {
    case "$driver_error" in
        pci_probe_failed_bar_assigned|pci_unbound_bar_assigned|virtio_missing|virtio_ambiguous|virtio_driver) ;;
        *) return 0 ;;
    esac
    child=none
    for entry in "$pci"/virtio[0-9]*; do
        [ -d "$entry" ] && [ ! -L "$entry" ] || continue
        number=${entry##*/virtio}
        case "$number" in ''|*[!0-9]*) continue ;; esac
        if [ "$child" != none ]; then
            child=many
            break
        fi
        child=unknown
        IFS= read -r id < "$entry/device" || continue
        case "$id" in
            0x0010) child=gpu ;;
            0x[0-9a-f][0-9a-f][0-9a-f][0-9a-f]) child=other ;;
        esac
    done
    registration=noreg
    if [ -d "$sys/bus/virtio/drivers/corevm_cvg1" ]; then
        registration=reg
    elif [ ! -d "$sys/bus/virtio/drivers" ]; then
        registration=regunknown
    fi
    driver_error="${driver_error}_${child}_${registration}"
}
