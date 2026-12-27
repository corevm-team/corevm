export default function ActivationNotice() {
  return <section aria-label="RAM activation" className="space-y-1 border-l-2 border-vmm-warning pl-3 wrap-anywhere">
    <p role="alert" className="font-semibold text-vmm-warning">Activation is uncertain. HA could not confirm the RAM activation or the writer transition.</p>
    <p>Check both hosts for an active VM and verify exclusive CoreSAN write access. Do not repeat recovery or start either copy.</p>
  </section>
}
