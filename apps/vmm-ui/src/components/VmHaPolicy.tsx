import { useCallback, useState } from 'react'
import axios from 'axios'
import api from '../api/client'
import useInventoryRefresh from '../hooks/useInventoryRefresh'
import { Review } from './Guide'
import Button from './Button'

interface Policy {
  vm_id: string
  mode: 'off' | 'restart' | 'ram_mirror' | null
  cluster_ha_enabled: boolean
  host_monitoring: boolean
  recovery_needs_review?: boolean
  blockers: string[]
  ram_mirror: { available: boolean; blockers: string[] }
}

export default function VmHaPolicy({ id }: { id: string }) {
  const path = `/api/vms/${id}/ha`
  const [policy, setPolicy] = useState<Policy>()
  const [choice, setChoice] = useState('')
  const [busy, setBusy] = useState(false)
  const [message, setMessage] = useState('')
  const load = useCallback(async () => {
    const { data } = await api.get<Policy>(path)
    if (data.vm_id !== id) throw new Error('Unexpected VM')
    setPolicy(data)
  }, [path, id])
  const state = useInventoryRefresh(load)
  if (state === 'error') return <p role="alert">Cannot read HA policy. Check administrator access and reopen this tab.</p>
  if (!policy) return <p role="status">Loading HA policy…</p>

  async function save() {
    if (!choice || busy) return
    setBusy(true)
    setMessage('')
    try {
      const { data } = await api.put<Policy>(path, { mode: choice })
      if (data.vm_id !== id || data.mode !== choice) throw new Error('Unexpected policy')
      setPolicy(data)
      setChoice('')
      setMessage('Policy saved.')
    } catch (e) {
      const body = axios.isAxiosError(e) ? e.response?.data : null
      setMessage(body?.blockers?.join(' · ') || body?.error || 'Change could not be confirmed. Reopen this tab to check the current policy.')
    } finally { setBusy(false) }
  }

  return <section className="max-w-2xl space-y-4 text-sm">
    <h2 className="text-lg font-semibold">High availability</h2>
    <p>Restart HA attempts to start the VM on another host after failure. Unsaved memory is lost.</p>
    <Review rows={[
      ['Current policy', policy.mode === 'restart' ? 'Restart' : policy.mode === 'off' ? 'Off' : policy.mode || 'Unknown'],
      ['Cluster HA', policy.cluster_ha_enabled ? 'Enabled' : 'Disabled'],
      ['Host monitoring', policy.host_monitoring ? 'Enabled' : 'Disabled'],
    ]} />
    {!!policy.blockers.length && <p role={policy.recovery_needs_review ? 'alert' : 'status'} className="text-vmm-warning">{policy.blockers.join(' · ')}</p>}
    <div className="flex flex-wrap gap-3 items-end">
      <label>Change policy
        <select className="block mt-1 p-2 rounded-md bg-vmm-surface border border-vmm-border" disabled={busy || policy.recovery_needs_review}
          value={choice} onChange={e => { setChoice(e.target.value); setMessage('') }}>
          <option value="">Select a mode…</option>
          <option value="off">Off</option>
          <option value="restart">Restart</option>
        </select>
      </label>
      <Button disabled={busy || policy.recovery_needs_review || !choice || choice === policy.mode} onClick={save}>{busy ? 'Saving…' : 'Save policy'}</Button>
    </div>
    {message && <p role="status">{message}</p>}
    <details className="text-vmm-text-dim"><summary className="cursor-pointer">RAM mirroring prerequisites</summary>
      <p className="mt-2">This portal does not enable RAM mirroring.</p>
      <ul className="list-disc pl-5">{policy.ram_mirror.blockers.map(reason => <li key={reason}>{reason}</li>)}</ul>
    </details>
  </section>
}
