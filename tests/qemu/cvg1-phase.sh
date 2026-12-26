# Sourced only by PID 1 inside the diskless diagnostic initramfs.
phase_start() {
    [ "$$" = 1 ] && [ ! -d /sys/module/virtio_pci ] || return 1
    phase_slot=0
    phase_mount=0
    phase_ready=0
    phase_result=UNKNOWN
    # Require exactly one possible virtio-pci device before inserting its driver.
    for dev in /sys/bus/pci/devices/*; do
        read -r vendor < "$dev/vendor" || return 1
        if [ "${dev##*/}" = 0000:00:06.0 ]; then
            read -r device < "$dev/device" || return 1
            [ "$vendor:$device" = 0x1af4:0x1050 ] && [ ! -L "$dev/driver" ] || return 1
            phase_slot=1
        elif [ "$vendor" = 0x1af4 ]; then
            return 1
        fi
    done
    [ "$phase_slot" = 1 ] || return 1
    tr=/sys/kernel/tracing
    "$bb" mount -t tracefs tracefs "$tr" || return 1
    phase_mount=1
    echo 0 > "$tr/tracing_on" || return 1
    while read -r entry exit_name symbol arg; do
        printf 'p:cvg/cvg_%s %s%s\n' "$entry" "$symbol" "${arg:+ $arg}" >> "$tr/kprobe_events" || return 1
        printf 'r:cvg/cvg_%s %s rc=$retval:s32\n' "$exit_name" "$symbol" >> "$tr/kprobe_events" || return 1
    done <<'EVENTS'
probe pret virtio_pci:virtio_pci_probe
enable enret pci_enable_device
modern mret virtio_pci_modern_dev:vp_modern_probe
bars bret pci_request_selected_regions mask=%si:s32
register rret virtio:register_virtio_device
EVENTS
    echo 1 > "$tr/events/cvg/enable" && echo 1 > "$tr/tracing_on"
}

phase_stop() {
    [ "$phase_mount" = 1 ] || return 0
    if echo 0 > "$tr/tracing_on" && [ "$phase_ready" = 1 ]; then
        phase_result=$("$bb" awk -v loader="$loader" -f ./cvg1-phase.awk < "$tr/trace") || phase_result=UNKNOWN
    fi
    echo 0 > "$tr/events/cvg/enable"
    "$bb" umount "$tr"
}

append_phase() {
    [ "${pci##*/}" = 0000:00:06.0 ] && [ "$pci_errno" = EBUSY ] || return 0
    case "$phase_result" in ENABLE|BAR0|AFTER_BAR|REGISTER) ;; *) phase_result=UNKNOWN ;; esac
    driver_error="${driver_error}_PHASE_${phase_result}"
}
