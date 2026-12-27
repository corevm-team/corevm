import { useLayoutEffect, useRef, useState } from 'react'
import { useVmStore } from '../stores/vmStore'
import Button from './Button'
import type { Host } from '../api/types'
import api from '../api/client'
import useAccess from '../hooks/useAccess'

interface Props {
  onClose: () => void
  host: Host
  exiting: boolean
  ready: boolean
  onAccepted: (message: string) => void
}

export default function MaintenanceDialog({ onClose, host, exiting, ready, onAccepted }: Props) {
  const { admin } = useAccess()
  const ref = useRef<HTMLDialogElement>(null)
  const { vms } = useVmStore()
  const [mode, setMode] = useState<'migrate' | 'shutdown'>('migrate')
  const [approval, setApproval] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const assigned = vms.filter(v => v.host_id === host.id)
  const running = assigned.filter(v => v.state === 'running')
  const snapshot = JSON.stringify([host.id, host.status, mode, assigned.map(vm => [vm.id, vm.state])])
  const changed = exiting !== !!host.maintenance_mode
  const allowed = admin && ready && !changed && !busy && !error && approval === snapshot

  useLayoutEffect(() => {
    const dialog = ref.current!
    dialog.showModal()
    return () => dialog.close()
  }, [])

  async function submit() {
    if (!allowed) return
    setBusy(true)
    const endpoint = '/api/hosts/' + encodeURIComponent(host.id) + (exiting ? '/activate' : '/maintenance')
    try {
      const { data } = await api.post(endpoint, exiting ? undefined : { mode }, { timeout: 15000 })
      if (data?.ok !== true || (!exiting && data.mode !== mode)) throw new Error('Unconfirmed maintenance response')
      onAccepted(exiting ? 'Exit accepted. Verify host health before placing new workloads.'
        : 'Maintenance accepted. Background work may still fail. Check host events and each VM before servicing the host.')
    } catch {
      setError('Maintenance change unconfirmed. Close this dialog and check host status, events and VM states before trying again.')
    } finally { setBusy(false) }
  }

  return <dialog ref={ref} aria-labelledby="maintenance-title"
    onCancel={e => { e.preventDefault(); if (!busy) onClose() }}
    className="m-auto w-lg max-w-[94vw] max-h-[92dvh] overflow-y-auto rounded-xl border border-vmm-border p-5 space-y-4 bg-vmm-surface text-vmm-text text-sm wrap-anywhere backdrop:bg-black/60">
    <div className="flex items-center flex-wrap gap-2 justify-between">
      <h2 className="text-base font-semibold" id="maintenance-title">{exiting ? 'Exit maintenance' : 'Maintenance impact'}</h2>
      <Button variant="outline" size="sm" disabled={busy} onClick={onClose}>{admin && !error ? 'Cancel' : 'Close'}</Button>
    </div>
    <p>{host.hostname} · {host.address}</p>
    {!admin && <p className="text-vmm-text-dim">Read-only preview. Only an administrator can change maintenance mode.</p>}
    {changed && <p role="alert">Maintenance status changed. Close and reopen this dialog.</p>}
    {!ready ? <p role="alert">Current inventory unavailable. Wait for a successful refresh.</p> : <>
      <p>{assigned.length} assigned · {running.length} running</p>
      {!!assigned.length && <ul className="space-y-1">
        {assigned.map(vm => <li key={vm.id}>{vm.name} · {vm.state}</li>)}
      </ul>}
    </>}
    {exiting ? <p>Exiting makes the host eligible for placement again. It does not move VMs back or restart stopped VMs.</p> : <>
      <fieldset disabled={busy || !!error} className="min-w-0 space-y-2">
        <legend className="font-semibold">Workload handling</legend>
        <label className="block"><input type="radio" name="mode" checked={mode === 'migrate'} onChange={() => { setMode('migrate'); setApproval('') }} /> Cold migration</label>
        <label className="block"><input type="radio" name="mode" checked={mode === 'shutdown'} onChange={() => { setMode('shutdown'); setApproval('') }} /> Shut down running VMs</label>
      </fieldset>
      <p className="text-vmm-warning">{mode === 'migrate'
        ? 'Remote cold migration requires confirmed stopped VMs. Running, paused or unverified VMs can remain on this host. Migration does not request shutdown. Check each assignment and CoreSAN ownership before maintenance.'
        : 'Only running VMs receive a stop request. No VM is moved. Plan for downtime and a separate restart. Check paused and transitioning VMs individually.'}</p>
      <p>Maintenance mode is set before background work finishes. Verify host events and VM states before servicing the host.</p>
    </>}
    {error && <p role="alert" className="text-vmm-warning">{error}</p>}
    {admin && !error && <>
      <label className="block"><input type="checkbox" disabled={!ready || changed || busy}
        checked={approval === snapshot} onChange={event => setApproval(event.target.checked ? snapshot : '')} /> I reviewed the impact on this host and its VMs.</label>
      <Button disabled={!allowed} onClick={submit}>{busy ? 'Submitting…' : exiting ? 'Confirm exit' : 'Confirm maintenance'}</Button>
    </>}
  </dialog>
}
