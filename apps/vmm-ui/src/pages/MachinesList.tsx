/** Machines list — all VMs with filtering by resource group. */
import { useEffect, useState } from 'react'
import { useSearchParams } from 'react-router-dom'
import { Trash2 } from 'lucide-react'
import api from '../api/client'
import type { ResourceGroup } from '../api/types'
import { useVmStore } from '../stores/vmStore'
import VmTable from '../components/VmTable'
import useInventoryRefresh from '../hooks/useInventoryRefresh'
import Button from '../components/Button'
import axios from 'axios'

export default function MachinesList() {
  const { vms, fetchVms, deleteVm } = useVmStore()
  const [deleteTarget, setDeleteTarget] = useState<{ id: string; name: string } | null>(null)
  const [deleting, setDeleting] = useState(false)
  const [deleteError, setDeleteError] = useState<string | null>(null)
  const [resourceGroups, setResourceGroups] = useState<ResourceGroup[]>([])
  const [searchParams, setSearchParams] = useSearchParams()
  const state = useInventoryRefresh(fetchVms, 10000)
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
      {state === 'ready' ? <VmTable items={filteredVms} onDelete={vm => setDeleteTarget({ id: vm.id, name: vm.name })}
        filters={(resourceGroups.length > 0 || filterRg !== null) && (
          <select aria-label="Resource group" value={filterRg ?? ''}
            onChange={e => setSearchParams(e.target.value ? { rg: e.target.value } : {})}>
            <option value="">All resource groups</option>
            {resourceGroups.map(group => <option key={group.id} value={group.id}>{group.name} ({group.vm_count})</option>)}
          </select>
        )} /> : <p role="status">{state === 'error' ? 'Cannot load virtual machines. Retrying…' : 'Loading virtual machines…'}</p>}

      {/* ── Delete Confirmation Dialog ─────────────────────────────── */}
      {deleteTarget && (
        <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/60">
          <div className="bg-vmm-surface border border-vmm-border rounded-xl p-6 w-full max-w-sm mx-4 space-y-4">
            <h3 className="text-lg font-semibold text-vmm-text">Delete Virtual Machine</h3>
            <p className="text-sm text-vmm-text-muted">
              Are you sure you want to permanently delete <span className="font-semibold text-vmm-text">{deleteTarget.name}</span>? This action cannot be undone. Check disk backups before continuing.
            </p>
            {deleteError && (
              <div className="text-sm text-vmm-danger bg-vmm-danger/10 rounded-lg px-3 py-2">{deleteError}</div>
            )}
            <div className="flex justify-end gap-2 pt-2">
              <Button variant="outline" size="sm" onClick={() => { setDeleteTarget(null); setDeleteError(null) }} disabled={deleting}>
                Cancel
              </Button>
              <Button variant="danger" size="sm" icon={<Trash2 size={14} />} onClick={handleDelete} disabled={deleting}>
                {deleting ? 'Deleting...' : 'Delete VM'}
              </Button>
            </div>
          </div>
        </div>
      )}
    </div>
  )
}
