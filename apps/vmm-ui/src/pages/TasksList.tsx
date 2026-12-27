import CloseNotice from '../components/CloseNotice'
import { useVmStore } from '../stores/vmStore'
import CurrentHaTarget from '../components/CurrentHaTarget'
import CopyLink from '../components/CopyLink'
import { taskSelection } from '../api/haEvidence'
import HaEvidence from '../components/HaEvidence'
import MigrationDiagnostics from '../components/MigrationDiagnostics'
import useAccess from '../hooks/useAccess'
import { useCallback, useEffect, useRef, useState } from 'react'
import axios from 'axios'
import api from '../api/client'
import { inventory } from '../api/inventory'
import type { Task } from '../api/types'
import { Link, useLocation, useSearchParams } from 'react-router-dom'
import { ListChecks } from 'lucide-react'
import { useClusterStore } from '../stores/clusterStore'
import InventoryTable, { StateLabel } from '../components/InventoryTable'
import useInventoryRefresh from '../hooks/useInventoryRefresh'

// SQLite datetime('now') returns UTC without a timezone suffix.
function localTime(value: string) {
  if (!value) return '—'
  const utc = /^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}$/.test(value) ? value.replace(' ', 'T') + 'Z' : value
  const date = new Date(utc)
  return Number.isNaN(date.getTime()) ? '—' : date.toLocaleString()
}

function taskLabel(type: string) {
  if (type === 'vm.migrate') return 'Cold migration'
  if (type === 'vm.ha_restart') return 'HA restart'
  if (type === 'vm.ha_restore') return 'HA restore'
  return type.replace(/[._]/g, ' ')
}

function TaskHaLink({ vm, review }: { vm: string, review: boolean }) {
  const de = navigator.language.startsWith('de')
  const label = review
    ? (de ? 'HA-Aktivierung prüfen' : 'Review HA activation')
    : (de ? 'HA prüfen' : 'Review HA')
  return <Link lang={de ? 'de' : 'en'} to={`/vms/${encodeURIComponent(vm)}?tab=ha`}
    className={`block wrap-anywhere ${review ? 'text-vmm-warning' : 'text-vmm-accent'}`}>
    {label} · VM {vm}
  </Link>
}

export default function TasksList() {
  const [params] = useSearchParams()
  const id = params.get('id') || ''
  const vm = id ? '' : params.get('vm') || ''
  // Keep the list origin out of copied links. A task URL alone has no VM filter.
  const { state } = useLocation()
  const context: { vm?: unknown, task?: unknown, migrationCreatedAt?: unknown } | undefined = state?.vmTasks
  const origin = id && context?.task === id && typeof context.vm === 'string' ? context.vm : ''
  // Reloading the same URL can retain history state from a previous operator.
  // Never reuse a migration diagnosis as the return context for a viewer.
  const { operator } = useAccess()
  const canRestore = context?.migrationCreatedAt === undefined || operator
  const restore = canRestore && vm && context?.vm === vm && typeof context.task === 'string' ? context.task : ''
  const migrationTime = restore && typeof context?.migrationCreatedAt === 'string' ? context.migrationCreatedAt : undefined
  const expected = id && state?.haTask?.task === id && typeof state.haTask.vm === 'string' ? state.haTask.vm : origin
  return <TaskResults key={JSON.stringify([id, vm, origin, restore, expected, migrationTime])} migrationTime={migrationTime} expected={expected} id={id} vm={vm} origin={origin} restore={restore} />
}

