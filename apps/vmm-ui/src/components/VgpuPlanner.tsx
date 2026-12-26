import { useId, useLayoutEffect, useRef, useState } from 'react'
import api from '../api/client'
import { assignmentRows, checkedPlan, GiB, maxAssignments, planRequest, type PlanRow, type PlanResult } from '../api/vgpuBudget'
import Button from './Button'

const empty = (key: number): PlanRow => ({ key, vm: '', time: '', memory: '', unit: 'GiB' })
const field = 'w-full min-w-0 rounded border border-vmm-border bg-vmm-bg p-2'
const reasons: Record<string, string> = {
  DeviceNotFound: 'The GPU is no longer listed. Refresh GPUs and check the PCI address.',
  InvalidVm: 'Check the VM IDs in the plan.',
  DuplicateVm: 'Use each VM ID only once.',
  InvalidTimePercent: 'Each time limit must be a whole percentage from 1 to 100.',
  InvalidVram: 'Check the memory amount and unit for each VM.',
  VramUnknown: 'The host could not determine total VRAM. Memory capacity cannot be checked.',
  TimeOverbooked: 'GPU time exceeds 100%. Reduce the combined time limits.',
  VramOverbooked: 'Planned memory exceeds the reported VRAM. Reduce one or more requests.',
  InvalidAssignmentCount: 'Plan between 1 and 32 VMs per GPU.',
}

function memoryLabel(bytes: number) {
  if (bytes % (1024 ** 2)) return bytes.toLocaleString() + ' bytes'
  return bytes % GiB ? bytes / (1024 ** 2) + ' MiB' : bytes / GiB + ' GiB'
}

export default function VgpuPlanner({ endpoint, bdf, knownMemory }: { endpoint: string, bdf: string, knownMemory: boolean }) {
  const id = useId()
  const nextKey = useRef(1)
  const focusKey = useRef<number | null>(null)
  const request = useRef<AbortController | null>(null)
  const [rows, setRows] = useState<PlanRow[]>([empty(0)])
  const [result, setResult] = useState<PlanResult | 'loading' | 'failed'>()
  const parsed = assignmentRows(rows)
  const body = planRequest(bdf, rows)
  const busy = result === 'loading'

  useLayoutEffect(() => () => request.current?.abort(), [])
  useLayoutEffect(() => {
    if (focusKey.current === null) return
    document.getElementById(id + '-vm-' + focusKey.current)?.focus()
    focusKey.current = null
  }, [rows, id])

  function change(updated: PlanRow[], focus?: number) {
    request.current?.abort()
    setResult(undefined)
    focusKey.current = focus ?? null
    setRows(updated)
  }
  function edit(index: number, patch: Partial<PlanRow>) {
    change(rows.map((row, i) => i === index ? { ...row, ...patch } : row))
  }
  async function check() {
    if (!body || busy) return
    const controller = new AbortController()
    request.current = controller
    setResult('loading')
    try {
      const { data } = await api.post<PlanResult>(endpoint + '/check', body, { signal: controller.signal, timeout: 15000 })
      if (!controller.signal.aborted) setResult(checkedPlan(data, body.assignments))
    } catch {
      if (!controller.signal.aborted) setResult('failed')
    }
  }

  return <form aria-label="CoreVM vGPU budget" className="space-y-3 border-t border-vmm-border pt-4"
    onSubmit={event => { event.preventDefault(); void check() }}>
    <h4 className="font-semibold">CoreVM vGPU budget · Planning only</h4>
    <p>Plan 1–32 VM IDs on this device without mdev or MIG profiles. This check cannot establish free capacity or reserve hardware.</p>
    <dl className="grid gap-2 sm:grid-cols-2 text-vmm-text-dim">
      <div><dt className="font-medium text-vmm-text">GPU time</dt>
        <dd>Each percentage limits a VM’s share of scheduled time. All limits together must fit within 100%. Performance is not guaranteed.</dd></div>
      <div><dt className="font-medium text-vmm-text">Video memory</dt>
        <dd>Set a separate VRAM limit per VM in GiB or MiB. The total must fit the reported device memory, regardless of time limits.</dd></div>
    </dl>
    {!knownMemory && <p role="status" className="text-vmm-warning">VRAM capacity unknown. Refresh GPUs after checking the host inventory.
      Time limits can still be checked.</p>}
    {rows.map((row, index) => {
      const number = index + 1
      const error = parsed[index].error
      const hint = id + '-hint-' + row.key
      return <fieldset key={row.key} className="min-w-0 rounded-lg border border-vmm-border p-3" aria-describedby={hint}>
        <legend className="px-1">VM {number}</legend>
        <div className="grid gap-2 sm:grid-cols-2 xl:grid-cols-[2fr_1fr_1fr_auto_auto] items-end">
          <label className="min-w-0">VM ID
            <input id={id + '-vm-' + row.key} aria-label={'VM ID ' + number} required value={row.vm} className={field}
              onChange={event => edit(index, { vm: event.target.value })} />
          </label>
          <label className="min-w-0">Time limit (%)
            <input aria-label={'Time limit ' + number + ' (%)'} inputMode="numeric" required value={row.time} className={field}
              onChange={event => edit(index, { time: event.target.value })} />
          </label>
          <label className="min-w-0">Video memory
            <input aria-label={'Video memory ' + number} inputMode="decimal" required value={row.memory} className={field}
              onChange={event => edit(index, { memory: event.target.value })} />
          </label>
          <label>Unit
            <select aria-label={'Memory unit ' + number} value={row.unit} className={field}
              onChange={event => edit(index, { unit: event.target.value === 'MiB' ? 'MiB' : 'GiB' })}>
              <option>GiB</option><option>MiB</option>
            </select>
          </label>
          {rows.length > 1 && <Button type="button" size="sm" variant="ghost" aria-label={'Remove VM ' + number}
            onClick={() => change(rows.filter(r => r.key !== row.key), (rows[index + 1] ?? rows[index - 1]).key)}>Remove</Button>}
        </div>
        <p id={hint} className="text-xs text-vmm-warning mt-1" aria-live="polite">{(row.vm || row.time || row.memory) && error}</p>
      </fieldset>
    })}
    <div className="flex flex-wrap gap-2">
      <Button type="button" variant="outline" size="sm" disabled={rows.length >= maxAssignments}
        onClick={() => { const row = empty(nextKey.current++); change([...rows, row], row.key) }}>Add VM to plan</Button>
      <Button size="sm" type="submit" disabled={!body || busy}>Check CoreVM budget</Button>
    </div>
    <div role="status" className="space-y-1">
      {busy && 'Checking the plan…'}
      {result === 'failed' && <p className="text-vmm-warning">Plan unconfirmed. Check host connectivity, access and planner support.</p>}
      {result && typeof result === 'object' && <>
        <p className="font-semibold">Plan total · {result.total_time_percent}% GPU time · {memoryLabel(result.total_vram_bytes)}</p>
        {result.blockers.length ? <ul className="list-disc pl-5 text-vmm-warning">
          {[...new Set(result.blockers)].map(code => <li key={code}>{Object.hasOwn(reasons, code) ? reasons[code] : 'Unrecognized planner blocker · ' + code}</li>)}
        </ul> : !knownMemory ? <p>Memory budget unconfirmed.</p> : <p>No budget conflict reported. Hardware availability remains unconfirmed.</p>}
      </>}
    </div>
  </form>
}
