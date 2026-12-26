import { useEffect, useState } from 'react'
import axios from 'axios'
import api from '../api/client'
import { Review } from './Guide'
import Button from './Button'

import type { VmDetail } from '../api/types'
import { evidence, matchesVm, type Gap } from '../api/haEvidence'
import Evidence from './HaEvidence'

interface Policy {
  vm_id: string
  mode: 'off' | 'restart' | 'ram_mirror' | null
  ha_protected?: boolean
  cluster_ha_enabled?: boolean
  host_monitoring?: boolean
  recovery_needs_review?: boolean
  blockers?: string[]
  missing_evidence?: Gap[]
  ram_mirror?: { blockers?: string[], missing_evidence?: Gap[] }
}

function messages(list: unknown): list is string[] {
  return Array.isArray(list) && list.every(item => typeof item === 'string')
}

function enabled(flag?: boolean) {
  return flag === true ? 'Enabled' : flag === false ? 'Disabled' : 'Unknown'
}

function editable(p: Policy, vm: VmDetail) {
  const gaps = [p.missing_evidence, p.ram_mirror?.missing_evidence].filter(list => list !== undefined)
  if (!gaps.every(evidence) || !matchesVm(gaps.flat(), vm)) return false
  if (p.ha_protected !== undefined && p.ha_protected !== (p.mode !== 'off')) return false
  return p.recovery_needs_review === false && ['off', 'restart', 'ram_mirror'].includes(p.mode ?? '') &&
    typeof p.cluster_ha_enabled === 'boolean' && typeof p.host_monitoring === 'boolean' &&
    messages(p.blockers) && !p.blockers.includes('VM operation pending, running or awaiting review')
}

export default function VmHaPolicy({ vm, stale }: { vm: VmDetail, stale: boolean }) {
  const id = vm.id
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
      if (controller.signal.aborted) return
      if (data?.vm_id !== id) throw new Error('Unexpected VM')
      setPolicy(data)
    }).catch(() => { if (!controller.signal.aborted) setFailed(true) })
    return () => controller.abort()
  }, [path, id, revision])

  const blocked = stale || !policy || !editable(policy, vm) || uncertain || busy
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
    {stale ? <p role="alert">VM inventory is out of date. Wait for the VM to refresh.</p> : failed ? <p role="alert">Cannot read HA policy. Check administrator access and refresh.</p>
      : !policy ? <p role="status">Loading HA policy…</p> : <>
      <p>Restart HA attempts a new boot after failure. Unsaved memory is lost. A configured policy alone cannot guarantee recovery.</p>
      <Review rows={[
        ['Current policy', policy.mode === 'restart' ? 'Restart' : policy.mode === 'off' ? 'Off' : policy.mode === 'ram_mirror' ? 'RAM mirroring' : 'Unknown'],
        ['Cluster HA', enabled(policy.cluster_ha_enabled)],
        ['Host monitoring', enabled(policy.host_monitoring)],
      ]} />
      {policy.recovery_needs_review === true
        ? <p role="alert" className="text-vmm-warning">Activation is uncertain. Check both hosts and exclusive storage ownership. Do not retry recovery or start either copy.</p>
        : !editable(policy, vm) && <p role="alert">Incomplete policy or conflicting recovery status. Changes are disabled. Check current operations and refresh HA.</p>}
      {messages(policy.blockers) && !!policy.blockers.length &&
        <ul className="list-disc pl-5 text-vmm-warning">{policy.blockers.map((reason, i) => <li key={i}>{reason}</li>)}</ul>}
      {policy.mode !== 'off' && <Evidence vm={vm} gaps={policy.missing_evidence} />}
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
      {rejected && <section aria-label="Rejected policy"><h3>Requested policy blocked</h3><Evidence vm={vm} gaps={rejected} /></section>}
      <details className="text-vmm-text-dim"><summary className="cursor-pointer">RAM mirroring prerequisites</summary>
        <p className="my-2">This portal does not enable RAM mirroring.</p>
        {messages(policy.ram_mirror?.blockers) && <ul className="list-disc pl-5">{policy.ram_mirror.blockers.map((reason, i) => <li key={i}>{reason}</li>)}</ul>}
        <Evidence vm={vm} gaps={policy.ram_mirror?.missing_evidence} />
      </details>
    </>}
  </section>
}
