import MigrationProofHelp from './MigrationProofHelp'
import { migrationSelection, sourceIdentity, stoppedSource, stopRequirement } from '../api/coldSource'
import { checkMigration, checkStoppedSource } from '../api/migrationCheck'
import { CpuProfile } from './CpuProfile'
import { cvgHelp } from '../api/haPlacement'
import { coldBlocker } from '../api/coreSan'
import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import { Link } from 'react-router-dom'
import type { VmDetail } from '../api/types'
import { useClusterStore } from '../stores/clusterStore'
import useInventoryRefresh from '../hooks/useInventoryRefresh'
import { formatRam } from '../utils/format'
import { Review, StepHeading } from './Guide'
import Button from './Button'

export default function ColdMigration({ vm, onClose, stale }: { vm: VmDetail; stale: boolean; onClose: () => void }) {
  const dialog = useRef<HTMLDialogElement>(null)
  const { hosts, fetchHosts, migrateVm } = useClusterStore()
  const state = useInventoryRefresh(fetchHosts, 10000)
  const [targetId, setTargetId] = useState('')
  const [expert, setExpert] = useState(false)
  const [review, setReview] = useState(false)
  const [approval, setApproval] = useState<string | null>('')
  const [original] = useState(() => sourceIdentity(vm))
  const [invalidated, setInvalidated] = useState(false)
  const fingerprint = migrationSelection(vm, targetId)
  const confirmed = approval === fingerprint
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const [risk, setRisk] = useState<{ preflight: string } | { vm: string, cluster: string, source: string, target: string }>()
  const [checking, setChecking] = useState(false)
  const check = useRef<AbortController | null>(null)
  const [task, setTask] = useState('')
  const [uncertain, setUncertain] = useState<{ vmId: string, destination: string, identityMismatch?: boolean }>()
  const submitted = useRef(false)
  const diagnosis = useRef<HTMLAnchorElement>(null)
  const rejection = useRef<HTMLParagraphElement>(null)
  useEffect(() => {
    if (uncertain || risk) diagnosis.current?.focus()
    else if (error && !busy) rejection.current?.focus()
  }, [uncertain, risk, error, busy])
  const sources = hosts.filter(host => host.id === vm.host_id)
  const source = sources.length === 1 ? sources[0] : undefined
  const candidates = hosts.filter(h => h.id !== vm.host_id && h.cluster_id === vm.cluster_id &&
    h.status === 'online' && h.connection_state !== 'disconnected' && !h.maintenance_mode && h.free_ram_mb >= vm.config.ram_mb && h.cpu_cores >= vm.config.cpu_cores)
  const target = candidates.find(host => host.id === targetId)
  const blocker = coldBlocker(vm.config)
  const hostIdentity = source && JSON.stringify([source.id, source.cluster_id, source.address, source.registered_at, source.san_node_id])
  const [originalHost, setOriginalHost] = useState(hostIdentity)
  if (!originalHost && hostIdentity) setOriginalHost(hostIdentity)
  const sourceOnline = !!source && ['online', 'maintenance'].includes(source.status) &&
    source.connection_state !== 'disconnected' && source.cluster_id === vm.cluster_id
  const changed = invalidated || original !== sourceIdentity(vm) || stale ||
    (!!originalHost && originalHost !== hostIdentity) ||
    state === 'error' || (state === 'ready' && !sourceOnline)
  if (changed && !invalidated) setInvalidated(true)
  const eligible = !changed && !blocker && state === 'ready' && sourceOnline
  const valid = eligible && stoppedSource(vm)
  const compareOnly = eligible && (vm.state === 'running' || vm.state === 'paused')
  const sourceWarning = changed ? 'The source changed or could not be verified. Close this dialog and check the current VM and host.'
    : !stoppedSource(vm) ? 'Source state · ' + (vm.state || 'unknown') + '. Verify shutdown on the source host before opening a new request.' : ''
  useEffect(() => {
    if (changed && !busy && !task && !uncertain) diagnosis.current?.focus()
  }, [changed, busy, task, uncertain])
  // Expire approval even if a later poll restores the exact earlier values.
  if (approval && (!confirmed || !valid || !target)) setApproval(null)
  const summary = review || expert
  // Invalidate a pending read when approval, eligibility or the route changes.
  useLayoutEffect(() => () => check.current?.abort(), [confirmed, valid, fingerprint, target?.id])

  // Close while the dialog is still connected so native focus restoration
  // runs before React removes it and before a destination page takes focus.
  useLayoutEffect(() => {
    const element = dialog.current!
    element.showModal()
    return () => element.close()
  }, [])

  async function submit() {
    if (!valid || !source || !vm.cluster_id || busy || task || submitted.current) return
    if (!target) return setError('Select an eligible destination host.')
    if (!summary) {
      setError('')
      setReview(true)
      return
    }
    if (!confirmed) return
    const request = { vmId: vm.id, destination: target.id }
    submitted.current = true
    setBusy(true)
    setError('')
    try {
      const controller = new AbortController()
      check.current = controller
      setChecking(true)
      let reason = await checkMigration(vm.id, source.id, controller.signal)
      if (!reason && !controller.signal.aborted) {
        reason = await checkStoppedSource({ vm: vm.id, target: target.id, source: source.id,
          cluster: vm.cluster_id, selection: fingerprint }, controller.signal)
      }
      check.current = null
      setChecking(false)
      if (controller.signal.aborted) {
        submitted.current = false
        setApproval('')
        setError('Selection changed during verification. No migration was requested.')
        return
      }
      if (reason) {
        setRisk({ preflight: reason })
        return
      }
      const { task, rejection, blocked, missingProof, identityMismatch } = await migrateVm(request.vmId, source.id, request.destination)
      if (task) setTask(`/operations/tasks?id=${encodeURIComponent(task)}`)
      else if (missingProof) setRisk({ vm: request.vmId, cluster: vm.cluster_id, source: source.id, target: request.destination })
      else if (rejection || blocked) {
        submitted.current = false
        setApproval('')
        setError(blocked ? 'Review the previous migration first. No new request was sent.' : `Controller rejected the request. ${rejection}`)
      } else setUncertain({ ...request, identityMismatch })
    } finally { setBusy(false) }
  }

  return <dialog ref={dialog} aria-labelledby="migration-title" onCancel={event => {
    event.preventDefault()
    if (!busy) onClose()
  }} className="m-auto w-lg max-w-[94vw] max-h-[92dvh] rounded-xl bg-vmm-surface text-vmm-text border border-vmm-border p-5 space-y-4 backdrop:bg-black/65">
    <div className="flex items-center justify-between flex-wrap gap-2">
      <h2 id="migration-title" className="text-lg font-semibold">Cold migration</h2>
      {!task && !uncertain && !risk && <Button size="sm" variant="ghost" disabled={busy} onClick={() => {
        setExpert(!expert); setReview(false); setApproval(''); setError('')
      }}>{expert ? 'Guided setup' : 'Expert mode'}</Button>}
    </div>
    {risk ? <div className="space-y-3 wrap-anywhere">
      <p role="alert" id="migration-risk" className="text-vmm-warning">
        {'preflight' in risk
          ? <>{risk.preflight} No migration was requested. Review VM {vm.id} before trying again.</>
          : <MigrationProofHelp />}
      </p>
      <Link ref={diagnosis} aria-describedby="migration-risk" className="block text-vmm-accent underline"
        state={'preflight' in risk ? undefined : { proofRefusal: risk }}
        to={'/vms/' + encodeURIComponent(vm.id) + '?tab=migration'} onClick={onClose}>Migration diagnosis</Link>
      <Button variant="outline" onClick={onClose}>Close</Button>
    </div> : uncertain ? <div className="space-y-3 wrap-anywhere">
      <p role="alert" id="migration-unknown" className="text-vmm-warning">
        {uncertain.identityMismatch && navigator.language.startsWith('de')
          ? <span lang="de">Die VM- oder Ziel-ID der Antwort passt nicht zum Auftrag. Der Ausgang ist ungewiss.
            Prüfen Sie die Übergabe auf beiden Hosts. Bis zur Klärung weder den Auftrag wiederholen noch eine Kopie starten.</span>
          : <>{uncertain.identityMismatch && 'The VM or destination ID in the response does not match this request. '}
            Migration request unconfirmed. The controller may have accepted it. Do not retry or start either copy until you verify the handover.</>}
      </p>
      <p>VM ID · {uncertain.vmId}</p>
      <p>Requested destination · {uncertain.destination}</p>
      <div className="flex flex-wrap gap-3 items-center">
        <Link ref={diagnosis} aria-describedby="migration-unknown" className="text-vmm-accent underline"
          to={'/vms/' + encodeURIComponent(uncertain.vmId) + '?tab=migration'} onClick={onClose}>Migration diagnosis</Link>
        <Button variant="outline" onClick={onClose}>Close</Button>
      </div>
    </div> : task ? <>
      <p role="status">Request accepted. Follow the task to verify completion.</p>
      <div className="flex gap-4 items-center justify-end">
        <Button variant="outline" onClick={onClose}>Close</Button>
        <Link className="text-vmm-accent" to={task}>View task</Link>
      </div>
    </> : <>
      {!expert && <StepHeading steps={['Choose destination', 'Review migration']} index={review ? 1 : 0}>
        {review ? 'Verify both hosts and plan for downtime.' : 'Only online hosts in this cluster with enough reported CPU and free memory are listed.'}
      </StepHeading>}
      {sourceWarning && !busy && <div className="space-y-2 wrap-anywhere">
        <p id="migration-source-warning" role="alert" className="text-sm text-vmm-warning">{sourceWarning} {compareOnly && 'Destination selection is for read-only CPU comparison. Migration is blocked.'}</p>
        <Link ref={diagnosis} aria-describedby="migration-source-warning" className="text-vmm-accent underline"
          to={'/vms/' + encodeURIComponent(vm.id) + '?tab=migration'} onClick={onClose}>Migration diagnosis</Link>
      </div>}
      <p className="text-sm text-vmm-warning">{stopRequirement} The controller must verify the source and destination. Selecting a destination confirms neither quorum nor active RAM mirroring. Verify the CoreSAN volume identity of every disk slot, exclusive write access and target availability. A mount alone is insufficient.</p>
      <p className="text-sm text-vmm-text-muted">External TPM state cannot be verified or transferred. If this guest relies on an external TPM, cancel and keep it on the source host.</p>
      {expert && !busy && <nav aria-label="Review this VM" className="flex flex-wrap gap-3 text-sm text-vmm-accent wrap-anywhere">
        <Link onClick={onClose} to={'/vms/' + encodeURIComponent(vm.id) + '?tab=ha'}>Review HA · {vm.id}</Link>
        <Link to={'/operations/tasks?vm=' + encodeURIComponent(vm.id)}>Recent VM tasks</Link>
      </nav>}
      {expert && <p className="text-sm text-vmm-text-dim">CVG1 checkpoint · {cvgHelp} A stopped source does not establish this proof.</p>}
      {state === 'loading' ? <p role="status">Loading hosts…</p>
        : blocker ? <div className="space-y-2 wrap-anywhere">
          <p role="alert">{blocker}</p>
          {vm.state === 'stopped' && !stale && !busy
            ? <Link className="text-vmm-accent underline" to={`/vms/${encodeURIComponent(vm.id)}/settings`}>Open VM settings</Link>
            : <p className="text-sm">Edit settings from the VM overview once the VM is confirmed stopped.</p>}
        </div>
        : !valid && !compareOnly ? null
        : !candidates.length ? <p role="status">No eligible target. Check host capacity, maintenance mode and cluster membership.</p>
        : !review && <label className="block text-sm">Destination host
          <select className="block w-full mt-2 rounded-md p-2 bg-vmm-bg border border-vmm-border" disabled={busy}
            value={target?.id || ''} onChange={e => { setTargetId(e.target.value); setApproval(''); setError('') }}>
            <option value="">Select a host…</option>
            {candidates.map(h => <option key={h.id} value={h.id}>{h.hostname} · {h.id} · {formatRam(h.free_ram_mb)} free</option>)}
          </select>
        </label>}
      {target && compareOnly && !busy && <CpuProfile vm={vm} target={target} />}
      {summary && <Review rows={[
        ['Machine', vm.name], ['Current state', vm.state], ['Source', source?.hostname || 'Unavailable'],
        ['Destination', target?.hostname || 'Select a destination'], ['Resources', `${vm.config.cpu_cores} vCPU · ${formatRam(vm.config.ram_mb)}`],
      ]} />}
      {approval === null && target && valid && <p role="status" className="text-sm text-vmm-warning">
        The VM or host eligibility changed. Review the current resources and destination, then confirm again.
      </p>}
      {summary && target && valid && <label className="flex gap-2 items-center text-sm">
        <input type="checkbox" checked={confirmed} disabled={busy} onChange={e => setApproval(e.target.checked ? fingerprint : '')} />
        I confirm the VM should remain stopped and request the controller checks.
      </label>}
      {error && <p ref={rejection} tabIndex={-1} role="alert" className="text-sm text-vmm-danger wrap-anywhere">{error}</p>}
      <div className="flex flex-wrap gap-2 justify-end">
        <Button variant="ghost" disabled={busy} onClick={onClose}>Cancel</Button>
        {review && <Button variant="outline" disabled={busy} onClick={() => { setReview(false); setApproval(''); setError('') }}>Back</Button>}
        <Button disabled={busy || !valid || !candidates.length || (summary && (!confirmed || !target))} onClick={submit}>
          {checking ? 'Checking migration…' : busy ? 'Submitting…' : summary ? 'Start cold migration' : 'Next'}
        </Button>
      </div>
    </>}
  </dialog>
}
