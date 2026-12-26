import { useLayoutEffect, useRef, useState } from 'react'
import axios from 'axios'
import api from '../api/client'
import { canonicalUuid } from '../api/coreSan'
import { cpuFailure, cpuFinding, cpuProfilePath, type CpuSelection } from '../api/cpuProfile'
import type { Host, VmDetail } from '../api/types'
import useInventoryRefresh from '../hooks/useInventoryRefresh'
import { useClusterStore } from '../stores/clusterStore'
import Button from './Button'

function Report({ selection }: { selection: CpuSelection }) {
  const request = useRef<AbortController | null>(null)
  const [result, setResult] = useState<ReturnType<typeof cpuFinding>>()
  const [failure, setFailure] = useState('')
  const [loading, setLoading] = useState(false)
  useLayoutEffect(() => () => request.current?.abort(), [])

  async function check() {
    if (request.current) return
    const controller = new AbortController()
    request.current = controller
    const expected = { ...selection, start: selection.start ?? result?.start }
    setResult(undefined)
    setFailure('')
    setLoading(true)
    try {
      const { status, data } = await api.get(cpuProfilePath(expected), {
        signal: controller.signal, timeout: 15000, headers: { 'Cache-Control': 'no-cache' },
      })
      if (controller.signal.aborted) return
      const finding = cpuFinding(expected, status, data)
      if (finding) setResult(finding)
      else setFailure(cpuFailure(typeof data === 'string' && data.trimStart().startsWith('<') ? 404 : status))
    } catch (error) {
      if (!controller.signal.aborted) setFailure(cpuFailure(axios.isAxiosError(error) ? error.response?.status : undefined))
    } finally {
      if (!controller.signal.aborted) {
        request.current = null
        setLoading(false)
      }
    }
  }

  return <section aria-label="CPU profile diagnosis" className="space-y-2 text-sm wrap-anywhere">
    <p>VM {selection.vm} · Source {selection.source} → Destination {selection.target}</p>
    <p className="text-vmm-text-dim">Optional read-only snapshot. Matching CPU model names do not prove compatibility.
      This check cannot approve live migration or start a transfer.</p>
    <Button type="button" variant="outline" size="sm" aria-disabled={loading} onClick={check}>Check CPU profile</Button>
    <div role="status" className="space-y-1">
      {loading && 'Checking the VM start and both hosts…'}
      {failure && <p className="text-vmm-warning">{failure}</p>}
      {result && <>
        <p className="text-vmm-warning font-semibold">Live migration blocked. {result.message}</p>
        <p>VM start · {result.start}</p>
        <p className="text-vmm-text-dim">{result.reason}</p>
      </>}
    </div>
  </section>
}

function hostKey(host: Host) {
  return [host.id, host.cluster_id, host.registered_at, host.address, host.status, host.connection_state,
    host.maintenance_mode, host.san_enabled, host.san_node_id]
}

export function CpuProfile({ vm, target }: { vm: VmDetail, target: Host }) {
  const hosts = useClusterStore(state => state.hosts)
  const sources = hosts.filter(h => h.id === vm.host_id)
  const source = sources[0]
  if (!['running', 'paused'].includes(vm.state)) return <p className="text-sm">CPU profiling requires a running or paused source VM.</p>
  if (!vm.cluster_id || sources.length !== 1 || hosts.filter(h => h.id === target.id).length !== 1 ||
    !source || source.id === target.id || [source, target].some(h => !h.id || h.cluster_id !== vm.cluster_id ||
      h.connection_state === 'disconnected' || !['online', 'maintenance'].includes(h.status)) ||
    (vm.vm_start_id != null && !canonicalUuid(vm.vm_start_id))) {
    return <p role="status">CPU check unavailable. Verify the VM start and both host connections.</p>
  }
  const key = JSON.stringify([vm.id, vm.state, vm.updated_at, vm.vm_start_id, hostKey(source), hostKey(target)])
  return <Report key={key} selection={{ vm: vm.id, source: source.id, target: target.id, start: vm.vm_start_id ?? undefined }} />
}

function Picker({ vm }: { vm: VmDetail }) {
  const { hosts, fetchHosts } = useClusterStore()
  const state = useInventoryRefresh(fetchHosts, 10000)
  const [id, setId] = useState('')
  const choices = hosts.filter(h => h.cluster_id === vm.cluster_id && h.id !== vm.host_id &&
    h.status === 'online' && !h.maintenance_mode && h.connection_state !== 'disconnected')
  const target = choices.find(h => h.id === id)
  if (state !== 'ready') return <p role="status">{state === 'error' ? 'Cannot load hosts. Retrying…' : 'Loading hosts…'}</p>
  if (!choices.length) return <p role="status">No other connected destination in this cluster.</p>
  return <>
    <label className="block">CPU comparison destination
      <select className="mt-1 block w-full min-w-0 rounded border border-vmm-border bg-vmm-bg p-2" value={target?.id ?? ''}
        onChange={event => setId(event.target.value)}>
        <option value="">Select a host…</option>
        {choices.map(h => <option value={h.id} key={h.id}>{h.hostname} · {h.id}</option>)}
      </select>
    </label>
    {target && <CpuProfile vm={vm} target={target} />}
  </>
}

export function CpuProfilePicker({ vm }: { vm: VmDetail }) {
  const [open, setOpen] = useState(false)
  return <div className="space-y-3 text-sm wrap-anywhere">
    <Button type="button" variant="outline" size="sm" data-vm-id={vm.id} aria-expanded={open} onClick={() => setOpen(!open)}>CPU profile diagnosis</Button>
    {open && <Picker vm={vm} />}
  </div>
}
