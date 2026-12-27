import { checkMigration, checkStoppedSource } from '../api/migrationCheck'
import { useEffect, useRef, useState } from 'react'
import { Link, useLocation, useNavigationType } from 'react-router-dom'
import axios from 'axios'
import api from '../api/client'
import { migrationRejection } from '../api/migrationReceipt'
import { drsCloseConflict } from '../api/stopEvidence'
import { drsStatus } from '../api/haEvidence'
import type { DrsRecommendation } from '../api/types'
import useAccess from '../hooks/useAccess'
import MigrationProofHelp from './MigrationProofHelp'
import { drsIdentity as identity, useClusterStore } from '../stores/clusterStore'
import { useVmStore } from '../stores/vmStore'
import Button from './Button'
import Card from './Card'
import SectionLabel from './SectionLabel'

type Check = ReturnType<typeof drsStatus>

// Only keep the last origin in memory. A name or row index can refer to
// another VM after the controller refreshes the pending list.
let returnFocus: { entry: string, identity: string } | undefined

function validId(id: string) {
  return typeof id === 'string' && id.length > 0 && id.trim() === id && id !== '.' && id !== '..'
}

async function readStatus(vm: string, signal: AbortSignal) {
  const { data } = await api.get('/api/vms/' + encodeURIComponent(vm) + '/ha', { signal, timeout: 10000 })
  const check = drsStatus(vm, data)
  if (!signal.aborted && (check.close || check.review)) {
    useVmStore.getState().updateHaHolds(vm, {
      close: check.close || undefined, review: check.review || undefined,
    })
  }
  return check
}

