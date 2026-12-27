export default function RestartNotice() {
  return <section aria-label="Previous HA restart" className="space-y-1 border-l-2 border-vmm-warning pl-3 wrap-anywhere">
    <p role="alert" className="font-semibold text-vmm-warning">Previous HA restart unconfirmed. Do not start or activate this VM again.</p>
    <p>Check the VM on each host to identify any running copy. Verify which host has exclusive CoreSAN write
      access to every disk. A proposed destination does not identify the active host.</p>
  </section>
}
