# In the disposable CPU guest only. Feed both filters the same snapshot.
pci_snapshot_bb() {
    if [ "$1" = dmesg ]; then
        printf '%s\n' "$pci_snapshot"
    else
        "$real_bb" "$@"
    fi
}

pci_with_reservation() {
    reservation=
    [ "$driver_error" = pci_driver ] || return 0
    real_bb=$bb
    pci_snapshot=$("$real_bb" dmesg 2>/dev/null) || pci_snapshot=
    bb=pci_snapshot_bb
    pci_reason
    bb=$real_bb
    if [ "$pci_errno" = EBUSY ]; then
        reservation=PCI_RESERVATION_UNCONFIRMED
        if [ "${pci##*/}" = 0000:00:06.0 ] &&
           [ "$(printf '%s\n' "$pci_snapshot" | "$bb" awk -f ./cvg1-reservation.awk)" = PCI_BAR0_RESERVE_FAILED ]; then
            reservation=PCI_BAR0_RESERVE_FAILED
        fi
    fi
    unset pci_snapshot
}

append_reservation() {
    case "$reservation" in
        PCI_BAR0_RESERVE_FAILED|PCI_RESERVATION_UNCONFIRMED) driver_error="${driver_error}_${reservation}" ;;
    esac
}
