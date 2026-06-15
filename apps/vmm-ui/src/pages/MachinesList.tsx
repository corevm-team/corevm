/** Machines list — all VMs with filtering by resource group. */
import { useEffect, useState } from 'react'
import { useNavigate, useSearchParams } from 'react-router-dom'
import { Filter, Server } from 'lucide-react'
import api from '../api/client'
import type { ResourceGroup } from '../api/types'
import { useVmStore } from '../stores/vmStore'
import VmPriorityCard from '../components/VmPriorityCard'
import Card from '../components/Card'
import PageHeader from '../components/PageHeader'
import EmptyState from '../components/EmptyState'
import ConfirmDialog from '../components/ConfirmDialog'
import { toast } from '../stores/toastStore'
import { errorMessage } from '../utils/errors'
import { formatRam } from '../utils/format'

export default function MachinesList() {
  const { vms, fetchVms, startVm, stopVm, deleteVm } = useVmStore()
  const [deleteTarget, setDeleteTarget] = useState<{ id: string; name: string } | null>(null)
  const [deleting, setDeleting] = useState(false)
  const [resourceGroups, setResourceGroups] = useState<ResourceGroup[]>([])
  const [searchParams, setSearchParams] = useSearchParams()
  const navigate = useNavigate()
  const filterRg = searchParams.get('rg') ? parseInt(searchParams.get('rg')!) : null

  useEffect(() => {
    fetchVms()
    api.get<ResourceGroup[]>('/api/resource-groups').then(({ data }) => setResourceGroups(data)).catch(() => {})
  }, [])

  const filteredVms = filterRg ? vms.filter(v => v.resource_group_id === filterRg) : vms
  const totalRamMb = 128 * 1024 // placeholder

  const handleDelete = async () => {
    if (!deleteTarget) return
    setDeleting(true)
    try {
      await deleteVm(deleteTarget.id)
      setDeleteTarget(null)
    } catch (e) {
      toast.error(errorMessage(e, 'Failed to delete VM'))
    } finally {
      setDeleting(false)
    }
  }

  return (
    <div className="space-y-5">
      <PageHeader title="All Machines" subtitle={`${filteredVms.length} virtual machines`} />

      {/* Resource group filter */}
      {resourceGroups.length > 1 && (
        <div className="flex items-center gap-2">
          <Filter size={14} className="text-vmm-text-muted" />
          <button
            onClick={() => setSearchParams({})}
            className={`px-3 py-1.5 text-xs font-medium rounded-lg transition-colors cursor-pointer
              ${!filterRg ? 'bg-vmm-accent text-white' : 'bg-vmm-surface text-vmm-text-muted hover:text-vmm-text'}`}
          >
            All ({vms.length})
          </button>
          {resourceGroups.map((rg) => (
            <button key={rg.id}
              onClick={() => setSearchParams({ rg: String(rg.id) })}
              className={`px-3 py-1.5 text-xs font-medium rounded-lg transition-colors cursor-pointer
                ${filterRg === rg.id ? 'bg-vmm-accent text-white' : 'bg-vmm-surface text-vmm-text-muted hover:text-vmm-text'}`}
            >
              {rg.name} ({rg.vm_count})
            </button>
          ))}
        </div>
      )}

      {filteredVms.length === 0 ? (
        <Card>
          <EmptyState
            icon={Server}
            title={filterRg ? 'No VMs in this resource group' : 'No virtual machines yet'}
            description={filterRg ? 'VMs assigned to this group will appear here.' : 'Create your first VM to get started.'}
          />
        </Card>
      ) : (
        <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 gap-3">
          {filteredVms.map((vm) => (
            <VmPriorityCard
              key={vm.id}
              name={vm.name}
              guestOs={vm.guest_os}
              state={vm.state}
              tag={`${vm.cpu_cores} vCPU • ${formatRam(vm.ram_mb)}`}
              cpuPercent={undefined}
              ramPercent={vm.state === 'running' ? Math.round((vm.ram_mb / totalRamMb) * 100) : 0}
              onClick={() => navigate(`/vms/${vm.id}`)}
              onConsole={() => navigate(`/vms/${vm.id}/console`)}
              onPower={() => vm.state === 'stopped' ? startVm(vm.id) : stopVm(vm.id)}
              onDelete={() => setDeleteTarget({ id: vm.id, name: vm.name })}
            />
          ))}
        </div>
      )}

      {/* ── Delete Confirmation Dialog ─────────────────────────────── */}
      <ConfirmDialog
        open={!!deleteTarget}
        title="Delete Virtual Machine"
        message={`Permanently delete "${deleteTarget?.name}"? This action cannot be undone and all associated disks will be removed.`}
        confirmLabel={deleting ? 'Deleting...' : 'Delete VM'}
        danger
        onConfirm={handleDelete}
        onCancel={() => setDeleteTarget(null)}
      />
    </div>
  )
}
