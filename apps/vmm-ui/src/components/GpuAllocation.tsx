import axios from 'axios'
import { useCallback, useEffect, useId, useRef, useState } from 'react'
import api from '../api/client'
import { assignmentRows, GiB, maxAssignments, type Assignment } from '../api/vgpuBudget'
import Button from './Button'

type Policy = { mode: 'off' } | { mode: 'fixed', assignments: Assignment[] } | { mode: 'vdrs', vm_ids: string[] }
type Allocation = {
  bdf: string
  revision: number
  policy: Policy
  vms: { id: string, name: string }[]
  runtime: {
    state: 'inactive' | 'pending' | 'active'
    sessions: (Assignment & { used_bytes: number })[]
  }
}
type Draft = { mode: Policy['mode'], ids: string[], limits: Map<string, { time: string, memory: string }> }
type Issue = 'load' | 'conflict' | 'invalid' | 'unknown'

const modes = ['off', 'fixed', 'vdrs'] as const
const bytes = (n: number) => Number.isSafeInteger(n) && n >= 0
const validId = (id: string) => typeof id === 'string' && !!id.trim() && id.trim() === id
const validLimit = (a: Assignment) => validId(a.vm_id) && Number.isInteger(a.time_percent) &&
  a.time_percent > 0 && a.time_percent <= 100 && bytes(a.vram_bytes) && a.vram_bytes > 0

function draft(policy: Policy): Draft {
  const limits: Draft['limits'] = new Map()
  if (policy.mode === 'fixed') {
    for (const a of policy.assignments) {
      limits.set(a.vm_id, { time: String(a.time_percent), memory: String(a.vram_bytes / GiB) })
    }
  }
  return { mode: policy.mode, limits, ids: policy.mode === 'vdrs' ? policy.vm_ids : [...limits.keys()] }
}

function samePolicy(left: Policy, right: Policy) {
  if (left.mode !== right.mode) return false
  if (left.mode === 'vdrs' && right.mode === 'vdrs')
    return left.vm_ids.length === right.vm_ids.length && left.vm_ids.every(id => right.vm_ids.includes(id))
  if (left.mode === 'fixed' && right.mode === 'fixed')
    return left.assignments.length === right.assignments.length && left.assignments.every(a =>
      right.assignments.some(b => a.vm_id === b.vm_id && a.time_percent === b.time_percent && a.vram_bytes === b.vram_bytes))
  return left.mode === 'off'
}

function valid(data: Allocation, bdf: string) {
  if (data?.bdf !== bdf || !bytes(data.revision) || !Array.isArray(data.vms) ||
      !data.vms.every(vm => validId(vm?.id) && typeof vm.name === 'string' && vm.name.trim()) ||
      new Set(data.vms.map(vm => vm.id)).size !== data.vms.length) return false
  const { policy, runtime } = data
  if (!['inactive', 'pending', 'active'].includes(runtime?.state) || !Array.isArray(runtime.sessions) ||
      (runtime.state !== 'active' && runtime.sessions.length !== 0) ||
      new Set(runtime.sessions.map(s => s.vm_id)).size !== runtime.sessions.length ||
      !runtime.sessions.every(s => validId(s.vm_id) && bytes(s.time_percent) && s.time_percent <= 100 &&
        bytes(s.vram_bytes) && bytes(s.used_bytes))) return false
  if (!modes.includes(policy?.mode) || Object.keys(policy).length !== (policy.mode === 'off' ? 1 : 2)) return false
  if (policy.mode === 'off') return true
  if (policy.mode === 'fixed' && (!Array.isArray(policy.assignments) || !policy.assignments.every(validLimit))) return false
  const ids = policy.mode === 'fixed' ? policy.assignments.map(a => a.vm_id) : policy.vm_ids
  return Array.isArray(ids) && ids.length > 0 && ids.length <= maxAssignments &&
    new Set(ids).size === ids.length && ids.every(id => data.vms.some(vm => vm.id === id))
}

function proposal(edit: Draft, capacity: number | null): Policy | undefined {
  if (edit.mode === 'off') return { mode: 'off' }
  if (!edit.ids.length || edit.ids.length > maxAssignments) return
  if (!capacity || !bytes(capacity)) return
  if (edit.mode === 'vdrs') return { mode: 'vdrs', vm_ids: edit.ids }
  const rows = assignmentRows(edit.ids.map((vm, key) => ({
    key, vm, unit: 'GiB', time: edit.limits.get(vm)?.time ?? '', memory: edit.limits.get(vm)?.memory ?? '',
  })))
  if (rows.some(row => Object.values(row.errors).some(Boolean))) return
  const assignments = rows.map(row => row.assignment)
  const memory = assignments.reduce((sum, a) => sum + a.vram_bytes, 0)
  if (assignments.reduce((sum, a) => sum + a.time_percent, 0) > 100 ||
      !bytes(memory) || memory > capacity) return
  return { mode: 'fixed', assignments }
}

