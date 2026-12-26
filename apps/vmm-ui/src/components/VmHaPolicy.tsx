import { useEffect, useState } from 'react'
import axios from 'axios'
import api from '../api/client'
import { Review } from './Guide'
import Button from './Button'

interface Gap {
  code: string
  role: 'source' | 'target' | 'cluster'
  host_id?: string | null
  slot?: number
}

interface Policy {
  vm_id: string
  mode: 'off' | 'restart' | 'ram_mirror' | null
  cluster_ha_enabled?: boolean
  host_monitoring?: boolean
  recovery_needs_review?: boolean
  blockers?: string[]
  missing_evidence?: Gap[]
  ram_mirror?: { blockers?: string[], missing_evidence?: Gap[] }
}

const reasons: Record<string, string> = {
  quorum: 'Proof of cluster quorum',
  host_fence: 'Proof that the source host is isolated',
  atomic_activation: 'Proof that the destination can activate the VM only once',
  consistent_checkpoint: 'Consistent memory and disk checkpoint',
  disk_inventory: 'Complete disk inventory',
  exclusive_writer: 'Proof of exclusive disk write access',
  coresan_identity: 'Verified CoreSAN volume identity',
  remote_generation: 'Matching replica generation',
  receipt_verify: 'Verified receipt from the remote host',
}

function messages(list: unknown): list is string[] {
  return Array.isArray(list) && list.every(item => typeof item === 'string')
}

function evidence(list: unknown): list is Gap[] {
  return Array.isArray(list) && list.every(gap => typeof gap?.code === 'string' && gap.code &&
    ['source', 'target', 'cluster'].includes(gap.role) && (gap.host_id == null || typeof gap.host_id === 'string') &&
    (gap.slot === undefined || (Number.isSafeInteger(gap.slot) && gap.slot >= 0)))
}

function Evidence({ gaps }: { gaps?: Gap[] }) {
  if (!evidence(gaps)) return <p>Detailed evidence is unavailable from this controller.</p>
  if (!gaps.length) return <p>No evidence gaps reported. Recovery readiness is unconfirmed.</p>
  return <div className="space-y-1">
    <h3 className="font-semibold">Missing evidence</h3>
    <ul className="space-y-2 border-l-2 border-vmm-warning pl-3">
      {gaps.map((gap, i) => <li key={i}>
        <span className="block text-xs text-vmm-text-dim">
          {gap.role === 'cluster' ? 'Cluster' : (gap.role === 'source' ? 'Source' : 'Destination') + ' · ' + (gap.host_id || 'Host unknown')}
          {gap.slot !== undefined && ' · Disk slot ' + gap.slot}
        </span>
        {Object.hasOwn(reasons, gap.code) ? reasons[gap.code] : 'Unrecognized requirement · ' + gap.code}
      </li>)}
    </ul>
  </div>
}

function enabled(flag?: boolean) {
  return flag === true ? 'Enabled' : flag === false ? 'Disabled' : 'Unknown'
}

function editable(p: Policy) {
  return p.recovery_needs_review === false && ['off', 'restart', 'ram_mirror'].includes(p.mode ?? '') &&
    typeof p.cluster_ha_enabled === 'boolean' && typeof p.host_monitoring === 'boolean' &&
    messages(p.blockers) && (p.missing_evidence === undefined || evidence(p.missing_evidence))
}

