# Only refine a failed PCI binding. Never bind devices or print kernel messages.
pci_reason() {
    pci_errno=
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
        pci_errno=$("$bb" dmesg 2>/dev/null | "$bb" awk -v slot="$slot" '
            BEGIN {
                old = "virtio-pci: probe of " slot " failed with error "
                new = "virtio-pci " slot ": probe with driver virtio-pci failed with error "
            }
            {
                sub(/^<[0-9]+>/, "")
                sub(/^\[[ ]*[0-9]+[.][0-9]+\][ ]*/, "")
                if (index($0, old) == 1) value = substr($0, length(old)+1)
                else if (index($0, new) == 1) value = substr($0, length(new)+1)
                else next
                # Match the entire errno token, never a prefix or adjacent line.
                label = "unknown"
                if (value ~ /^-22$/) label = "EINVAL"
                if (value ~ /^-12$/) label = "ENOMEM"
                if (value ~ /^-16$/) label = "EBUSY"
                if (value ~ /^-19$/) label = "ENODEV"
                if (value ~ /^-5$/) label = "EIO"
                if (result != "" && result != label) result = "unknown"
                else result = label
            }
            END { if (result != "") print result }
        ' 2>/dev/null)
        case "$pci_errno" in
            EINVAL|ENOMEM|EBUSY|ENODEV|EIO|unknown) driver_error=pci_probe_failed ;;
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

# Preserve the BAR, child and guest driver diagnostics before adding the label.
append_pci_errno() {
    case "$pci_errno" in
        EINVAL|ENOMEM|EBUSY|ENODEV|EIO|unknown) driver_error="${driver_error}_errno_${pci_errno}" ;;
    esac
}