const field = 'w-full min-w-0 rounded border border-vmm-border bg-vmm-bg p-2'

export default function GpuAllocation({ endpoint, bdf, title, capacity }: {
  endpoint: string, bdf: string, title: string, capacity: number | null
}) {
  const url = endpoint + '/' + encodeURIComponent(bdf) + '/allocation'
  const de = navigator.language.startsWith('de')
  const t = (german: string, english: string) => de ? german : english
  const group = useId()
  const feedback = useRef<HTMLDivElement>(null)
  const saveButton = useRef<HTMLDivElement>(null)
  const returnFocus = useRef(false)
  const request = useRef<AbortController | null>(null)
  const [snapshot, setSnapshot] = useState<Allocation>()
  const [edit, setEdit] = useState<Draft>()
  const [busy, setBusy] = useState<'load' | 'save'>()
  const [issue, setIssue] = useState<Issue>()
  const [saved, setSaved] = useState(false)

  const exchange = useCallback(async (update?: { revision: number, policy: Policy }) => {
    if (request.current) return
    const controller = new AbortController()
    request.current = controller
    const options = { signal: controller.signal, timeout: 15000 }
    setBusy(update ? 'save' : 'load')
    setSaved(false)
    try {
      const { data } = update ? await api.put<Allocation>(url, update, options)
        : await api.get<Allocation>(url, options)
      if (controller.signal.aborted) return
      if (!valid(data, bdf) || (update && (data.revision <= update.revision || !samePolicy(update.policy, data.policy))))
        throw Error('Unconfirmed allocation')
      returnFocus.current = !!update && !!saveButton.current?.contains(document.activeElement)
      setSnapshot(data)
      setEdit(draft(data.policy))
      setIssue(undefined)
      setSaved(!!update)
    } catch (error) {
      if (controller.signal.aborted) return
      returnFocus.current = !!update && !!saveButton.current?.contains(document.activeElement)
      const status = axios.isAxiosError(error) ? error.response?.status : undefined
      setIssue(!update ? 'load' : status === 409 ? 'conflict' : status === 422 ? 'invalid' : 'unknown')
    } finally {
      if (request.current === controller) {
        request.current = null
        setBusy(undefined)
      }
    }
  }, [url, bdf])

  useEffect(() => {
    void exchange()
    return () => {
      request.current?.abort()
      request.current = null
    }
  }, [exchange])

  useEffect(() => {
    if (!busy && returnFocus.current) {
      returnFocus.current = false
      feedback.current?.focus()
    }
  }, [busy])

  const labels = { off: t('Aus', 'Off'), fixed: t('Fest', 'Fixed'), vdrs: 'vDRS' }
  const states = {
    inactive: t('Inaktiv', 'Inactive'),
    pending: t('Ausstehend · Laufzeitbestätigung fehlt', 'Pending · Awaiting runtime confirmation'),
    active: t('Aktiv', 'Active'),
  }
  const issues = {
    load: t('Zuteilung nicht abrufbar. Zugriff prüfen und neu laden.', 'Cannot read allocation. Check access and reload.'),
    conflict: t('Konflikt. Laden Sie neu und prüfen Sie, ob eine VM bereits einer anderen GPU zugeteilt ist.',
      'Allocation conflict. Reload and check whether a VM is already assigned to another GPU.'),
    invalid: t('Die Zuteilung wurde abgelehnt. Prüfen Sie die VM-Auswahl und die Grenzwerte.', 'Allocation rejected. Check the VM selection and limits.'),
    unknown: t('Speichern nicht bestätigt. Laden Sie den Stand zur Prüfung neu.', 'Save unconfirmed. Reload to verify the current allocation.'),
  }
  const locked = !!issue && issue !== 'invalid'
  const active = snapshot?.runtime.state === 'active'
  const policy = edit && proposal(edit, capacity)
  const dirty = snapshot && (!policy || !samePolicy(policy, snapshot.policy))
  const previous = snapshot ? draft(snapshot.policy).ids : []
  const removed = previous.filter(id => edit?.mode === 'off' || !edit?.ids.includes(id))
  const automatic = edit?.mode === 'vdrs' ? edit.ids.filter(id => {
    const limit = edit.limits.get(id)
    return limit?.time || limit?.memory || (snapshot?.policy.mode === 'fixed' && previous.includes(id))
  }) : []
  const preview = dirty && !locked && (removed.length > 0 || automatic.length > 0)
  function change(next: Draft) {
    setEdit(next)
    setIssue(undefined)
    setSaved(false)
  }
  function name(id: string) {
    const vm = snapshot?.vms.find(v => v.id === id)
    if (!vm) return id
    return snapshot?.vms.some(v => v.name === vm.name && v.id !== id) ? vm.name + ' · ' + id : vm.name
  }
  const memory = (n: number) => (n / GiB).toLocaleString(de ? 'de' : 'en', { maximumFractionDigits: 3 }) + ' GiB'

  return <section lang={de ? 'de' : 'en'} aria-label={t('vGPU-Zuteilung', 'vGPU allocation') + ' · ' + bdf}
    className="space-y-4 rounded-xl border border-vmm-border bg-vmm-surface p-[min(4vw,1rem)] wrap-anywhere">
    <div className="flex flex-wrap items-center justify-between gap-2">
      <h3 className="font-semibold min-w-0">{title}</h3>
      <Button type="button" size="sm" variant="ghost" aria-disabled={!!busy} onClick={() => void exchange()}>
        {dirty ? t('Entwurf verwerfen und neu laden', 'Discard draft and reload') : t('Neu laden', 'Reload')}
      </Button>
    </div>
    <div ref={feedback} tabIndex={-1} role="status" className="space-y-1">
      {issue && <p role="alert" className="text-vmm-warning">{issues[issue]}</p>}
      {busy && (busy === 'save' ? t('Speichere…', 'Saving…') : t('Lade Zuteilung…', 'Loading allocation…'))}
      {snapshot && !locked && <>
        <p className="text-sm">{t('Gespeichert', 'Saved')} · <strong>{labels[snapshot.policy.mode]}</strong></p>
        <p>{t('Laufzeit', 'Runtime')} · <strong>{states[snapshot.runtime.state]}</strong></p>
        {saved && <p className="sr-only">{t('Änderungen gespeichert.', 'Changes saved.')}</p>}
      </>}
    </div>
    {snapshot && !locked && active && <>
      <p>{t('Beenden Sie vor Änderungen die VMs dieses Pools und laden Sie den Stand neu.',
        'Before making changes, stop the VMs in this pool and reload.')}</p>
      {snapshot.runtime.sessions.map(s => <p key={s.vm_id} className="text-sm">
        {name(s.vm_id)} · {s.time_percent}% {snapshot.policy.mode === 'vdrs'
          ? t('gemessener Anteil im aktiven Zeitraum', 'measured share during active time')
          : t('GPU-Zeit', 'GPU time')}
        {' · '}{t('Puffer belegt', 'Buffer used')} {memory(s.used_bytes)} / {memory(s.vram_bytes)}
      </p>)}
    </>}
    {edit && edit.mode !== 'off' && <details>
      <summary className="cursor-pointer text-vmm-accent">{t('Wann gilt die Zuteilung?', 'When does this take effect?')}</summary>
      <p className="mt-1 text-vmm-text-dim">{t(
        'Beim nächsten VM-Start wird VirtIO-GPU mit CVG1 für diesen Start aktiviert. Der Gast muss CVG1 unterstützen. Die Rechenleistung ist nicht garantiert.',
        'The next VM start enables VirtIO-GPU with CVG1 for that run. The guest needs CVG1 support. Compute performance is not guaranteed.')}</p>
    </details>}
    {snapshot && edit && <>
      <fieldset disabled={!!busy || locked || active} className="min-w-0 space-y-3">
        <legend className="sr-only">{t('Modus wählen', 'Choose mode')}</legend>
        <div className="grid grid-cols-[repeat(auto-fit,minmax(min(100%,4.5rem),1fr))] gap-1 rounded-xl bg-vmm-bg p-1">
          {modes.map(mode => <label key={mode} className={'relative flex items-center justify-center rounded-lg border px-1 py-2 cursor-pointer focus-within:ring-2 focus-within:ring-vmm-accent ' +
            (edit.mode === mode ? 'border-vmm-border bg-vmm-surface font-semibold shadow-sm' : 'border-transparent text-vmm-text-dim')}>
            <input type="radio" className="absolute inset-0 w-full h-full opacity-0 cursor-pointer" id={group + '-' + mode} name={group} checked={edit.mode === mode} onChange={() => change({ ...edit, mode })} />
            {labels[mode]}
          </label>)}
        </div>
        <p className="text-vmm-text-dim">{edit.mode === 'off'
          ? snapshot.policy.mode === 'off' ? t('Wählen Sie vDRS für die automatische Verteilung.', 'Choose vDRS for automatic sharing.')
            : t('Die Freigabe endet nach Übernahme der Änderung.', 'Sharing stops when the change takes effect.')
          : edit.mode === 'vdrs'
            ? t('vDRS verteilt GPU-Zeit und VRAM automatisch auf die ausgewählten VMs.',
              'vDRS automatically shares GPU time and VRAM among the selected VMs.')
            : t('Legen Sie GPU-Zeit und VRAM je VM getrennt fest.',
              'Set GPU time and VRAM separately for each VM.')}</p>
        {automatic.length > 0 && <p className="text-vmm-text-dim">{t(
          'Bis zum Speichern bleiben Ihre Eingaben unter „Fest“ erhalten.',
          'Until you save, your entries are kept under Fixed.')}</p>}
        {edit.mode !== 'off' && <>
          <p>{t('VMs ausgewählt', 'VMs selected')} · {edit.ids.length} / {maxAssignments}</p>
          {snapshot.vms.length === 0 && <p>{t('Keine berechtigten VMs gemeldet.', 'No eligible VMs reported.')}</p>}
          {snapshot.vms.map(vm => {
            const selected = edit.ids.includes(vm.id)
            const limit = edit.limits.get(vm.id) ?? { time: '', memory: '' }
            const update = (patch: Partial<typeof limit>) => change({ ...edit,
              limits: new Map(edit.limits).set(vm.id, { ...limit, ...patch }) })
            return <div key={vm.id} className="space-y-2">
              <label className="flex items-start gap-2 cursor-pointer">
                <input type="checkbox" checked={selected} disabled={!selected && edit.ids.length >= maxAssignments}
                  onChange={() => change({ ...edit, ids: selected ? edit.ids.filter(id => id !== vm.id) : [...edit.ids, vm.id] })} />
                <span className="min-w-0 wrap-anywhere">{name(vm.id)}</span>
              </label>
              {selected && edit.mode === 'fixed' && <div className="grid gap-2 sm:grid-cols-2">
                <label>{t('GPU-Zeit (%)', 'GPU time (%)')}
                  <input aria-label={name(vm.id) + ' · ' + t('GPU-Zeit (%)', 'GPU time (%)')} className={field}
                    inputMode="numeric" value={limit.time} onChange={e => update({ time: e.target.value })} />
                </label>
                <label>VRAM (GiB)
                  <input aria-label={name(vm.id) + ' · VRAM (GiB)'} className={field}
                    inputMode="decimal" value={limit.memory} onChange={e => update({ memory: e.target.value })} />
                </label>
              </div>}
            </div>
          })}
          {!policy && <p className="text-vmm-warning">{!capacity || !bytes(capacity)
            ? t('VRAM-Kapazität unbekannt. Prüfen Sie das GPU-Inventar.', 'VRAM capacity unknown. Check the GPU inventory.')
            : edit.ids.length === 0 ? t('Wählen Sie mindestens eine VM.', 'Choose at least one VM.')
            : t('Je VM 1–100 % und VRAM ab 32.800 Byte. Zusammen höchstens 100 % und die gemeldete VRAM-Kapazität.',
              'Use 1–100% and at least 32,800 bytes of VRAM per VM. Stay within 100% total and reported VRAM.')}</p>}
        </>}
      </fieldset>
      {preview && <div id={group + '-changes'} aria-live="polite" className="space-y-2 text-xs border-l-2 border-vmm-warning pl-2">
        <p className="font-semibold">{t('Nach dem Speichern', 'After saving')}</p>
        {removed.length > 0 && <div>
          <p className="font-medium">{t('Ohne Zuteilung', 'No allocation')}</p>
          <ul>{removed.map(id => <li key={id}>{name(id)}</li>)}</ul>
        </div>}
        {automatic.length > 0 && <div>
          <p className="font-medium">{t('vDRS statt fester Budgets',
            'vDRS replaces fixed budgets')}</p>
          <ul>{automatic.map(id => <li key={id}>{name(id)}</li>)}</ul>
        </div>}
      </div>}
      <div ref={saveButton} className="flex flex-wrap gap-2" onFocus={event => {
        if (preview && event.target === event.currentTarget.firstElementChild) {
          event.target.scrollIntoView({ block: 'end', inline: 'nearest' })
        }
      }}>
        <Button className="px-2! scroll-mb-2" type="button" aria-describedby={preview ? group + '-changes' : undefined} disabled={active || !policy || !dirty || !!issue} aria-disabled={active || !!busy || !policy || !dirty || !!issue}
          onClick={() => {
            if (policy && dirty && !active && !busy && !issue) void exchange({ revision: snapshot.revision, policy })
          }}>{t('Zuteilung speichern', 'Save allocation')}</Button>
        {dirty && !locked && <Button className="px-2!" type="button" variant="ghost" disabled={!!busy} onClick={() => {
          change(draft(snapshot.policy))
          document.getElementById(group + '-' + snapshot.policy.mode)?.focus()
        }}>{t('Abbrechen', 'Cancel')}</Button>}
      </div>
    </>}
  </section>
}
