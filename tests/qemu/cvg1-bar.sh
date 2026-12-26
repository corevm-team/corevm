# Read only the first resource of the already identified CVG1 slot. Never
# rebind, map the BAR or infer that the resource caused the probe failure.
bar_reason() {
    case "$driver_error" in pci_probe_failed|pci_unbound) ;; *) return 0 ;; esac
    stage=$driver_error
    driver_error=${stage}_bar_unknown
    read -r start end flags extra < "$pci/resource" || return 0
    [ -z "$extra" ] || return 0
    for field in "$start" "$end" "$flags"; do
        case "$field" in 0x????????????????) ;; *) return 0 ;; esac
        case "${field#0x}" in *[!0-9a-fA-F]*) return 0 ;; esac
    done
    # Linux IORESOURCE_MEM, IORESOURCE_UNSET and IORESOURCE_DISABLED.
    # This fixture exposes a 32-bit 16 KiB BAR0.
    if [ "$((start | end | flags))" = 0 ]; then
        driver_error=${stage}_bar_missing
    elif [ "$((flags & 0x1f00))" != 512 ]; then
        driver_error=${stage}_bar_invalid
    elif [ "$((flags & 0x30000000))" != 0 ] || [ "$((start))" = 0 ]; then
        driver_error=${stage}_bar_unassigned
    elif [ "$((start > 0 && end <= 0xffffffff && end - start == 16383 && (start & 16383) == 0))" = 1 ]; then
        driver_error=${stage}_bar_assigned
    else
        driver_error=${stage}_bar_invalid
    fi
}
