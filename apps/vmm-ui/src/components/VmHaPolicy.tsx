import { diskAssignmentHelp } from '../api/coreSan'
import ActivationNotice from './ActivationNotice'
import RestartNotice from './RestartNotice'
import { Link, useLocation, useNavigationType } from 'react-router-dom'
import MirrorStatus from './MirrorStatus'
import { currentTarget, cvgCode, cvgHelp, cvgSource } from '../api/haPlacement'
import { firmwareCode, firmwareTarget } from '../api/firmwareEvidence'
import { closeCode, closeHold } from '../api/stopEvidence'
import { useVmStore } from '../stores/vmStore'
import { useClusterStore } from '../stores/clusterStore'
import { useEffect, useState } from 'react'
import axios from 'axios'
import api from '../api/client'
import { Review } from './Guide'
import Button from './Button'

import type { VmDetail } from '../api/types'
import { ramReviewPhase, activationReason, validActivation, restartBlocker, activationPending, evidence, matchesVm, restartCode, restartPending, type Gap, type MirrorReport } from '../api/haEvidence'
import Evidence from './HaEvidence'

interface Policy extends MirrorReport {
  vm_id: string
  mode: 'off' | 'restart' | 'ram_mirror' | null
  ha_protected?: boolean
  cluster_ha_enabled?: boolean
  host_monitoring?: boolean
}

function messages(list: unknown): list is string[] {
  return Array.isArray(list) && list.every(item => typeof item === 'string')
}

function enabled(flag?: boolean) {
  return flag === true ? 'Enabled' : flag === false ? 'Disabled' : 'Unknown'
}

function policyHold(p: Policy) {
  return closeHold(p.missing_evidence, p.ram_mirror?.missing_evidence)
}

function editable(p: Policy, vm: Pick<VmDetail, 'host_id'>) {
  if (!validActivation(p) || activationPending(p) || policyHold(p) || restartPending(p.missing_evidence, p.ram_mirror?.missing_evidence)) return false
  const gaps = [p.missing_evidence, p.ram_mirror?.missing_evidence].filter(list => list !== undefined)
  if (!gaps.every(evidence) || !matchesVm(gaps.flat(), vm)) return false
  if (p.ha_protected !== undefined && p.ha_protected !== (p.mode !== 'off')) return false
  return p.recovery_needs_review === false && ['off', 'restart', 'ram_mirror'].includes(p.mode ?? '') &&
    typeof p.cluster_ha_enabled === 'boolean' && typeof p.host_monitoring === 'boolean' &&
    messages(p.blockers) && !p.blockers.includes('VM operation pending, running or awaiting review')
}

