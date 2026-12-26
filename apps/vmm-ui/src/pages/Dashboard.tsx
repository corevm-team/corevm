import { useClusterStore } from '../stores/clusterStore'
import useAccess from '../hooks/useAccess'
import GpuDiagnostics from '../components/GpuDiagnostics'
import { useEffect, useState } from 'react'
import { useNavigate } from 'react-router-dom'
import { MemoryStick, HardDrive, Network } from 'lucide-react'
import api from '../api/client'
import { useVmStore } from '../stores/vmStore'
import type { DashboardStats, AuditEntry, NetworkStats } from '../api/types'
import MetricCard from '../components/MetricCard'
import VmTable from '../components/VmTable'
import Card from '../components/Card'
import SectionLabel from '../components/SectionLabel'
import { formatBytes, formatRam } from '../utils/format'
import { formatJournalLine, getActionSeverity } from '../utils/auditLabels'
import { useUiStore } from '../stores/uiStore'

export default function Dashboard() {
  const { admin } = useAccess()
  const standalone = useClusterStore(state => state.backendMode === 'standalone')
  const [showGpu, setShowGpu] = useState(false)
  const { vms, fetchVms } = useVmStore()
  const [vmError, setVmError] = useState(false)
  const [stats, setStats] = useState<DashboardStats | null>(null)
  const [netStats, setNetStats] = useState<NetworkStats | null>(null)
  const [activities, setActivities] = useState<AuditEntry[]>([])
  const navigate = useNavigate()
  const { dashboardRefreshSecs } = useUiStore()

  useEffect(() => {
    const refresh = () => Promise.allSettled([
      fetchVms().then(() => setVmError(false)).catch(() => setVmError(true)),
      api.get<DashboardStats>('/api/system/stats').then(({ data }) => setStats(data)),
      api.get<NetworkStats>('/api/network/stats').then(({ data }) => setNetStats(data)),
      api.get<AuditEntry[]>('/api/system/activity?limit=8').then(({ data }) => setActivities(data)),
    ])
    refresh()
    const interval = setInterval(refresh, dashboardRefreshSecs * 1000)
    return () => clearInterval(interval)
  }, [dashboardRefreshSecs, fetchVms])

  const totalRamMb = stats?.total_ram_mb || 0
  const usedRamMb = stats?.used_ram_mb || 0
  const ramPercent = totalRamMb > 0 ? Math.round((usedRamMb / totalRamMb) * 100) : 0
  const totalDisk = stats?.total_disk_bytes || 0
  const usedDisk = stats?.used_disk_bytes || 0
  const runningVms = stats?.running_vms || 0
  const totalVms = stats?.total_vms || 0

  return (
    <div className="space-y-5">
      <div className="flex items-center justify-between gap-2 flex-wrap">
        <h1 className="text-2xl">Overview</h1>
        {admin && standalone && <button className="text-sm text-vmm-accent" aria-expanded={showGpu} onClick={() => setShowGpu(!showGpu)}>GPU diagnostics</button>}
      </div>
      {admin && standalone && showGpu && <GpuDiagnostics />}
      <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
        <MetricCard label="Memory" value={stats ? formatRam(usedRamMb) : '—'}
          subtitle={stats ? `Used of ${formatRam(totalRamMb)}` : undefined}
          icon={<MemoryStick size={18} />} progress={ramPercent} />
        <MetricCard label="Network" value={netStats ? formatBytes(netStats.total_rx_bytes) : '—'}
          subtitle="Total ingress" icon={<Network size={18} />} />
        <MetricCard label="Storage" value={stats ? formatBytes(usedDisk) : '—'}
          subtitle={stats ? `Used of ${formatBytes(totalDisk)}` : undefined}
          icon={<HardDrive size={18} />} progress={totalDisk ? usedDisk / totalDisk * 100 : undefined} />
      </div>
      <div>
        <div className="flex flex-wrap items-center justify-between gap-2 mb-3">
          <h2 className="text-lg font-semibold">Virtual Machines
            <span className="ml-2 text-sm font-normal text-vmm-text-muted">{stats && `${runningVms} of ${totalVms} running`}</span>
          </h2>
          <button onClick={() => navigate('/machines/list')} className="text-sm text-vmm-accent">Manage machines →</button>
        </div>
        {vmError ? <p role="alert">Cannot load machines. Retrying…</p> : <VmTable items={vms} />}
      </div>
      <div>
        {/* System Journal */}
        <Card padding={false}>
          <div className="flex items-center justify-between px-5 py-3 border-b border-vmm-border">
            <div className="flex items-center gap-2">
              <SectionLabel>System Journal</SectionLabel>
            </div>
          </div>
          <div className="px-5 py-3 font-mono text-xs leading-6 max-h-[180px] overflow-y-auto text-vmm-text-dim">
            {activities.length > 0 ? activities.map((a) => {
              const sev = getActionSeverity(a.action)
              const cls = sev === 'danger' ? 'text-vmm-danger font-bold'
                : sev === 'warning' ? 'text-vmm-warning font-bold'
                : sev === 'success' ? 'text-vmm-success' : ''
              return (
                <div key={a.id} className={cls}>
                  {formatJournalLine(a)}
                </div>
              )
            }) : (
              <div className="text-vmm-text-muted">No log entries yet.</div>
            )}
          </div>
        </Card>

      </div>
    </div>
  )
}