function Recommendation({ rec, status, admin, operator }: {
  rec: DrsRecommendation, status?: Check, admin: boolean, operator: boolean
}) {
  const { key } = useLocation()
  function remember(event: React.MouseEvent<HTMLAnchorElement>) {
    if (event.button === 0 && !event.ctrlKey && !event.metaKey && !event.altKey && !event.shiftKey) {
      returnFocus = { entry: key, identity: identity(rec) }
    }
  }
  const vm = rec.vm_id
  const href = '/vms/' + encodeURIComponent(vm)
  const holds = useVmStore(state => state.haHolds.get(vm))
  const writer = useVmStore(state => state.writerHolds.has(vm))
  const decision = useClusterStore(state => state.drsDecisions.get(vm))
  const refreshFailed = useClusterStore(state => !!state.drsRefreshFailedFor)
  const hold = useClusterStore(state => state.migrationHolds.get(vm))
  const busy = !!hold || !!decision || refreshFailed
  const [notice, setNotice] = useState('')
  const [historyBlocked, setHistoryBlocked] = useState(false)
  const [risk, setRisk] = useState('')
  const proofRejected = decision?.phase === 'rejected' && decision.proofFor === identity(rec)
  const ownHold = hold?.requestedBy === identity(rec)
  const german = navigator.language.startsWith('de')
  const diagnosis = useRef<HTMLAnchorElement>(null)
  const previousHold = useRef(hold)
  useEffect(() => {
    const justSubmitted = ownHold && previousHold.current !== hold
    previousHold.current = hold
    if (risk || ((proofRejected || justSubmitted) && !refreshFailed)) diagnosis.current?.focus()
  }, [risk, proofRejected, refreshFailed, ownHold, hold])
  const warning = useRef<HTMLParagraphElement>(null)
  useEffect(() => { if (historyBlocked) warning.current?.focus() }, [historyBlocked])
  const [uncertain, setUncertain] = useState(false)
  const pending = useRef<AbortController | null>(null)
  useEffect(() => () => pending.current?.abort(), [])
  const close = holds?.close || status?.close
  const review = holds?.review || status?.review
  const remembered = status?.complete && ((holds?.close && !status.close) || (holds?.review && !status.review))
  const disabled = !status?.complete || review || close || writer || uncertain

  async function act(apply: boolean) {
    if (!admin || busy || pending.current || uncertain || (apply && disabled)) return
    const controller = new AbortController()
    pending.current = controller
    setNotice('')
    let submitted = !apply
    try {
      await useClusterStore.getState().decideDrs(rec, apply, async () => {
        if (!apply) return true
        const fresh = await readStatus(vm, controller.signal)
        if (controller.signal.aborted) return false
        const state = useVmStore.getState()
        if (!fresh.complete || fresh.close || fresh.review || state.haHolds.has(vm) || state.writerHolds.has(vm)) {
          setNotice('The HA check changed or is incomplete. No migration was requested. Refresh recommendations.')
          setUncertain(true)
          return false
        }
        let reason = await checkMigration(vm, rec.source_host_id, controller.signal)
        if (!reason && !controller.signal.aborted) {
          reason = await checkStoppedSource({ vm, source: rec.source_host_id, cluster: rec.cluster_id, target: rec.target_host_id }, controller.signal)
        }
        if (controller.signal.aborted) return false
        if (reason) {
          setRisk(reason)
          setUncertain(true)
          return false
        }
        submitted = true
        return true
      })
    } catch (error) {
      if (!controller.signal.aborted) setUncertain(true)
      if (submitted && apply && axios.isAxiosError(error) && error.config?.method === 'post' &&
        migrationRejection(error.response?.status, error.response?.data, vm, rec.target_host_id) &&
        drsCloseConflict(vm, error.response?.status, error.response?.data)) {
        useVmStore.getState().updateHaHolds(vm, { close: true })
        if (!controller.signal.aborted) setHistoryBlocked(true)
        return
      }
      if (controller.signal.aborted) return
      if (!submitted) setNotice('HA check failed. No migration was requested. Refresh recommendations.')
    } finally {
      pending.current = null
    }
  }

  return <Card className="space-y-3 text-sm wrap-anywhere">
    <article tabIndex={-1} data-recommendation={identity(rec)} aria-label={'Recommendation ' + rec.id} className="space-y-2">
      <h3 className="font-semibold">Move {rec.vm_name} · {vm}</h3>
      <p className="text-vmm-text-dim">Source · {rec.source_host_name} ({rec.source_host_id})</p>
      <p id={'destination-' + rec.id} className="text-vmm-text-dim">Destination · {rec.target_host_name} ({rec.target_host_id})</p>
      <p id={'requirement-' + rec.id}>Apply requires a confirmed stopped source. It does not stop or restart the VM.</p>
      <p>{rec.priority} · {rec.reason}</p>
      {!admin ? <p>Ask an administrator to check HA and manage this recommendation.</p>
        : !status ? <p role="status">Checking VM recovery status…</p>
          : !status.complete && <p role="alert">Cannot verify the HA response for this VM. Refresh recommendations.</p>}
      {historyBlocked && <p role="alert" tabIndex={-1} ref={warning} className="text-vmm-warning">
        Apply blocked for VM {vm}. CoreSAN CLOSE history is unresolved or unreadable. Check earlier tasks before any further operation.{' '}
        <Link className="text-vmm-accent" onClick={remember} to={href + '?tab=migration'}>Migration diagnosis</Link>
      </p>}
      {!historyBlocked && remembered && <p role="status">A previous warning remains. Open Review HA to verify the latest status for this VM.</p>}
      {review && <p role="alert" className="text-vmm-warning">HA review required. Write ownership or activation is uncertain. Verify both hosts before migration.</p>}
      {!historyBlocked && close && <p role="alert" className="text-vmm-warning">CoreSAN CLOSE unresolved. Verify the final FLUSH and CLOSE on every source disk and confirm fencing.</p>}
      {writer && <p role="alert" className="text-vmm-warning">CoreSAN writer handoff unverified. Review migration diagnosis.</p>}
      {hold && <p role="alert" id={'hold-' + rec.id} lang={german ? 'de' : 'en'} className="text-vmm-warning">
        {german ? <>
          {hold.identityMismatch ? 'Die VM- oder Ziel-ID der Antwort passt nicht zum Auftrag.' : 'Die Bestätigung des Controllers fehlt.'}{' '}
          Der Ausgang ist ungewiss. Prüfen Sie die Migration von VM {vm} zum angeforderten Ziel {hold.target} auf beiden Hosts.
          Bis zur Klärung weder den Auftrag wiederholen noch eine Kopie starten.
        </> : <>
          {hold.identityMismatch ? 'The VM or destination ID in the response does not match this request.' : 'No confirmation from the controller.'}{' '}
          Outcome unknown for destination {hold.target}. Do not retry or start either copy. Check migration diagnosis for VM {vm} on both hosts.
        </>}
      </p>}
      {risk && <p role="alert" className="text-vmm-warning">
        {risk} No migration was requested. Review VM {vm} and refresh recommendations.
      </p>}
      {notice && <p role="alert">{notice}</p>}
      {decision && !notice && !historyBlocked && <p role="status" id={'decision-' + rec.id} className="text-vmm-warning">
        {decision.phase === 'requested' ? <>Cold migration requested for destination {decision.target}.{' '}
          <Link className="text-vmm-accent" to={'/operations/tasks?id=' + encodeURIComponent(decision.task!)}>Review migration task</Link>.
          {' '}Do not apply another proposal from this plan.</>
          : decision.phase === 'unknown' ? 'Dismissal unconfirmed. Check the current recommendations.'
          : proofRejected ? <MigrationProofHelp />
          : decision.proofFor ? <>Another recommendation for destination {decision.target} was rejected. Refresh recommendations before reviewing this proposal.</>
          : decision.phase === 'rejected' ? 'Controller rejected the request. ' + decision.reason + ' Review the VM and refresh recommendations.'
          : decision.phase === 'dismissed' ? 'Dismissal acknowledged. Waiting for the controller to remove this recommendation.'
          : 'Checking the decision for destination ' + decision.target + '. Other actions for this VM are paused.'}
      </p>}
      {operator && <div className="flex flex-wrap gap-x-4 gap-y-2 text-vmm-accent">
        <Link onClick={remember} to={href + '?tab=ha'}>{admin ? 'Review HA' : 'HA information'}</Link>
        {!historyBlocked && <Link ref={diagnosis} aria-describedby={hold ? 'hold-' + rec.id : proofRejected ? 'decision-' + rec.id : undefined} onClick={remember}
          state={proofRejected ? { proofRefusal: { vm, cluster: rec.cluster_id, source: rec.source_host_id, target: decision.target } } : undefined}
          to={href + '?tab=migration'}>Migration diagnosis</Link>}
      </div>}
      {admin && <div className="flex flex-wrap gap-2">
        <Button size="sm" aria-describedby={'destination-' + rec.id + ' requirement-' + rec.id} disabled={busy || disabled} onClick={() => act(true)}>Apply</Button>
        <Button size="sm" aria-describedby={'destination-' + rec.id} variant="outline" disabled={busy || uncertain} onClick={() => act(false)}>Dismiss</Button>
      </div>}
    </article>
  </Card>
}

