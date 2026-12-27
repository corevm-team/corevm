import { useId, useLayoutEffect, useRef, useState } from 'react'
import axios from 'axios'
import api from '../api/client'
import { assignmentRows, budgetCrossings, changeMemoryUnit, checkedPlan, GiB, maxAssignments, planBalance, planRequest, type PlanRow, type PlanResult } from '../api/vgpuBudget'
import Button from './Button'
import { StepHeading } from './Guide'

const empty = (key: number): PlanRow => ({ key, vm: '', time: '', memory: '', unit: 'GiB' })
const field = 'w-full min-w-0 rounded border border-vmm-border bg-vmm-bg p-2'
const inputs = ['vm', 'time', 'memory'] as const
const labels = { vm: 'VM ID', time: 'Time limit', memory: 'Video memory' }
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

interface PlanDevice {
  bdf: string
  model: string | null
  vram_bytes: number | null
}

const steps = ['Choose a GPU', 'Set VM limits', 'Review and check']
type Step = 0 | 1 | 2 | null

function deviceLabel(device: PlanDevice) {
  const capacity = Number.isSafeInteger(device.vram_bytes) && device.vram_bytes && device.vram_bytes > 0
    ? memoryLabel(device.vram_bytes) + ' reported VRAM' : 'VRAM unknown'
  return `${device.model || 'GPU'} · ${device.bdf} · ${capacity}`
}

export default function VgpuPlanner({ endpoint, devices, duplicate }: { endpoint: string, devices: PlanDevice[], duplicate?: string }) {
  const mixed = !!duplicate && devices.length > 0
  const de = navigator.language.startsWith('de')
  const [selected, setSelected] = useState(duplicate ? '' : devices[0]?.bdf)
  const [ambiguous, setAmbiguous] = useState<string[]>([])
  // A new inventory remounts this planner. Draft edits cannot resolve an address conflict.
  const options = devices.map(device => ambiguous.includes(device.bdf) ? { ...device, vram_bytes: null } : device)
  const [rows, setRows] = useState<PlanRow[]>([empty(0)])
  const [{ step, focusId }, navigate] = useState<{ step: Step, focusId?: string }>({ step: null })
  function setStep(step: Step, focusId?: string) {
    navigate({ step, focusId })
  }
  const controls = useRef<HTMLDivElement>(null)
  const gpu = options.find(device => device.bdf === selected)
  function direct() {
    setStep(null)
    controls.current?.querySelector('button')?.focus()
  }
  return <>
    <div ref={controls} className="flex flex-wrap items-center justify-between gap-2">
      <h4 className="font-semibold">CoreVM vGPU budget · Planning only</h4>
      {gpu && <Button type="button" variant="outline" size="sm" onClick={step === null ? () => setStep(0) : direct}>
        {step === null ? 'Guide me' : 'Direct entry'}
      </Button>}
    </div>
    {step !== null && gpu && <StepHeading steps={steps} index={step} focusId={focusId}>
      <p className="wrap-anywhere">{deviceLabel(gpu)}</p>
      {step === 0 && <p>Identify the GPU by its PCI address, especially when model names match.
        Switching GPUs keeps your entries and clears the previous result. Cancel returns to direct entry with your draft.</p>}
      {step === 1 && <p>Enter a unique ID for each VM. Time limits and memory budgets are independent.</p>}
      {step === 2 && <p>Check the plan for conflicts on this GPU. Go back to adjust the limits.
        A plan within both limits does not guarantee performance or available hardware.</p>}
    </StepHeading>}
    {mixed && <p role="alert" lang={de ? 'de' : 'en'} className="text-vmm-warning wrap-anywhere">
      {de ? `Mehrfach gemeldete PCI-Adressen sind ausgeschlossen (${duplicate}). Wählen Sie eine eindeutige GPU für die Planung. Prüfen Sie die doppelten Einträge auf dem Host.`
        : `Repeated PCI addresses are excluded (${duplicate}). Choose a uniquely identified GPU for planning. Check the duplicate entries on the host.`}
    </p>}
    {(step === null || step === 0) && (mixed || devices.length > 1) && <label className="block">GPU for budget planning
      <select className={field} value={selected} onChange={event => setSelected(event.target.value)}>
        {mixed && <option value="" disabled>{de ? 'GPU auswählen' : 'Choose a GPU'}</option>}
        {options.map(device => <option key={device.bdf} value={device.bdf}>{deviceLabel(device)}</option>)}
      </select>
    </label>}
    <BudgetForm key={gpu?.bdf} conflict={devices.length === 0 ? duplicate : ambiguous.includes(selected) ? selected : undefined}
      onConflict={address => setAmbiguous(previous => [...previous, address])} endpoint={endpoint} gpu={gpu} rows={rows} setRows={setRows}
      step={step} setStep={setStep} cancel={direct} />
  </>
}

