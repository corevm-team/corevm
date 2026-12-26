import MirrorStatus from './MirrorStatus'
import { useEffect, useState } from 'react'
import api from '../api/client'
import { evidence, type Gap, type MirrorReport } from '../api/haEvidence'
import { currentTarget, unavailableCode } from '../api/haPlacement'
import type { Task } from '../api/types'
import { useClusterStore } from '../stores/clusterStore'

interface Result {
  task: Task
  revision: number
  gaps: Gap[]
  report?: MirrorReport
  unavailable?: boolean
  review?: boolean
  failed?: boolean
}

// The task poll provides a fresh object. Do not retain the last candidate
// while the current policy is loading, even when the task ID is unchanged.
// Report a timeout before the next five-second task poll replaces this request.
export default function CurrentHaTarget({ task }: { task: Task }) {
  const hosts = useClusterStore(state => state.hosts)
  const revision = useClusterStore(state => state.placementRevision)
  const [result, setResult] = useState<Result>()
  useEffect(() => {
    const controller = new AbortController()
    const current = () => !controller.signal.aborted && useClusterStore.getState().placementRevision === revision
    const id = task.target_id
    api.get('/api/vms/' + encodeURIComponent(id) + '/ha', { signal: controller.signal, timeout: 4500 })
      .then(({ data }) => {
        if (!current()) return
        const gaps = data?.missing_evidence
        const ram = data?.ram_mirror?.missing_evidence
        if (data?.vm_id !== id || !evidence(gaps) || (ram !== undefined && !evidence(ram))) throw Error('Invalid HA status')
        const all = [...gaps, ...(ram ?? [])]
        setResult({ task, revision, gaps: all, report: data,
          review: data.recovery_needs_review === true, unavailable: all.some(g => g.code === unavailableCode) })
      }).catch(() => {
        if (current()) setResult({ task, revision, gaps: [], failed: true })
      })
    return () => controller.abort()
  }, [task, revision])
  const active = result?.task === task && result.revision === revision ? result : undefined
  const target = active && currentTarget(hosts, active.gaps)
  const host = target && hosts.find(h => h.id === target)
  return <section aria-label="Current HA check" className="space-y-1">
    <h3 className="font-semibold">Current HA check</h3>
    <p role="status">Current destination · {!active ? 'Checking…' : !host ? 'Host unknown'
      : host.hostname + ' (' + host.id + ')'}</p>
    {active?.report && <MirrorStatus report={active.report} />}
    {active?.failed && <p>Cannot verify current HA evidence. Check access and refresh the task.</p>}
    {active?.unavailable && <p>The selected destination is unavailable. Check maintenance, host connectivity and CoreSAN.</p>}
    {active?.review && task.status !== 'needs_review' && <p role="alert">Activation is uncertain. Check both hosts and exclusive ownership before any retry.</p>}
    <p>A candidate for verification does not confirm activation or permission to start.</p>
  </section>
}
