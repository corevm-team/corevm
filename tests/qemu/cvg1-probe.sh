# Appended to the driver check only for modules exporting probe_code.
# Preserve the failed binding stage even when the module reports probe success.
probe_reason() {
    attr=$1/module/corevm_cvg1/parameters/probe_code
    [ -r "$attr" ] || return 0
    IFS= read -r code < "$attr" || return 0
    case "$code" in
        0)  reason=not_called ;;
        1)  reason=bound ;;
        2)  reason=pending ;;
        10) reason=no_parent ;;
        11) reason=pci_id ;;
        12) reason=feature23 ;;
        13) reason=version1 ;;
        14) reason=status ;;
        15) reason=null_block ;;
        16) reason=invalid_block ;;
        17) reason=memory ;;
        20) reason=queue_einval ;;
        21) reason=queue_enoent ;;
        22) reason=queue_enomem ;;
        23) reason=queue_enospc ;;
        24) reason=queue_ebusy ;;
        25) reason=queue_enodev ;;
        26) reason=queue_other ;;
        30) reason=misc_register ;;
        *)  reason=unknown ;;
    esac
    driver_error="${driver_error}_probe_${reason}"
}
