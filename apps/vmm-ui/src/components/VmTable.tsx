import PowerNotice from './PowerNotice'
import { startFailure } from '../api/startFailure'
import useAccess from '../hooks/useAccess'
import { useState, type ReactNode } from 'react'
import { Link } from 'react-router-dom'
import { Monitor, MonitorPlay, Power, Trash2 } from 'lucide-react'
import type { ClusterVmSummary } from '../api/types'
import { useVmStore } from '../stores/vmStore'
import { useClusterStore } from '../stores/clusterStore'
import { formatRam, guestOsLabel } from '../utils/format'
import InventoryTable, { StateLabel } from './InventoryTable'

interface Props {
  items: ClusterVmSummary[]
  filters?: ReactNode
  onDelete?: (vm: ClusterVmSummary) => void
}

export default function VmTable({ items, filters, onDelete }: Props) {
  const { operator } = useAccess()
  const { startVm, stopVm, writerHolds, haHolds } = useVmStore()
  const { backendMode, hosts } = useClusterStore()
  const [error, setError] = useState('')
  const [failedStart, setFailedStart] = useState<string>()
  const [busy, setBusy] = useState('')
  const names = new Map(hosts.map(host => [host.id, host.hostname]))
  const hostName = (vm: ClusterVmSummary) => vm.host_name || (vm.host_id && (names.get(vm.host_id) || vm.host_id))

  async function power(vm: ClusterVmSummary) {
    setBusy(vm.id)
    setError('')
    setFailedStart(undefined)
    try {
      await (vm.state === 'stopped' ? startVm(vm.id, backendMode === 'cluster') : stopVm(vm.id))
    } catch (reason) {
      if (vm.state === 'stopped') setFailedStart(vm.id)
      setError(vm.state === 'stopped'
        ? vm.name + ' · ' + startFailure(reason)
        : `Power operation failed for ${vm.name}. Check permissions and VM status.`)
    } finally {
      setBusy('')
    }
  }

  return <>
    {error && <PowerNotice vmId={failedStart} message={error} cluster={backendMode === 'cluster'} />}
    <InventoryTable label="virtual machines" items={items} filters={filters}
      status={vm => vm.state} search={vm => [vm.name, vm.id, vm.guest_os, guestOsLabel(vm.guest_os), hostName(vm)].join(' ')}
      columns={[
        ['Virtual machine', vm => <Link to={`/vms/${vm.id}`}><Monitor size={16} />{vm.name}</Link>],
        ['Status', vm => <StateLabel value={vm.state} />],
        ['Guest OS', vm => guestOsLabel(vm.guest_os) || '—'],
        backendMode === 'cluster' && ['Host', vm => vm.host_id
          ? <Link to={`/cluster/hosts/${vm.host_id}`}>{hostName(vm)}</Link> : hostName(vm) || '—'],
        ['vCPU', vm => vm.cpu_cores],
        ['Memory', vm => vm.ram_mb > 0 ? formatRam(vm.ram_mb) : '—'],
        ['Actions', vm => {
          const stopped = backendMode === 'cluster' && vm.state === 'stopped'
          const writer = stopped && writerHolds.has(vm.id)
          const ha = stopped && haHolds.has(vm.id)
          return <div className="flex flex-wrap gap-1">
            <Link title="Open console" aria-label={`Console for ${vm.name}`} to={`/vms/${vm.id}/console`}><MonitorPlay size={16} /></Link>
            {operator && writer && <Link className="text-vmm-warning" to={`/vms/${vm.id}?tab=migration`}>Review writer handoff</Link>}
            {operator && ha && <Link className="text-vmm-warning" to={`/vms/${vm.id}?tab=ha`}>Review HA</Link>}
            {operator && !writer && !ha && <>
              <button aria-label={`${vm.state === 'stopped' ? 'Power on' : 'Shut down'} ${vm.name}`} title={vm.state === 'stopped' ? 'Power on' : 'Shut down'}
                disabled={!!busy || !['stopped', 'paused', 'running'].includes(vm.state)} onClick={() => power(vm)}><Power size={16} /></button>
              {onDelete && vm.state === 'stopped' && <button title="Delete VM" aria-label={`Delete VM ${vm.name}`}
                className="hover:text-vmm-danger" onClick={() => onDelete(vm)}><Trash2 size={15} /></button>}
            </>}
          </div>
        }],
      ]} />
  </>
}