export default function VmHaPolicy({ vm, stale, onDiagnosis }: { vm: VmDetail, stale: boolean, onDiagnosis: (target?: string | null, source?: string | null) => void }) {
  const id = vm.id
  const { state } = useLocation()
  const origin = useNavigationType() === 'PUSH' ? state?.haTask : undefined
  const hostId = vm.host_id
  const updateHaHolds = useVmStore(state => state.updateHaHolds)
  const remembered = useVmStore(state => state.haHolds.get(id))
  const hosts = useClusterStore(state => state.hosts)
  const path = '/api/vms/' + encodeURIComponent(id) + '/ha'
  const [policy, setPolicy] = useState<Policy | null>(null)
  const [choice, setChoice] = useState('')
  const [busy, setBusy] = useState(false)
  const [revision, setRevision] = useState(0)
  const [failed, setFailed] = useState<'server' | 'other'>()
  const de = navigator.language.startsWith('de')
  const [message, setMessage] = useState('')
  const [rejected, setRejected] = useState<Gap[]>()
  const [uncertain, setUncertain] = useState(false)

  function clearFeedback() {
    setMessage('')
    setRejected(undefined)
  }

  function reload() {
    setFailed(undefined)
    setUncertain(false)
    setPolicy(null)
    setChoice('')
    clearFeedback()
    setRevision(n => n + 1)
  }

  useEffect(() => {
    const controller = new AbortController()
    api.get<Policy>(path, { signal: controller.signal, timeout: 15000 }).then(({ data }) => {
      if (controller.signal.aborted) return
      if (data?.vm_id !== id) throw new Error('Unexpected VM')
      const gaps = data.missing_evidence
      const ram = data.ram_mirror?.missing_evidence
      const consistent = !stale && evidence(gaps) && (ram === undefined || evidence(ram)) &&
        matchesVm([...gaps, ...(ram ?? [])], { host_id: hostId })
      updateHaHolds(id, {
        close: policyHold(data) ? true : consistent && evidence(ram) ? false : undefined,
        review: data.recovery_needs_review === true || activationPending(data) || restartPending(gaps, ram) ? true
          : data.recovery_needs_review === false && validActivation(data) && (consistent || (!stale && editable(data, { host_id: hostId }))) ? false : undefined,
      })
      setPolicy(data)
    }).catch(error => {
      if (controller.signal.aborted) return
      const status = axios.isAxiosError(error) ? error.response?.status : undefined
      setFailed(status && status >= 500 && status < 600 ? 'server' : 'other')
    })
    return () => controller.abort()
  }, [path, id, hostId, stale, revision, updateHaHolds])

  const hold = closeHold(policy?.missing_evidence, policy?.ram_mirror?.missing_evidence, rejected)
  const lists = [policy?.missing_evidence, policy?.ram_mirror?.missing_evidence, rejected]
  const restart = restartPending(...lists)
  const activation = activationPending(policy)
  const blockers = policy && messages(policy.blockers) ? policy.blockers.filter(reason =>
    !activationReason(reason) && (!restart || reason !== restartBlocker)) : []
  const ramBlockers = messages(policy?.ram_mirror?.blockers) ? policy.ram_mirror.blockers : []
  const diskReasons = new Map<string, string>()
  for (const reason of [...blockers, ...ramBlockers]) {
    const help = reason === 'Disk inventory unavailable'
      ? de ? 'Das CoreSAN-Inventar ist nicht lesbar. Das belegt keine fehlende Zuordnung. Prüfen Sie erneut mit „Refresh HA“.'
        : 'Cannot read the CoreSAN inventory. This does not prove a disk assignment is missing. Use “Refresh HA” to check again.'
      : diskAssignmentHelp(reason)
    if (help) diskReasons.set(reason, help)
  }
  const otherBlockers = blockers.filter(reason => !diskReasons.has(reason))
  const otherRam = ramBlockers.filter(reason => !diskReasons.has(reason))
  const cvg = cvgSource(hostId, ...lists)
  const cvgHosts = cvg ? hosts.filter(h => h.id === cvg && h.cluster_id === vm.cluster_id) : []
  const reported = firmwareTarget(hostId, ...lists)
  const target = currentTarget(hosts, ...lists)
  const firmware = reported && target !== reported ? null : reported
  function remaining(gaps?: Gap[], historical = false) {
    return Array.isArray(gaps) ? gaps.filter(g => ![closeCode, firmwareCode, cvgCode].includes(g?.code) &&
      (g?.code !== restartCode || !evidence([g])) && (historical || g?.code !== 'quorum' || !evidence([g])))
      .map(g => target === null && g?.role === 'target' ? { ...g, host_id: null } : g) : gaps
  }
  const specialized = !!hold || firmware !== undefined || cvg !== undefined
  function showEvidence(gaps?: Gap[]) {
    return !!remaining(gaps)?.length || (!specialized && !restart && !gaps?.length)
  }
  const destinations = firmware ? hosts.filter(h => h.id === firmware && h.cluster_id === vm.cluster_id) : []
  const source = hold?.source
  const matching = source ? hosts.filter(h => h.id === source && h.cluster_id === vm.cluster_id) : []
  const blocked = restart || !!remembered || !!hold || stale || !policy || !editable(policy, vm) || uncertain || busy
  async function save() {
    if (blocked || !choice || choice === policy.mode) return
    setBusy(true)
    clearFeedback()
    try {
      const { data } = await api.put<Policy>(path, { mode: choice }, { timeout: 15000 })
      if (data?.vm_id !== id || data.mode !== choice || !editable(data, vm)) throw new Error('Unexpected policy')
      setPolicy(data)
      setChoice('')
      setMessage('Policy saved. This does not confirm automatic recovery.')
    } catch (e) {
      const response = axios.isAxiosError(e) ? e.response : null
      const body = response?.data
      if (response?.status === 409 && body?.vm_id === id && body.requested_mode === choice && body.mode === policy.mode) {
        setMessage(messages(body.blockers) && body.blockers.length ? body.blockers.join(' · ') : 'Policy change blocked.')
        if (closeHold(body.missing_evidence)) updateHaHolds(id, { close: true })
        if (restartPending(body.missing_evidence)) updateHaHolds(id, { review: true })
        if (evidence(body.missing_evidence) || closeHold(body.missing_evidence) || cvgSource(hostId, body.missing_evidence) !== undefined) setRejected(body.missing_evidence)
      } else {
        setUncertain(true)
        setMessage('Change could not be confirmed. Refresh HA before making another change.')
      }
    } finally { setBusy(false) }
  }

  return <section className="max-w-2xl space-y-4 text-sm wrap-anywhere">
    <div className="flex items-center justify-between flex-wrap gap-2">
      <h2 id="ha-heading" tabIndex={-1} className="text-lg font-semibold">High availability</h2>
      <Button size="sm" variant="outline" aria-disabled={busy} onClick={() => { if (!busy) reload() }}>Refresh HA</Button>
    </div>
    {origin?.vm === id && typeof origin.task === 'string' && origin.task && <Link
      className="block text-vmm-accent underline" to={'/operations/tasks?id=' + encodeURIComponent(origin.task)}
      state={{ haTask: origin, vmTasks: origin.filtered ? origin : undefined }}>Back to HA task · {origin.task}</Link>}
    <Link className="inline-block text-vmm-accent" to={'/operations/tasks?vm=' + encodeURIComponent(id)}>Recent VM tasks</Link>
    {restart && <RestartNotice />}
    {activation && <ActivationNotice phase={ramReviewPhase(id, policy)} />}
    {remembered?.review && !activation && !restart && <p role="alert" className="text-vmm-warning">Activation is uncertain. HA may have changed write ownership before sending a start request.
      Verify both hosts and exclusive storage ownership. Do not retry recovery or start either copy.</p>}
    {remembered?.close && !hold && <p role="alert">The last CoreSAN handover check is unresolved. Refresh HA to verify source FLUSH and CLOSE.</p>}
    {stale ? <p role="alert">VM inventory is out of date. Wait for the VM to refresh.</p> : failed ? <>
        {failed === 'server' ? <p role="alert" lang={de ? 'de' : 'en'}>{de
          ? 'Der Controller konnte die HA-Daten nicht liefern. Die CoreSAN-Zuordnung bleibt ungeprüft. Versuchen Sie es mit „Refresh HA“ erneut.'
          : 'Cannot read HA policy from the controller. CoreSAN assignments remain unverified. Use “Refresh HA” to try again.'}</p>
          : <p role="alert">Cannot read HA policy. Check administrator access and refresh.</p>}
        <Link className="inline-block text-vmm-accent underline" to={'/vms/' + encodeURIComponent(id) + '?tab=storage'}>Review attached disks</Link>
      </>
      : !policy ? <p role="status">Loading HA policy…</p> : <>
      <p>Restart HA attempts a new boot after failure. Unsaved memory is lost. A configured policy alone cannot guarantee recovery.</p>
      <Review rows={[
        ['Current policy', policy.mode === 'restart' ? 'Restart' : policy.mode === 'off' ? 'Off' : policy.mode === 'ram_mirror' ? 'RAM mirroring' : 'Unknown'],
        ['Cluster HA', enabled(policy.cluster_ha_enabled)],
        ['Host monitoring', enabled(policy.host_monitoring)],
      ]} />
      <MirrorStatus report={policy} />
      {hold && <section aria-label="CoreSAN handover" className="space-y-2 border-l-2 border-vmm-warning pl-3">
        <p role="alert" className="font-semibold text-vmm-warning">HA blocked · CoreSAN handover unresolved</p>
        <p>Migration source · {source ? (matching.length === 1 ? matching[0].hostname + ' (' + source + ')' : source) : 'Host unknown'}</p>
        <p>Verify the final FLUSH and CLOSE for every source disk, the destination acknowledgement and source fencing.
          A stopped VM or a local lock cannot confirm exclusive write access. Do not start either copy or clear locks.</p>
      </section>}
      {cvg !== undefined && <section aria-label="CVG1 checkpoint" className="space-y-2 border-l-2 border-vmm-warning pl-3">
        <h3 className="font-semibold">RAM recovery · CVG1 activity unverified</h3>
        <p>CVG1 source · {cvg ? (cvgHosts.length === 1 ? cvgHosts[0].hostname + ' (' + cvg + ')' : cvg) : 'Host unknown'}</p>
        <p>{cvgHelp}</p>
        <p>Use an authenticated checkpoint for the same VM instance, host, operation and device generation. Prevent new sessions until handover. Restart is a separate policy.</p>
      </section>}
      {firmware !== undefined && <section aria-label="Persistent firmware" className="space-y-2 border-l-2 border-vmm-warning pl-3">
        <h3 className="font-semibold">Persistent firmware state unverified</h3>
        <p>HA destination · {firmware ? (destinations.length === 1 ? destinations[0].hostname + ' (' + firmware + ')' : firmware) : 'Host unknown'}</p>
        <p>Verify that the destination can load the latest firmware variables for this VM. A local UEFI variable store may be stale.
          For RAM recovery, the variables must match the memory and device checkpoint.</p>
      </section>}
      {specialized && <Button size="sm" variant="outline" onClick={() => onDiagnosis(firmware, cvg)}>Open migration diagnosis</Button>}
      {!remembered && !hold && !editable(policy, vm) && <p role="alert">Incomplete policy or conflicting recovery status. Changes are disabled. Check current operations and refresh HA.</p>}
      {diskReasons.size > 0 && <section aria-label="CoreSAN disk assignments" className="space-y-2 border-l-2 border-vmm-warning pl-3">
        <h3 className="font-semibold">Check CoreSAN disk assignments</h3>
        <ul className="list-disc pl-5">{[...diskReasons].map(([reason, help]) => <li key={reason}>
          <span className="font-semibold">{policy.mode === 'ram_mirror' || !blockers.includes(reason)
            ? 'RAM mirroring'
            : policy.mode !== 'restart' ? 'HA'
            : ramBlockers.includes(reason) ? 'Restart and RAM mirroring' : 'Restart'}</span> · {help}
        </li>)}</ul>
        <Link className="inline-block text-vmm-accent underline" to={'/vms/' + encodeURIComponent(id) + '?tab=storage'}>Review attached disks</Link>
      </section>}
      {!!otherBlockers.length &&
        <ul className="list-disc pl-5 text-vmm-warning">{otherBlockers.map((reason, i) => <li key={i}>{reason}</li>)}</ul>}
      {policy.mode !== 'off' && showEvidence(policy.missing_evidence) &&
        <Evidence vm={vm} gaps={remaining(policy.missing_evidence)} />}
      {!hold && !restart && <>
        <div className="flex flex-wrap gap-3 items-end">
          <label>Change policy
            <select className="block mt-1 p-2 rounded-md bg-vmm-surface border border-vmm-border" disabled={blocked}
              value={choice} onChange={e => { setChoice(e.target.value); clearFeedback() }}>
              <option value="">Select a mode…</option>
              <option value="off">Off</option>
              <option value="restart">Restart</option>
            </select>
          </label>
          <Button disabled={blocked || !choice || choice === policy.mode} onClick={save}>{busy ? 'Saving…' : 'Save policy'}</Button>
        </div>
        {choice && choice !== policy.mode && <p>{choice === 'off' ? 'Saving disables automatic HA recovery for this VM.' : 'Saving requests restart protection. Missing isolation or disk evidence still blocks failover.'}</p>}
      </>}
      {message && <p role="status">{message}</p>}
      {rejected && !hold && ((!specialized && !restart) || !!remaining(rejected, true)?.length) && <section aria-label="Rejected policy"><h3>Requested policy blocked</h3><Evidence vm={vm} gaps={remaining(rejected, true)} /></section>}
      <details className="text-vmm-text-dim"><summary className="cursor-pointer">RAM mirroring prerequisites</summary>
        <p className="my-2">This portal does not enable RAM mirroring.</p>
        <p>How to interpret RAM checkpoint errors when reported</p>
        <ul className="list-disc pl-5">
          <li>Missing predecessor · The previous accepted frame is missing. Verify the frame sequence before applying a delta.</li>
          <li>Baseline mismatch · The delta belongs to another full memory image. Verify the stream and baseline before continuing.</li>
          <li>Confirmation pending · The latest frame has no matching acknowledgement. Verify the remote record for the same VM start and stream.</li>
        </ul>
        <p className="my-2">A missing checkpoint alone does not identify which step failed or prove recovery readiness.</p>
        {ramBlockers.length > otherRam.length && <p>RAM mirroring also requires the disk checks listed above.</p>}
        {!!otherRam.length && <ul className="list-disc pl-5">{otherRam.map((reason, i) => <li key={i}>{reason}</li>)}</ul>}
        {showEvidence(policy.ram_mirror?.missing_evidence) &&
          <Evidence vm={vm} gaps={remaining(policy.ram_mirror?.missing_evidence)} />}
      </details>
    </>}
  </section>
}