// Switching devices preserves the proposed rows but unmounts the previous
// request, focus targets and verdict. Refreshing the host resets the draft.
function BudgetForm({ endpoint, gpu, conflict, onConflict, rows, setRows, step, setStep, cancel }: {
  endpoint: string, gpu?: PlanDevice, conflict?: string, onConflict: (address: string) => void, rows: PlanRow[], setRows: (rows: PlanRow[]) => void
  step: Step, setStep: (step: Step, focusId?: string) => void, cancel: () => void
}) {
  const id = useId()
  const bdf = gpu?.bdf ?? ''
  const capacity = gpu?.vram_bytes ?? null
  const knownMemory = Number.isSafeInteger(capacity) && (capacity ?? 0) > 0
  const nextKey = useRef(Math.max(...rows.map(row => row.key)) + 1)
  const focusKey = useRef<number | null>(null)
  const request = useRef<AbortController | null>(null)
  const [result, setResult] = useState<PlanResult | 'loading' | 'failed' | 'timeout' | 'unavailable'>()
  const form = useRef<HTMLFormElement>(null)
  const conflictHint = useRef<HTMLParagraphElement>(null)
  useLayoutEffect(() => {
    if (conflict && form.current?.contains(document.activeElement)) conflictHint.current?.focus()
  }, [conflict])
  const [review, setReview] = useState(0)
  useLayoutEffect(() => {
    if (review) form.current?.querySelector<HTMLInputElement>('input[aria-invalid="true"]')?.focus()
  }, [review])
  const parsed = assignmentRows(rows)
  const crossing = budgetCrossings(parsed, capacity)
  const body = planRequest(bdf, rows)
  const busy = result === 'loading'
  const atLimit = rows.length >= maxAssignments
  const editing = step === null || step === 1
  const showCheck = step === null || step === 2
  const balance = body && planBalance(body.assignments, capacity)
  const timeOver = balance && balance.time < 0
  const memoryOver = balance?.memory != null && balance.memory < 0
  const blockers = typeof result === 'object' ? result.blockers : []
  const otherBlockers = blockers.filter(code => code !== 'AmbiguousDevice')
  const reviewTime = timeOver || blockers.includes('TimeOverbooked')
  const reviewMemory = memoryOver || blockers.includes('VramOverbooked')
  function focusLimit(limit: 'time' | 'memory') {
    const input = id + '-' + limit + '-' + rows[0].key
    if (step === 2) setStep(1, input)
    else document.getElementById(input)?.focus()
  }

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
    if (!gpu || conflict || !showCheck || !body || busy || (request.current && !request.current.signal.aborted)) return
    const controller = new AbortController()
    request.current = controller
    setResult('loading')
    try {
      const { data } = await api.post<PlanResult>(endpoint + '/check', body, { signal: controller.signal, timeout: 15000 })
      if (controller.signal.aborted) return
      const checked = checkedPlan(data, body.assignments)
      if (checked.blockers.includes('AmbiguousDevice')) onConflict(bdf)
      setResult(checked)
    } catch (error) {
      if (controller.signal.aborted) return
      const failure = axios.isAxiosError(error) ? error : undefined
      if (failure?.code === 'ECONNABORTED' || failure?.code === 'ETIMEDOUT') setResult('timeout')
      else if (failure?.response?.status === 503) setResult('unavailable')
      else setResult('failed')
    } finally {
      if (request.current === controller) request.current = null
    }
  }

  return <form ref={form} aria-label="CoreVM vGPU budget" className="space-y-3 border-t border-vmm-border pt-4"
    onSubmit={event => { event.preventDefault(); void check() }}>
    {conflict && <p lang={navigator.language.startsWith('de') ? 'de' : 'en'} ref={conflictHint} tabIndex={-1} role="alert" className="text-vmm-warning wrap-anywhere">
      {navigator.language.startsWith('de')
        ? `Die PCI-Adresse ${conflict} ist mehrfach gemeldet. Die VRAM-Kapazität ist unklar. Zeit und Speicher bleiben getrennt bearbeitbar. Notieren Sie Ihre Werte vor „Refresh GPUs“, da dies den Entwurf löscht. Prüfen Sie danach, ob die Adresse genau einmal vorkommt.`
        : `The host reports PCI address ${conflict} more than once. VRAM capacity is unconfirmed. Edit time and memory independently. Note your entries before using “Refresh GPUs” because it clears the draft. Then check that the address appears only once.`}
    </p>}
    {gpu && (step === null || step === 0) && <p>Plan 1–32 VM IDs on this device without mdev or MIG profiles. This check cannot establish free capacity or reserve hardware.</p>}
    {editing && <dl className="grid gap-2 sm:grid-cols-2 text-vmm-text-dim">
      <div><dt className="font-medium text-vmm-text">GPU time</dt>
        <dd>Each percentage limits a VM’s share of scheduled time. All limits together must fit within 100%. Performance is not guaranteed.</dd></div>
      <div><dt className="font-medium text-vmm-text">Video memory</dt>
        <dd>Switching between GiB and MiB preserves each VM’s VRAM budget. The total must fit the reported device memory, regardless of time limits.</dd></div>
    </dl>}
    {gpu && !conflict && !knownMemory && <p role="status" className="text-vmm-warning">VRAM capacity unknown. Time limits can still be checked.
      Refreshing the GPU inventory clears your draft.</p>}
    {step === 2 && body && <section aria-label="Planned VM limits" className="space-y-2 wrap-anywhere">
      <h5 className="font-semibold">Proposed limits · {body.assignments.length} {rows.length === 1 ? 'VM' : 'VMs'}</h5>
      <ul className="divide-y divide-vmm-border">
        {body.assignments.map((entry, index) => <li key={rows[index].key} className="py-2">
          <strong>{entry.vm_id}</strong> · {entry.time_percent}% of scheduled GPU time · {rows[index].memory} {rows[index].unit} VRAM
        </li>)}
      </ul>
    </section>}
    {editing && rows.map((row, index) => {
      const number = index + 1
      const errors = { ...parsed[index].errors }
      const unitLocked = !!row.memory && !!errors.memory
      if (crossing.time === index) errors.time = 'This row takes the plan above 100%. Reduce this or an earlier time limit.'
      if (crossing.memory === index) errors.memory = 'This row exceeds the remaining VRAM. Reduce this or an earlier amount, or choose another GPU.'
      function fieldProps(name: typeof inputs[number]) {
        const input = id + '-' + name + '-' + row.key
        const invalid = !!errors[name] && (review > 0 || !!row[name])
        return { id: input, 'aria-invalid': invalid, 'aria-describedby': invalid ? input + '-error' : undefined }
      }
      return <fieldset key={row.key} className="min-w-0 rounded-lg border border-vmm-border p-3">
        <legend className="px-1">VM {number}</legend>
        <div className="grid gap-2 sm:grid-cols-2 xl:grid-cols-[2fr_1fr_1fr_auto_auto] items-end">
          <label className="min-w-0">VM ID
            <input {...fieldProps('vm')} aria-label={'VM ID ' + number} required value={row.vm} className={field}
              onChange={event => edit(index, { vm: event.target.value })} />
          </label>
          <label className="min-w-0">Time limit (%)
            <input {...fieldProps('time')} aria-label={'Time limit ' + number + ' (%)'} inputMode="numeric" required value={row.time} className={field}
              onChange={event => edit(index, { time: event.target.value })} />
          </label>
          <label className="min-w-0">Video memory
            <input {...fieldProps('memory')} aria-label={'Video memory ' + number} inputMode="decimal" required value={row.memory} className={field}
              onChange={event => edit(index, { memory: event.target.value })} />
          </label>
          <label>Unit
            <select aria-label={'Memory unit ' + number} value={row.unit} className={field} disabled={unitLocked}
              onChange={event => edit(index, changeMemoryUnit(row, event.target.value === 'MiB' ? 'MiB' : 'GiB'))}>
              <option>GiB</option><option>MiB</option>
            </select>
          </label>
          {rows.length > 1 && <Button type="button" size="sm" variant="ghost" aria-label={'Remove VM ' + number}
            onClick={() => change(rows.filter(r => r.key !== row.key), (rows[index + 1] ?? rows[index - 1]).key)}>Remove</Button>}
        </div>
        <div className="text-xs text-vmm-warning" aria-live="polite">
          {inputs.map(name => {
            const hint = fieldProps(name)['aria-describedby']
            return hint && <p key={name} id={hint} className="mt-1">{labels[name]} · {errors[name]}
              {name === 'memory' && unitLocked && ` Complete or clear the amount in ${row.unit} before switching units.`}
            </p>
          })}
        </div>
      </fieldset>
    })}
    {step !== 0 && balance && <div className="text-sm space-y-1" aria-live="polite">
      <p className="font-medium">Plan balance{bdf && ' · ' + bdf}</p>
      <p className={timeOver ? 'text-vmm-warning' : undefined}>{timeOver
        ? `Time limit exceeded by ${-balance.time} percentage points. Reduce the combined limits to 100%.`
        : `${balance.time}% of scheduled time left in this plan.`}</p>
      {balance.memory !== null && <p className={memoryOver ? 'text-vmm-warning' : undefined}>{memoryOver
        ? `Memory limit exceeded by ${memoryLabel(-balance.memory)}. Reduce VRAM or choose another GPU.`
        : `${memoryLabel(balance.memory)} of reported VRAM left in this plan.`}</p>}
    </div>}
    {editing && atLimit && <p id={id + '-limit'} role="status" className="text-sm text-vmm-warning">
      This plan has reached the limit of {maxAssignments} VMs. Remove a VM to add another.
    </p>}
    <div className="flex flex-wrap gap-2">
      {step !== null && <Button type="button" variant="ghost" size="sm" onClick={cancel}>Cancel guide</Button>}
      {step !== null && step > 0 && <Button type="button" variant="outline" size="sm" onClick={() => setStep(step === 2 ? 1 : 0)}>Back</Button>}
      {editing && <Button type="button" variant="outline" size="sm" disabled={atLimit}
        aria-describedby={atLimit ? id + '-limit' : undefined}
        onClick={() => { const row = empty(nextKey.current++); change([...rows, row], row.key) }}>Add VM to plan</Button>}
      {editing && (!body || crossing.time >= 0 || crossing.memory >= 0) && <Button type="button" variant="outline" size="sm" onClick={() => setReview(n => n + 1)}>Go to first error</Button>}
      {step === 0 && <Button type="button" size="sm" onClick={() => setStep(1)}>Next</Button>}
      {step === 1 && <Button type="button" size="sm" disabled={!body} onClick={() => setStep(2)}>Review plan</Button>}
      {showCheck && <Button size="sm" type="submit" disabled={!body || !gpu} aria-disabled={busy || !body || !gpu || !!conflict}>Check CoreVM budget</Button>}
    </div>
    {step !== 0 && (reviewTime || reviewMemory) && <div className="flex flex-wrap gap-2">
      {reviewTime && <Button type="button" size="sm" variant="outline" onClick={() => focusLimit('time')}>Review time limits</Button>}
      {reviewMemory && <Button type="button" size="sm" variant="outline" onClick={() => focusLimit('memory')}>Review VRAM limits</Button>}
    </div>}
    {showCheck && <div role="status" className="space-y-1">
      {busy && 'Checking the plan…'}
      {(result === 'failed' || result === 'timeout' || result === 'unavailable') && <p className="text-vmm-warning">
        Plan unconfirmed. Your entries are unchanged.{' '}
        {result === 'timeout' ? 'The check timed out after 15 seconds. Check the host connection.'
          : result === 'unavailable' ? 'The planner is temporarily unavailable (HTTP 503). Wait before retrying.'
          : 'Check host connectivity, access and planner support.'}{' '}
        {step === 2 && 'Use Back to edit the plan. '}Select “Check CoreVM budget” to try again.
      </p>}
      {result && typeof result === 'object' && <>
        {step === 2 && <p>Budget check for {bdf} · {rows.length} {rows.length === 1 ? 'VM' : 'VMs'}. No hardware was reserved.</p>}
        <p className="font-semibold">Plan total · {result.total_time_percent}% GPU time · {memoryLabel(result.total_vram_bytes)}</p>
        {otherBlockers.length ? <ul className="list-disc pl-5 text-vmm-warning">
          {[...new Set(otherBlockers)].map(code => <li key={code}>{Object.hasOwn(reasons, code) ? reasons[code] : 'Unrecognized planner blocker · ' + code}</li>)}
        </ul> : conflict ? null : memoryOver || timeOver ? <p>Plan and inventory disagree. Refresh GPUs before checking again.</p> : !knownMemory ? <p>Memory budget unconfirmed.</p> : <p>No budget conflict reported. Hardware availability remains unconfirmed.</p>}
      </>}
    </div>}
  </form>
}