export default function DrsRecommendations() {
  const { admin, operator } = useAccess()
  const { drsRecommendations, drsRefreshFailedFor, drsDecisions, fetchDrsRecommendations, placementRevision } = useClusterStore()
  const { key } = useLocation()
  const navigation = useNavigationType()
  const section = useRef<HTMLElement>(null)
  const [revision, setRevision] = useState(0)
  const [loaded, setLoaded] = useState<number>()
  const [failed, setFailed] = useState(false)
  const refreshWarning = useRef<HTMLParagraphElement>(null)
  const stale = !!drsRefreshFailedFor && (failed || loaded === revision)
  const accepted = drsRefreshFailedFor && drsDecisions.get(drsRefreshFailedFor)?.phase === 'requested'
  useEffect(() => {
    if (stale) refreshWarning.current?.focus()
  }, [stale, drsRefreshFailedFor])
  useEffect(() => {
    let active = true
    fetchDrsRecommendations(revision > 0).then(() => {
      if (active) setLoaded(revision)
    }).catch(() => { if (active) setFailed(true) })
    return () => { active = false }
  }, [fetchDrsRecommendations, revision])
  useEffect(() => {
    if (navigation !== 'POP' || returnFocus?.entry !== key || (!failed && loaded !== revision)) return
    const origin = returnFocus.identity
    returnFocus = undefined
    const area = section.current
    if (!area || document.activeElement !== document.body) return
    const row = Array.from(area.querySelectorAll<HTMLElement>('[data-recommendation]'))
      .find(item => item.dataset.recommendation === origin)
    const target = row ?? area
    target.focus()
  }, [key, navigation, failed, loaded, revision])
  return <section ref={section} tabIndex={-1} aria-label="Pending recommendations" className="space-y-3">
    <div className="flex flex-wrap items-center justify-between gap-2">
      <SectionLabel>Pending recommendations</SectionLabel>
      {stale && <p ref={refreshWarning} role="alert" tabIndex={-1} className="w-full text-sm text-vmm-warning wrap-anywhere">
        {accepted && <>Cold migration request accepted for VM {drsRefreshFailedFor}. </>}
        Plan refresh failed. These recommendations are out of date. Refresh recommendations to reload the list without repeating the action.
      </p>}
      <Button variant="outline" size="sm" onClick={() => { setFailed(false); setRevision(n => n + 1) }}>Refresh recommendations</Button>
    </div>
    <p className="text-sm text-vmm-text-dim">Applying requests a cold migration with downtime. Pending means proposed. The controller checks placement and CoreSAN before migration.</p>
    {failed && !stale ? <p role="alert">Cannot read recommendations. Check access and refresh.</p>
      : !stale && loaded !== revision ? <p role="status">Loading recommendations…</p>
        : <Pending key={JSON.stringify([admin, placementRevision, drsRecommendations])} rows={drsRecommendations} admin={admin} operator={operator} />}
  </section>
}

