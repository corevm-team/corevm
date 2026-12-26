# Only refine a failed PCI binding. Never bind devices or print kernel messages.
pci_reason() {
    [ "$driver_error" = pci_driver ] || return 0
    expected=$sys/bus/pci/drivers/virtio-pci
    if [ ! -d "$sys/module/virtio_pci" ]; then
        driver_error=pci_module_missing
    elif [ ! -d "$expected" ]; then
        driver_error=pci_unregistered
    elif [ ! -L "$pci/driver" ]; then
        driver_error=pci_unbound
        # A failed probe need not log anything. Require the exact PCI slot.
        slot=${pci##*/}
        case "$("$bb" dmesg 2>/dev/null)" in
            *"virtio-pci: probe of $slot failed with error "*|*"virtio-pci $slot: probe with driver virtio-pci failed with error "*)
                driver_error=pci_probe_failed ;;
        esac
    elif [ ! -d "$pci/driver" ]; then
        driver_error=pci_link_broken
    elif ! target=$("$bb" readlink -f "$pci/driver"); then
        driver_error=pci_link_unreadable
    elif [ "$target" != "$expected" ]; then
        driver_error=pci_other_driver
    else
        driver_error=pci_binding_changed
    fi
}
