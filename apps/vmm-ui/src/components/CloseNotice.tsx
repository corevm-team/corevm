import { useLayoutEffect, useRef, useState } from 'react'
import api from '../api/client'
import { verifiedCloseClear } from '../api/haEvidence'
import useAccess from '../hooks/useAccess'
import { useClusterStore } from '../stores/clusterStore'
import { useVmStore } from '../stores/vmStore'
import { Link } from 'react-router-dom'

// The hold is VM-wide. The unresolved CLOSE may belong to a different task.
export default function CloseNotice({ vm, task = false, focusId, taskOrigin }: {
  vm: string, task?: boolean, focusId?: string, taskOrigin?: { vm: string, task: string, createdAt: string }
}) {
  const { admin } = useAccess()
  const notice = useRef<HTMLDivElement>(null)
  const request = useRef<AbortController | null>(null)
  const [message, setMessage] = useState('')
  const [busy, setBusy] = useState(false)
  useLayoutEffect(() => () => {
    request.current?.abort()
    request.current = null
  }, [vm, admin, focusId])

  async function refresh() {
    if (!admin || !focusId || request.current) return
    const previous = useVmStore.getState().haHolds.get(vm)
    const revision = useClusterStore.getState().placementRevision
    const controller = new AbortController()
    request.current = controller
    setBusy(true)
    setMessage('')
    try {
      const { data } = await api.get('/api/vms/' + encodeURIComponent(vm) + '/ha', {
        signal: controller.signal, timeout: 10000, headers: { 'Cache-Control': 'no-cache' },
      })
      if (controller.signal.aborted) return
      if (!previous?.close || previous !== useVmStore.getState().haHolds.get(vm) ||
          revision !== useClusterStore.getState().placementRevision || !verifiedCloseClear(vm, data)) {
        setMessage('CLOSE remains unverified. Review the current HA policy and migration diagnosis.')
        return
      }
      if (notice.current?.contains(document.activeElement)) document.getElementById(focusId)?.focus()
      useVmStore.getState().updateHaHolds(vm, { close: false })
    } catch {
      if (!controller.signal.aborted) setMessage('Cannot read HA status. The previous warning still applies.')
    } finally {
      if (request.current === controller) {
        request.current = null
        setBusy(false)
      }
    }
  }

  return <div ref={notice} className="text-sm text-vmm-warning wrap-anywhere">
    <p>{task ? 'Migration task completed.' : 'A completed task does not clear a VM hold.'}
      {' '}VM start blocked · CoreSAN CLOSE remains unverified for {vm}. Do not repeat the migration.</p>
    <Link className="underline text-vmm-accent" state={taskOrigin && { migrationOrigin: taskOrigin }} to={'/vms/' + encodeURIComponent(vm) + '?tab=migration'}>
      Review migration diagnosis for {vm}
    </Link>
    {admin && focusId && <button type="button" className="block text-vmm-accent underline py-1"
      aria-disabled={busy} onClick={refresh}>Recheck HA for {vm}</button>}
    <p role="status">{busy ? 'Checking current HA status…' : message}</p>
  </div>
}
