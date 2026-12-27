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
  inventory?: ClusterVmSummary[]
  hostState?: 'loading' | 'ready' | 'error'
  filters?: ReactNode
  onDelete?: (vm: ClusterVmSummary) => void
}

export default function VmTable({ items, inventory = items, filters, onDelete, hostState }: Props) {
  const { operator } = useAccess()
  const { startVm, stopVm, writerHolds, haHolds } = useVmStore()
  const { backendMode, hosts, migrationHolds } = useClusterStore()
  const [error, setError] = useState('')
  const [failedStart, setFailedStart] = useState<string>()
  const [busy, setBusy] = useState('')
  const duplicates = new Set<string>()
  const seen = new Set<string>()
  for (const vm of inventory) {
    if (seen.has(vm.name)) duplicates.add(vm.name)
    seen.add(vm.name)
  }
  const label = (vm: ClusterVmSummary) => duplicates.has(vm.name) ? vm.name + ' · ' + vm.id : vm.name
  const byId = new Map(hosts.map(host => [host.id, host]))
  function connection(vm: ClusterVmSummary) {
    if (!hostState || !vm.host_id || hostState === 'loading') return
    const host = byId.get(vm.host_id)
    if (hostState === 'error' || !host || (vm.cluster_id && host.cluster_id !== vm.cluster_id)) return 'Host status unknown'
    if (host.connection_state === 'disconnected' || !['online', 'maintenance'].includes(host.status)) return 'Host connection unavailable'
  }
  const hostName = (vm: ClusterVmSummary) => vm.host_name || (vm.host_id && (byId.get(vm.host_id)?.hostname || vm.host_id))

  async function power(vm: ClusterVmSummary) {
    setBusy(vm.id)
    setError('')
    setFailedStart(undefined)
    try {
      await (vm.state === 'stopped' ? startVm(vm.id, backendMode === 'cluster') : stopVm(vm.id))
    } catch (reason) {
      if (vm.state === 'stopped') setFailedStart(vm.id)
      setError(vm.state === 'stopped'
        ? label(vm) + ' · ' + startFailure(reason)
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
        ['Virtual machine', vm => {
          const notice = connection(vm)
          const path = '/vms/' + encodeURIComponent(vm.id)
          return <div>
            <Link to={path}><Monitor size={16} /><span>{label(vm)}</span></Link>
            {notice && <p className="text-xs font-normal text-vmm-warning">{notice}</p>}
            {notice && operator &&
              <Link className="text-sm text-vmm-accent py-1" aria-label={'Migration diagnosis for ' + label(vm)}
                to={path + '?tab=migration'}>Migration diagnosis</Link>}
          </div>
        }],
        ['Status', vm => <StateLabel value={vm.state} />],
        ['Guest OS', vm => guestOsLabel(vm.guest_os) || '—'],
        backendMode === 'cluster' && ['Host', vm => vm.host_id
          ? <Link to={`/cluster/hosts/${vm.host_id}`}>{hostName(vm)}</Link> : hostName(vm) || '—'],
        ['vCPU', vm => vm.cpu_cores],
        ['Memory', vm => vm.ram_mb > 0 ? formatRam(vm.ram_mb) : '—'],
        ['Actions', vm => {
          const stopped = backendMode === 'cluster' && vm.state === 'stopped'
          const unconfirmed = backendMode === 'cluster' && migrationHolds.has(vm.id)
          const writer = stopped && writerHolds.has(vm.id)
          const ha = stopped && haHolds.has(vm.id)
          return <div className="flex flex-wrap gap-1">
            <Link title="Open console" aria-label={`Console for ${label(vm)}`} to={`/vms/${vm.id}/console`}><MonitorPlay size={16} /></Link>
            {operator && writer && !connection(vm) && <Link className="text-vmm-warning" to={`/vms/${vm.id}?tab=migration`}>Review writer handoff</Link>}
            {operator && ha && <Link className="text-vmm-warning" to={`/vms/${vm.id}?tab=ha`}>Review HA</Link>}
            {operator && unconfirmed && !connection(vm) && <Link className="text-vmm-warning" to={`/vms/${encodeURIComponent(vm.id)}?tab=migration`}>Review unconfirmed migration</Link>}
            {operator && !unconfirmed && !writer && !ha && <>
              <button aria-label={`${vm.state === 'stopped' ? 'Power on' : 'Shut down'} ${label(vm)}`} title={vm.state === 'stopped' ? 'Power on' : 'Shut down'}
                disabled={!!busy || !['stopped', 'paused', 'running'].includes(vm.state)} onClick={() => power(vm)}><Power size={16} /></button>
              {onDelete && vm.state === 'stopped' && <button title="Delete VM" aria-label={`Delete VM ${label(vm)}`}
                className="hover:text-vmm-danger" onClick={() => onDelete(vm)}><Trash2 size={15} /></button>}
            </>}
          </div>
        }],
      ]} />
  </>
}