export default function VmHaPolicy({ id }: { id: string }) {
  const path = '/api/vms/' + encodeURIComponent(id) + '/ha'
  const [policy, setPolicy] = useState<Policy | null>(null)
  const [choice, setChoice] = useState('')
  const [busy, setBusy] = useState(false)
  const [revision, setRevision] = useState(0)
  const [failed, setFailed] = useState(false)
  const [message, setMessage] = useState('')
  const [rejected, setRejected] = useState<Gap[]>()
  const [uncertain, setUncertain] = useState(false)

  function clearFeedback() {
    setMessage('')
    setRejected(undefined)
  }

  function reload() {
    setFailed(false)
    setUncertain(false)
    setPolicy(null)
    setChoice('')
    clearFeedback()
    setRevision(n => n + 1)
  }

  useEffect(() => {
    const controller = new AbortController()
    api.get<Policy>(path, { signal: controller.signal, timeout: 15000 }).then(({ data }) => {
      if (data?.vm_id !== id) throw new Error('Unexpected VM')
      setPolicy(data)
    }).catch(() => { if (!controller.signal.aborted) setFailed(true) })
    return () => controller.abort()
  }, [path, id, revision])

  const blocked = !policy || !editable(policy) || uncertain || busy
  async function save() {
    if (blocked || !choice || choice === policy.mode) return
    setBusy(true)
    clearFeedback()
    try {
      const { data } = await api.put<Policy>(path, { mode: choice }, { timeout: 15000 })
      if (data?.vm_id !== id || data.mode !== choice || !editable(data)) throw new Error('Unexpected policy')
      setPolicy(data)
      setChoice('')
      setMessage('Policy saved. This does not confirm automatic recovery.')
    } catch (e) {
      const response = axios.isAxiosError(e) ? e.response : null
      const body = response?.data
      if (response?.status === 409 && body?.vm_id === id && body.requested_mode === choice && body.mode === policy.mode) {
        setMessage(messages(body.blockers) && body.blockers.length ? body.blockers.join(' · ') : 'Policy change blocked.')
        if (evidence(body.missing_evidence)) setRejected(body.missing_evidence)
      } else {
        setUncertain(true)
        setMessage('Change could not be confirmed. Refresh HA before making another change.')
      }
    } finally { setBusy(false) }
  }

  return <section className="max-w-2xl space-y-4 text-sm wrap-anywhere">
    <div className="flex items-center justify-between flex-wrap gap-2">
      <h2 className="text-lg font-semibold">High availability</h2>
      <Button size="sm" variant="outline" aria-disabled={busy} onClick={() => { if (!busy) reload() }}>Refresh HA</Button>
    </div>
    {failed ? <p role="alert">Cannot read HA policy. Check administrator access and refresh.</p>
      : !policy ? <p role="status">Loading HA policy…</p> : <>
      <p>Restart HA attempts a new boot after failure. Unsaved memory is lost. A configured policy alone cannot guarantee recovery.</p>
      <Review rows={[
        ['Current policy', policy.mode === 'restart' ? 'Restart' : policy.mode === 'off' ? 'Off' : policy.mode === 'ram_mirror' ? 'RAM mirroring' : 'Unknown'],
        ['Cluster HA', enabled(policy.cluster_ha_enabled)],
        ['Host monitoring', enabled(policy.host_monitoring)],
      ]} />
      {policy.recovery_needs_review === true
        ? <p role="alert" className="text-vmm-warning">Activation is uncertain. Check both hosts and exclusive storage ownership. Do not retry recovery or start either copy.</p>
        : !editable(policy) && <p role="alert">Incomplete policy or recovery status. Changes are disabled until the controller provides a complete response.</p>}
      {messages(policy.blockers) && !!policy.blockers.length &&
        <ul className="list-disc pl-5 text-vmm-warning">{policy.blockers.map((reason, i) => <li key={i}>{reason}</li>)}</ul>}
      {policy.mode !== 'off' && <Evidence gaps={policy.missing_evidence} />}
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
      {message && <p role="status">{message}</p>}
      {rejected && <section aria-label="Rejected policy"><h3>Requested policy blocked</h3><Evidence gaps={rejected} /></section>}
      <details className="text-vmm-text-dim"><summary className="cursor-pointer">RAM mirroring prerequisites</summary>
        <p className="my-2">This portal does not enable RAM mirroring.</p>
        {messages(policy.ram_mirror?.blockers) && <ul className="list-disc pl-5">{policy.ram_mirror.blockers.map((reason, i) => <li key={i}>{reason}</li>)}</ul>}
        <Evidence gaps={policy.ram_mirror?.missing_evidence} />
      </details>
    </>}
  </section>
}
