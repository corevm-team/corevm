import { useCallback, useState } from 'react'
import axios from 'axios'
import api from '../api/client'
import type { Task } from '../api/types'
import { Link, useSearchParams } from 'react-router-dom'
import { ListChecks } from 'lucide-react'
import { useClusterStore } from '../stores/clusterStore'
import InventoryTable, { StateLabel } from '../components/InventoryTable'
import useInventoryRefresh from '../hooks/useInventoryRefresh'

// SQLite datetime('now') returns UTC without a timezone suffix.
function localTime(value: string) {
  const utc = /^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}$/.test(value) ? value.replace(' ', 'T') + 'Z' : value
  const date = new Date(utc)
  return Number.isNaN(date.getTime()) ? value : date.toLocaleString()
}

function taskLabel(type: string) {
  if (type === 'vm.migrate') return 'Cold migration'
  if (type === 'vm.ha_restart') return 'HA restart'
  return type.replace(/[._]/g, ' ')
}

export default function TasksList() {
  const [params] = useSearchParams()
  const id = params.get('id') || ''
  return <TaskResults key={id} id={id} />
}

function TaskResults({ id }: { id: string }) {
  const [, setParams] = useSearchParams()
  const [task, setTask] = useState<Task | null>(null)
  const { tasks, fetchTasks } = useClusterStore()
  const load = useCallback(async () => {
    if (!id) return fetchTasks()
    try {
      const { data } = await api.get<Task>(`/api/tasks/${encodeURIComponent(id)}`)
      if (data.id !== id) throw new Error('Unexpected task response')
      setTask(data)
    } catch (error) {
      if (!axios.isAxiosError(error) || error.response?.status !== 404) throw error
      setTask(null)
    }
  }, [id, fetchTasks])
  const state = useInventoryRefresh(load, 5000)

  return (
    <div className="space-y-5">
      <h1 className="text-2xl">Tasks</h1>
      {!id && <p className="text-sm text-vmm-text-dim">Latest 50 tasks. Open a task to follow its progress or copy its link.</p>}
      {id && <button className="text-sm text-vmm-accent" onClick={() => setParams({})}>Show all recent tasks</button>}
      {task && <p className="text-sm text-vmm-text-dim wrap-anywhere">Task ID {task.id}</p>}
      {task?.status === 'needs_review' && <p role="alert" className="text-vmm-warning">Check the source and destination hosts before retrying this operation.</p>}
      {state === 'ready' ? <InventoryTable key={id} label="tasks" items={id ? (task ? [task] : []) : tasks}
        empty={id ? 'Task not found. Check the link or return to recent tasks.' : 'No recent tasks.'}
        status={t => t.status}
        search={t => [t.id, t.task_type, taskLabel(t.task_type), t.target_type, t.target_id, t.error].join(' ')}
        columns={[
          ['Task', t => <div><span className="flex items-center gap-2 capitalize"><ListChecks size={16} /><Link title={t.id} to={`/operations/tasks?id=${encodeURIComponent(t.id)}`}>{taskLabel(t.task_type)}</Link></span>
            {t.error && <div className="text-vmm-danger text-xs font-normal mt-1">{t.error}</div>}</div>],
          ['Status', t => <StateLabel value={t.status} />],
          ['Target', t => t.target_type === 'vm' && t.target_id
            ? <Link className="text-vmm-accent" to={`/vms/${encodeURIComponent(t.target_id)}`}>VM · {t.target_id}</Link>
            : <span>{t.target_type} · {t.target_id || '—'}</span>],
          ['Progress', t => t.status === 'running' ? <div>{t.progress_pct}%
            <progress className="block w-24 h-2 accent-vmm-accent" value={t.progress_pct} max={100} /></div> : '—'],
          ['Created', t => localTime(t.created_at)],
          ['Finished', t => t.completed_at ? localTime(t.completed_at) : '—'],
        ]} /> : <p role="status">{state === 'error' ? 'Cannot load tasks. Retrying…' : 'Loading tasks…'}</p>}
    </div>
  )
}
