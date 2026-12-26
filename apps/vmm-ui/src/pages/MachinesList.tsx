import DeleteVmDialog from '../components/DeleteVmDialog'
/** Machines list — all VMs with filtering by resource group. */
import { useClusterStore } from '../stores/clusterStore'
import { useCallback, useEffect, useState } from 'react'
import { useSearchParams } from 'react-router-dom'
import api from '../api/client'
import type { ResourceGroup } from '../api/types'
import { useVmStore } from '../stores/vmStore'
import VmTable from '../components/VmTable'
import useInventoryRefresh from '../hooks/useInventoryRefresh'
import axios from 'axios'

export default function MachinesList() {
  const { vms, fetchVms, deleteVm } = useVmStore()
  const [deleteTarget, setDeleteTarget] = useState<{ id: string; name: string } | null>(null)
  const [deleting, setDeleting] = useState(false)
  const [deleteError, setDeleteError] = useState<string | null>(null)
  const [resourceGroups, setResourceGroups] = useState<ResourceGroup[]>([])
  const [searchParams, setSearchParams] = useSearchParams()
  const state = useInventoryRefresh(fetchVms, 10000)
  const { backendMode, fetchHosts } = useClusterStore()
  // The inventory tree is optional. Its host refresh may never run on a direct visit.
  const cluster = backendMode === 'cluster'
  const loadHosts = useCallback(async () => {
    if (cluster) await fetchHosts()
  }, [cluster, fetchHosts])
  const hostState = useInventoryRefresh(loadHosts, cluster ? 10000 : 0)
  const filterRg = searchParams.get('rg') ? parseInt(searchParams.get('rg')!) : null

  useEffect(() => {
    api.get<ResourceGroup[]>('/api/resource-groups').then(({ data }) => setResourceGroups(data)).catch(() => setResourceGroups([]))
  }, [])

  const filteredVms = filterRg !== null ? vms.filter(v => v.resource_group_id === filterRg) : vms


  const handleDelete = async () => {
    if (!deleteTarget) return
    setDeleting(true)
    setDeleteError(null)
    try {
      await deleteVm(deleteTarget.id)
      setDeleteTarget(null)
    } catch (err) {
      setDeleteError(axios.isAxiosError(err) ? err.response?.data?.error || err.message : 'Failed to delete VM')
    } finally {
      setDeleting(false)
    }
  }

  return (
    <div className="space-y-5">
      <h1 className="text-2xl">Virtual Machines</h1>
      {state === 'ready' ? <VmTable items={filteredVms} inventory={vms} hostState={cluster ? hostState : undefined} onDelete={vm => setDeleteTarget({ id: vm.id, name: vm.name })}
        filters={(resourceGroups.length > 0 || filterRg !== null) && (
          <select aria-label="Resource group" value={filterRg ?? ''}
            onChange={e => setSearchParams(e.target.value ? { rg: e.target.value } : {})}>
            <option value="">All resource groups</option>
            {resourceGroups.map(group => <option key={group.id} value={group.id}>{group.name} ({group.vm_count})</option>)}
          </select>
        )} /> : <p role="status">{state === 'error' ? 'Cannot load virtual machines. Retrying…' : 'Loading virtual machines…'}</p>}

      {deleteTarget && <DeleteVmDialog vmId={deleteTarget.id} name={deleteTarget.name} busy={deleting} error={deleteError}
        onCancel={() => { setDeleteTarget(null); setDeleteError(null) }} onDelete={handleDelete} />}
    </div>
  )
}
