# Offline only. One boot of the fixed Q35 CPU fixture, never the host ring buffer.
# Debian 6.1.0-50-amd64: "BAR %d: can't reserve %pR". Match the driver and
# full BDF literally. EBUSY alone does not identify a failed BAR request.
BEGIN {
    slot = "0000:00:06.0"
    device = "virtio-pci " slot ": "
    old = "virtio-pci: probe of " slot " failed with error "
    new = device "probe with driver virtio-pci failed with error "
}
{
    sub(/^<[0-9]+>/, "")
    sub(/^\[[ ]*[0-9]+[.][0-9]+\][ ]*/, "")
    if (index($0, device) == 1) {
        msg = substr($0, length(device) + 1)
        if (msg ~ /^BAR [0-9]+: can't reserve /) {
            requests++
            # Optional %pR attributes in Debian kernel output order.
            if (!probes && msg ~ /^BAR 0: can't reserve \[mem 0x[0-9a-f]+-0x[0-9a-f]+( 64bit)?( pref)?( window)?( disabled)?\]$/)
                bar0 = 1
        }
    }
    if (index($0, old) == 1 || index($0, new) == 1) {
        probes++
        busy = ($0 == old "-16" || $0 == new "-16")
    }
}
END {
    if (requests == 1 && bar0 && probes == 1 && busy)
        print "PCI_BAR0_RESERVE_FAILED"
    else
        print "PCI_RESERVATION_UNCONFIRMED"
}
