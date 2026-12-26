# Guest only. Both filters read the same snapshot. Never clear the ring buffer.
irq_bb() {
    if [ "$1" = dmesg ]; then
        printf '%s\n' "$irq_log"
    else
        "$irq_real_bb" "$@"
    fi
}

pci_with_irq() {
    irq_result=UNCONFIRMED
    [ "$driver_error" = pci_driver ] || return 0
    irq_real_bb=$bb
    irq_log=$("$bb" dmesg 2>/dev/null) || irq_log=
    bb=irq_bb
    pci_reason
    bb=$irq_real_bb
    if [ "${pci##*/}" = 0000:00:06.0 ] && [ "$pci_errno" = EBUSY ] && [ "$phase_result" = ENABLE ]; then
        if [ "$(printf '%s\n' "$irq_log" | "$bb" awk -f ./cvg1-irq.awk)" = GSI_FAILED ]; then
            irq_result=GSI_FAILED
        fi
    fi
    unset irq_log
}

append_irq() {
    [ "${pci##*/}" = 0000:00:06.0 ] || return 0
    case "$driver_error" in
        *_errno_EBUSY_PHASE_ENABLE)
            case "$irq_result" in
                GSI_FAILED) driver_error=${driver_error}_IRQ_GSI_FAILED ;;
                *) driver_error=${driver_error}_IRQ_UNCONFIRMED ;;
            esac ;;
    esac
}
