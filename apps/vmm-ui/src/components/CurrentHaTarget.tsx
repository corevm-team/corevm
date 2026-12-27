import { Link } from 'react-router-dom'
import ActivationNotice from './ActivationNotice'
import RestartNotice from './RestartNotice'
import { useVmStore } from '../stores/vmStore'
import { closeHold } from '../api/stopEvidence'
import MirrorStatus from './MirrorStatus'
import { useEffect, useState } from 'react'
import api from '../api/client'
import { activationPending, evidence, restartPending, verifiedCloseClear, type Gap, type MirrorReport } from '../api/haEvidence'
import { currentTarget, unavailableCode } from '../api/haPlacement'
import type { Task } from '../api/types'
import { useClusterStore } from '../stores/clusterStore'

interface Result {
  task: Task
  revision: number
  gaps: Gap[]
  report?: MirrorReport
  unavailable?: boolean
  failed?: boolean
}

// The task poll provides a fresh object. Do not retain the last candidate
// while the current policy is loading, even when the task ID is unchanged.
// Report a timeout before the next five-second task poll replaces this request.
export default function CurrentHaTarget({ task, filtered }: { task: Task, filtered: boolean }) {
  const vm = task.target_id
  const hosts = useClusterStore(state => state.hosts)
  const revision = useClusterStore(state => state.placementRevision)
  const holds = useVmStore(state => state.haHolds.get(task.target_id))
  const [result, setResult] = useState<Result>()
  useEffect(() => {
    const controller = new AbortController()
    const current = () => !controller.signal.aborted && useClusterStore.getState().placementRevision === revision
    const id = task.target_id
    const previous = useVmStore.getState().haHolds.get(id)
    api.get('/api/vms/' + encodeURIComponent(id) + '/ha', { signal: controller.signal, timeout: 4500 })
      .then(({ data }) => {
        if (!current()) return
        const gaps = data?.missing_evidence
        const ram = data?.ram_mirror?.missing_evidence
        if (data?.vm_id !== id || !evidence(gaps) || (ram !== undefined && !evidence(ram))) throw Error('Invalid HA status')
        useVmStore.getState().updateHaHolds(id, {
          close: closeHold(gaps, ram) ? true
            : previous?.close && previous === useVmStore.getState().haHolds.get(id) && verifiedCloseClear(id, data) ? false : undefined,
          review: data.recovery_needs_review === true || activationPending(data) || restartPending(gaps, ram) ? true : undefined,
        })
        const all = [...gaps, ...(ram ?? [])]
        setResult({ task, revision, gaps: all, report: data,
          unavailable: all.some(g => g.code === unavailableCode) })
      }).catch(() => {
        if (current()) setResult({ task, revision, gaps: [], failed: true })
      })
    return () => controller.abort()
  }, [task, revision])
  const active = result?.task === task && result.revision === revision ? result : undefined
  const activation = activationPending(active?.report)
  const restart = restartPending(active?.gaps)
  const target = active && currentTarget(hosts, active.gaps)
  const host = target && hosts.find(h => h.id === target)
  return <section aria-label="Current HA check" className="space-y-1">
    <h3 className="font-semibold">Current HA check</h3>
    <p role="status">Current destination · {!active ? 'Checking…' : !host ? 'Host unknown'
      : host.hostname + ' (' + host.id + ')'}</p>
    {restart && <RestartNotice />}
    {activation && <ActivationNotice />}
    {active?.report && <MirrorStatus report={active.report} />}
    {active?.failed && <p>Cannot verify current HA evidence. Check access and refresh the task.</p>}
    {active?.unavailable && <p>The selected destination is unavailable. Check maintenance, host connectivity and CoreSAN.</p>}
    {holds?.close && <p role="alert">CoreSAN handover unresolved. Verify source FLUSH and CLOSE separately from HA activation.</p>}
    {(holds?.review || task.status === 'needs_review') && !activation && !restart && <p role="alert">Activation is uncertain. Check both hosts and exclusive disk ownership. Do not start either copy or retry recovery. Refresh the VM’s HA policy.</p>}
    <p>A candidate for verification does not confirm activation or permission to start.</p>
    {typeof vm === 'string' && vm !== '.' && vm !== '..' && vm.trim() && <Link className="inline-block text-vmm-accent underline wrap-anywhere"
      to={'/vms/' + encodeURIComponent(vm) + '?tab=ha'} state={{ haTask: { vm, task: task.id, filtered } }}>
      Review current HA for VM {vm}
    </Link>}
  </section>
}
