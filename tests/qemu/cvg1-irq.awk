# Debian 6.1.0-50-amd64 ACPI PCI enable path. No inference from global
# IRQ messages, a shared line, or a routing warning for a different slot.
BEGIN {
    slot = "0000:00:06.0"
    device = "virtio-pci " slot ": "
    old = "virtio-pci: probe of " slot " failed with error "
    new = device "probe with driver virtio-pci failed with error "
}
{
    sub(/^<[0-9]+>/, "")
    sub(/^\[[ ]*[0-9]+[.][0-9]+\][ ]*/, "")
    if (index($0, device "PCI INT ") == 1) {
        interrupts++
        if (!probes && $0 == device "PCI INT A: failed to register GSI") failed = 1
    }
    if (index($0, old) == 1 || index($0, new) == 1) {
        probes++
        busy = ($0 == old "-16" || $0 == new "-16")
    }
}
END {
    if (interrupts == 1 && failed && probes == 1 && busy) print "GSI_FAILED"
    else print "UNCONFIRMED"
}
