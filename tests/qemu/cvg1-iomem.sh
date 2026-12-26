# Failure-only, after bar_reason validated this 16 KiB BAR. Never bind a driver.
append_iomem() {
    [ "${pci##*/}" = 0000:00:06.0 ] && [ "$pci_errno" = EBUSY ] || return 0
    case "$driver_error" in pci_probe_failed_bar_assigned_*) ;; *) return 0 ;; esac
    state=NOT_VISIBLE
    if [ -r "$1" ]; then
        state=$("$bb" awk -v lo="${start#0x}" -v hi="${end#0x}" -f ./cvg1-iomem.awk < "$1") || state=UNKNOWN
    fi
    case "$state" in EXACT|FOREIGN|NOT_VISIBLE|UNKNOWN) ;; *) state=UNKNOWN ;; esac
    driver_error="${driver_error}_IOMEM_${state}"
}