function Pending({ rows, admin, operator }: { rows: DrsRecommendation[], admin: boolean, operator: boolean }) {
  const [checks, setChecks] = useState(new Map<string, Check>())
  const pending = rows.filter(r => r?.status === 'pending')
  const valid = rows.every(r => typeof r?.status === 'string') &&
    pending.every(r => Number.isSafeInteger(r.id) && r.id > 0 && validId(r.vm_id) &&
      validId(r.cluster_id) && validId(r.source_host_id) && validId(r.target_host_id) &&
      r.source_host_id !== r.target_host_id &&
      [r.vm_name, r.source_host_name, r.target_host_name, r.reason, r.priority].every(value => typeof value === 'string')) &&
    new Set(pending.map(r => r.id)).size === pending.length
  const ids = JSON.stringify(valid ? [...new Set(pending.map(r => r.vm_id))] : [])
  useEffect(() => {
    if (!admin) return
    const controller = new AbortController()
    const queue: string[] = JSON.parse(ids)
    async function worker() {
      while (!controller.signal.aborted && queue.length) {
        const vm = queue.shift()!
        const result = await readStatus(vm, controller.signal).catch(() => drsStatus(vm, null))
        if (!controller.signal.aborted) setChecks(previous => new Map(previous).set(vm, result))
      }
    }
    for (let i = 0; i < 4; i++) void worker()
    return () => controller.abort()
  }, [admin, ids])
  if (!valid) return <p role="alert">Cannot identify pending recommendations. Refresh the list.</p>
  if (!pending.length) return <p>No pending recommendations.</p>
  const competing = new Set(pending.map(r => r.vm_id)).size < pending.length
  return <>
    {competing && <p className="text-sm text-vmm-warning">Multiple proposals for the same VM are alternatives. Compare destination IDs and choose only one.</p>}
    {pending.map(rec => <Recommendation key={identity(rec)}
      rec={rec} status={checks.get(rec.vm_id)} admin={admin} operator={operator} />)}
  </>
}
