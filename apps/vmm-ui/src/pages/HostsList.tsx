import useAccess from '../hooks/useAccess'
import { Link, useNavigate } from 'react-router-dom'
import { Server, Plus } from 'lucide-react'
import { useClusterStore } from '../stores/clusterStore'
import InventoryTable, { StateLabel } from '../components/InventoryTable'
import Button from '../components/Button'
import useInventoryRefresh from '../hooks/useInventoryRefresh'
import { formatRam } from '../utils/format'

export default function HostsList() {
  const { admin } = useAccess()
  const { hosts, fetchHosts } = useClusterStore()
  const navigate = useNavigate()
  const state = useInventoryRefresh(fetchHosts, 5000)
  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <h1 className="text-2xl">Hosts</h1>
        {admin && <Button icon={<Plus size={16} />} onClick={() => navigate('/cluster/hosts/add')}>Add Host</Button>}
      </div>
      {state === 'ready' ? <InventoryTable label="hosts" items={hosts}
        status={h => h.maintenance_mode ? 'maintenance' : h.status}
        search={h => [h.hostname, h.address, h.id, h.version].join(' ')}
        columns={[
          ['Host', h => <div><Link to={`/cluster/hosts/${h.id}`}><Server size={16} />{h.hostname}</Link>
            <div className="font-normal text-xs text-vmm-text-muted">{h.address}</div></div>],
          ['Status', h => <div><StateLabel value={h.status} />{h.maintenance_mode && h.status !== 'maintenance' && <div>Maintenance</div>}</div>],
          ['VMs', h => h.vm_count],
          ['CPU', h => `${h.cpu_cores} cores · ${Number.isFinite(h.cpu_usage_pct) ? h.cpu_usage_pct.toFixed(0) + '%' : 'Unavailable'}`],
          ['Memory used', h => h.total_ram_mb > 0 && Number.isFinite(h.free_ram_mb) && h.free_ram_mb >= 0 && h.free_ram_mb <= h.total_ram_mb ? <div>
            {formatRam(h.total_ram_mb - h.free_ram_mb)} / {formatRam(h.total_ram_mb)}
            <progress className="block h-2 w-full accent-vmm-accent" value={h.total_ram_mb - h.free_ram_mb} max={h.total_ram_mb} />
          </div> : '—'],
          ['CoreSAN', h => h.san_enabled ? 'Enabled' : '—'],
          ['Version', h => h.version],
        ]} /> : <p role="status">{state === 'error' ? 'Cannot load hosts. Retrying…' : 'Loading hosts…'}</p>}
    </div>
  )
}