function TaskResults({ id, vm, origin, restore, expected, migrationTime }: { migrationTime?: string, expected: string, id: string, vm: string, origin: string, restore: string }) {
  const [, setParams] = useSearchParams()
  const heading = useRef<HTMLHeadingElement>(null)
  const explanation = useRef<HTMLParagraphElement>(null)
  const entryFocus = useRef<Element | null>(null)
  useEffect(() => {
    if (id || vm) heading.current?.focus()
    else entryFocus.current = document.activeElement
  }, [id, vm])
  const previousRow = useRef<HTMLAnchorElement>(null)
  const restored = useRef(false)
  const [mismatch, setMismatch] = useState(false)
  const [denied, setDenied] = useState(false)
  const [task, setTask] = useState<Task | null>(null)
  const { operator, admin } = useAccess()
  const haHolds = useVmStore(state => state.haHolds)
  // Keep each list response scoped to this route and its access decision.
  const [tasks, setTasks] = useState<Task[]>([])
  const backendMode = useClusterStore(state => state.backendMode)
  const load = useCallback(async () => {
    try {
      if (!id) {
        const { data } = await api.get<Task[]>('/api/tasks')
        setTasks(inventory(data, 'task_type', 'status'))
        setDenied(false)
        return
      }
      const { data } = await api.get<Task>(`/api/tasks/${encodeURIComponent(id)}`)
      if (data?.id !== id || (expected && (data.target_type !== 'vm' || data.target_id !== expected))) {
        setTask(null)
        setDenied(false)
        setMismatch(true)
        return
      }
      setMismatch(false)
      setTask(inventory([data], 'status', 'task_type')[0])
      setDenied(false)
    } catch (error) {
      setTask(null)
      setMismatch(false)
      const code = axios.isAxiosError(error) ? error.response?.status : null
      if (code === 403) {
        setTasks([])
        setDenied(true)
      } else if (id && code === 404) setDenied(false)
      if (!id || code !== 404) throw error
    }
  }, [id, expected])
  const state = useInventoryRefresh(load, 5000)
  useEffect(() => {
    if (state === 'loading') return
    // Only the first response may move focus from the navigation control.
    // On revocation, recover focus if the selected task link disappeared.
    const atEntry = document.activeElement === entryFocus.current
    entryFocus.current = null
    if (!denied || (!atEntry && document.activeElement !== document.body)) return
    if (id || vm) heading.current?.focus()
    else explanation.current?.focus()
  }, [denied, id, vm, state])
  useEffect(() => {
    if (!restore || restored.current || state === 'loading') return
    restored.current = true
    // A late list response must not steal focus after the user has moved on.
    if (state === 'ready' && document.activeElement === heading.current) previousRow.current?.focus()
  }, [restore, state])
  const recent = vm ? tasks.filter(t => t.target_type === 'vm' && t.target_id === vm) : tasks
  // Status and progress can change. Restore only a unique, unchanged migration identity.
  const matches = restore ? tasks.filter(t => t.id === restore) : []
  const candidate = matches.length === 1 ? matches[0] : undefined
  const original = candidate && recent.includes(candidate) && (migrationTime === undefined ||
    (migrationTime && candidate.task_type === 'vm.migrate' && candidate.created_at === migrationTime)) ? candidate : undefined
  const de = navigator.language.startsWith('de')
  const vmLink = vm && operator && !['.', '..'].includes(vm) && !vm.includes('/') &&
    <Link className="text-sm text-vmm-accent wrap-anywhere" to={'/vms/' + encodeURIComponent(vm) + '?tab=ha'}>VM HA · {vm}</Link>
  const title = <h1 ref={heading} tabIndex={-1} className="text-2xl" aria-describedby={denied ? 'task-denied' : vm ? 'vm-task-scope' : undefined}>Tasks</h1>
  const returnLink = origin && <Link lang={denied && de ? 'de' : 'en'} className="block text-sm text-vmm-accent wrap-anywhere"
    to={'/operations/tasks?vm=' + encodeURIComponent(origin)} state={{ vmTasks: { vm: origin, task: id } }}>
    {denied && de ? 'Zurück zu den Aufgaben für VM' : 'Back to tasks for VM'} · {origin}
  </Link>
  if (denied) return <div className="space-y-3">
    {title}
    <p ref={explanation} tabIndex={-1} id="task-denied" role="alert" lang={de ? 'de' : 'en'}>
      {id
        ? (de ? 'Sie dürfen diese Aufgabe nicht ansehen.' : 'You do not have permission to view this task.')
        : (de ? 'Sie dürfen die Aufgabenliste nicht ansehen.' : 'You do not have permission to view tasks.')}
    </p>
    {returnLink || <Link lang={de ? 'de' : 'en'} className="inline-block text-vmm-accent underline" to={id ? '/operations/tasks' : '/'}>
      {id
        ? (de ? 'Zurück zu den letzten Aufgaben' : 'Return to recent tasks')
        : (de ? 'Zurück zur Übersicht' : 'Return to overview')}
    </Link>}
  </div>
  const history = taskSelection(task?.details_json)
  const isRecovery = task?.task_type === 'vm.ha_restart' || task?.task_type === 'vm.ha_restore'
  const liveCheck = state === 'ready' && isRecovery && operator && backendMode === 'cluster' && admin &&
    task.target_type === 'vm' && !!task.target_id

  return (
    <div className="space-y-5">
      {title}
      {returnLink}
      {vm && <div className="space-y-2 text-sm wrap-anywhere">
        <p id="vm-task-scope" lang={de ? 'de' : 'en'}>{de
          ? `Aufgaben für VM ${vm} aus den letzten 50 Clusteraufgaben. Dieser Verlauf bestätigt weder das aktuelle Quorum noch die Freigabe zur Wiederherstellung.`
          : `Tasks for VM ${vm} among the latest 50 cluster tasks. Task history cannot confirm current quorum or authorize recovery.`}</p>
        {migrationTime !== undefined && state === 'ready' && !original && <p role="status" lang={de ? 'de' : 'en'} className="text-vmm-warning">
          {de
            ? `Die ursprüngliche Migration lässt sich unter den letzten 50 Aufgaben nicht eindeutig zuordnen. Angezeigt werden die letzten Aufgaben für VM ${vm}.`
            : `The original migration cannot be identified among the latest 50 tasks. Showing recent tasks for VM ${vm}.`}
        </p>}
        {vmLink}
      </div>}
      {!id && !vm && <p className="text-sm text-vmm-text-dim">Latest 50 tasks. Open a task to follow its progress or copy its link.</p>}
      {(id || vm) && <button className="text-sm text-vmm-accent" onClick={() => setParams({})}>Show all recent tasks</button>}
      {task && <div className="flex flex-wrap items-center gap-3">
        <p className="text-sm text-vmm-text-dim wrap-anywhere">Task ID {task.id}</p>
        <CopyLink label="task" path={'/operations/tasks?id=' + encodeURIComponent(task.id)} />
      </div>}
      {state === 'ready' && task?.task_type === 'vm.migrate' && task.target_type === 'vm' && task.target_id && operator && backendMode === 'cluster'
        ? <MigrationDiagnostics taskStatus={task.status} vm={task.target_id} task={id} />
        : task?.task_type === 'vm.migrate' && ['failed', 'needs_review'].includes(task.status) &&
          <p role="alert" lang={de ? 'de' : 'en'} className="text-sm text-vmm-warning wrap-anywhere">
            {de
              ? 'Die Aufgabe zeigt nicht, wo die VM läuft. Ein weiterer Start könnte Daten gefährden. Keine Kopie starten und die Migration nicht wiederholen. Bitten Sie einen Operator, anhand der VM-ID zu prüfen, ob die VM auf dem Quell- oder Zielhost läuft und wer die exklusiven CoreSAN-Schreibrechte hat.'
              : 'This task cannot show where the VM is running. Another start could put data at risk. Do not start either copy or retry migration. Ask an operator to use the VM ID to check both hosts for a running copy and verify exclusive CoreSAN write access.'}
          </p>}
      {state === 'ready' && isRecovery && operator && backendMode === 'cluster' && <section className="space-y-2 text-sm wrap-anywhere">
        <h2 className="font-semibold">HA checks at destination selection</h2>
        <p>Recorded destination · {history?.target || 'Host unknown'}</p>
        <p>Historical task evidence only. Verify the current policy and disk ownership separately.</p>
        <HaEvidence gaps={history?.gaps} />
        {liveCheck
          ? <CurrentHaTarget task={task} filtered={!!origin} />
          : <p>Ask an administrator to verify the current destination.</p>}
      </section>}
      {isRecovery && !liveCheck && task.status === 'needs_review' && <p role="alert" className="text-vmm-warning">Activation is uncertain. Check both hosts and exclusive disk ownership. Do not start either copy or retry recovery.</p>}
      {!isRecovery && task?.task_type !== 'vm.migrate' && task?.status === 'needs_review' && <p role="alert" className="text-vmm-warning">Check the source and destination hosts before retrying this operation.</p>}
      {mismatch ? <p role="alert">The response does not match the requested task or its original VM. Check the task list.</p>
        : state === 'ready' ? <InventoryTable key={id} label="tasks" items={id ? (task ? [task] : []) : recent}
        empty={id ? 'Task not found. Check the link or return to recent tasks.' : vm ? 'No matching VM task among the latest 50 cluster tasks.' : 'No recent tasks.'}
        status={t => t.status}
        search={t => [t.id, t.task_type, taskLabel(t.task_type), t.target_type, t.target_id, t.error].join(' ')}
        columns={[
          ['Task', t => <div><span className="flex items-center gap-2 capitalize"><ListChecks size={16} /><Link
            ref={t === original ? previousRow : undefined} title={t.id} to={`/operations/tasks?id=${encodeURIComponent(t.id)}`}
            state={vm || origin ? { vmTasks: { vm: vm || origin, task: t.id } } : undefined}>{taskLabel(t.task_type)}</Link></span>
            {t.error && <div className="text-vmm-danger text-xs font-normal mt-1">{t.error}</div>}</div>],
          ['Status', t => <StateLabel value={t.status} />],
          ['Target', t => t.target_type === 'vm' && t.target_id
            ? <div className="space-y-1">
              <Link className="text-vmm-accent" to={`/vms/${encodeURIComponent(t.target_id)}`}>VM · {t.target_id}</Link>
              {!id && operator && backendMode === 'cluster' && haHolds.get(t.target_id)?.review &&
                <TaskHaLink vm={t.target_id} review />}
              {!id && operator && backendMode === 'cluster' && !haHolds.get(t.target_id)?.review &&
                ['vm.ha_restart', 'vm.ha_restore'].includes(t.task_type) &&
                <TaskHaLink vm={t.target_id} review={false} />}
              {operator && backendMode === 'cluster' && t.task_type === 'vm.migrate' &&
                (t.status === 'completed' && haHolds.get(t.target_id)?.close
                  ? <CloseNotice vm={t.target_id} task taskOrigin={vm || origin ? { vm: vm || origin, task: t.id, createdAt: t.created_at } : undefined}
                      focusId={id ? 'migration-diagnosis' : undefined} />
                  : !id && <Link className="block text-vmm-accent" state={vm ? { migrationOrigin: { vm, task: t.id, createdAt: t.created_at } } : undefined}
                      to={`/vms/${encodeURIComponent(t.target_id)}?tab=migration`}>Migration diagnosis</Link>)}
            </div>
            : <span>{t.target_type} · {t.target_id || '—'}</span>],
          ['Progress', t => t.status === 'running' && Number.isFinite(t.progress_pct) && t.progress_pct >= 0 && t.progress_pct <= 100 ? <div>{t.progress_pct}%
            <progress className="block w-24 h-2 accent-vmm-accent" value={t.progress_pct} max={100} /></div> : '—'],
          ['Created', t => localTime(t.created_at)],
          ['Finished', t => t.completed_at ? localTime(t.completed_at) : '—'],
        ]} /> : <p role="status">{state === 'error' ? 'Cannot load tasks. Retrying…' : 'Loading tasks…'}</p>}
    </div>
  )
}
