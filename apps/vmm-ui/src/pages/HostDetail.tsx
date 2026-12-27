import CopyLink from '../components/CopyLink'
import axios from 'axios'
import GpuDiagnostics from '../components/GpuDiagnostics'
import useAccess from '../hooks/useAccess'
import useInventoryRefresh from '../hooks/useInventoryRefresh'
import { useCallback, useState } from 'react'
import { Link, useParams, useNavigate } from 'react-router-dom'
import { Server, Cpu, Circle, Wrench, ArrowLeft, Trash2, Boxes, Check, Pencil } from 'lucide-react'
import HostEditDialog from '../components/HostEditDialog'
import HostLogs from '../components/HostLogs'
import EventFeed from '../components/EventFeed'
import { useClusterStore } from '../stores/clusterStore'
import { useVmStore } from '../stores/vmStore'
import Card from '../components/Card'
import SpecRow from '../components/SpecRow'
import TabBar from '../components/TabBar'
import VmTable from '../components/VmTable'
import MaintenanceDialog from '../components/MaintenanceDialog'
import { formatRam } from '../utils/format'

export default function HostDetail() {
  const { admin, operator } = useAccess()
  const { id } = useParams<{ id: string }>()
  const navigate = useNavigate()
  const { hosts, fetchHosts, deregisterHost } = useClusterStore()
  const [maintenance, setMaintenance] = useState<'enter' | 'exit'>()
  const [maintenanceNotice, setMaintenanceNotice] = useState('')
  const [editOpen, setEditOpen] = useState(false)
  const [activeTab, setActiveTab] = useState('overview')
  const { vms, fetchVms } = useVmStore()
  const host = hosts.find(item => item.id === id)

  const [denied, setDenied] = useState(false)
  const load = useCallback(async () => {
    try {
      await fetchHosts()
      setDenied(false)
    } catch (error) {
      setDenied(axios.isAxiosError(error) && error.response?.status === 403)
      throw error
    }
  }, [fetchHosts])
  const hostState = useInventoryRefresh(load, 15000)
  const vmState = useInventoryRefresh(fetchVms, 15000)
  const [actionError, setActionError] = useState('')
  async function runAction(action: () => Promise<void>) {
    setActionError('')
    try {
      await action()
    } catch {
      setActionError('Host action failed. Check host status and permissions.')
    }
  }

  if (hostState === 'loading') return <p role="status">Loading host…</p>
  if (hostState === 'error' || !host) return <div className="space-y-3">
    <p role="alert">{denied ? 'You do not have permission to view this host.' : hostState === 'error'
      ? 'Cannot load host. Retrying…' : 'Host not found. It may have been removed from the cluster.'}</p>
    <Link className="text-vmm-accent" to={denied ? '/' : '/cluster/hosts'}>{denied ? 'Return to overview' : 'Back to hosts'}</Link>
  </div>

  const de = navigator.language.startsWith('de')
  // An offline host can retain its last reported CoreSAN fields.
  const reporting = host.status === 'online' && host.connection_state === 'connected' &&
    typeof host.last_heartbeat === 'string' && !!host.last_heartbeat.trim()
  const nodeId = typeof host.san_node_id === 'string' ? host.san_node_id.trim() : ''
  const active = reporting && host.san_enabled === true && !!nodeId
  const hostVms = vms.filter(v => v.host_id === id)
  const ramPct = host.total_ram_mb > 0 && Number.isFinite(host.free_ram_mb) && host.free_ram_mb >= 0 && host.free_ram_mb <= host.total_ram_mb
    ? Math.round(((host.total_ram_mb - host.free_ram_mb) / host.total_ram_mb) * 100) : null

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-center gap-3">
        <button aria-label="Back to hosts" onClick={() => navigate('/cluster/hosts')} className="text-vmm-text-muted hover:text-vmm-text">
          <ArrowLeft size={20} />
        </button>
        <div className="flex-1 min-w-0 basis-48 wrap-anywhere">
          <h1 className="text-2xl font-bold text-vmm-text">{host.hostname}</h1>
          <p className="text-sm text-vmm-text-muted">{host.address}</p>
        </div>
        <CopyLink label="host" path={'/cluster/hosts/' + encodeURIComponent(host.id)} />
        {operator && <div className="flex flex-wrap gap-2">
          {admin && <button
            onClick={() => setEditOpen(true)}
            className="flex items-center gap-2 px-4 py-2 bg-vmm-surface hover:bg-vmm-surface-hover border border-vmm-border rounded-lg text-sm font-medium text-vmm-text transition-colors cursor-pointer"
          >
            <Pencil size={14} /> Edit
          </button>}
          <button onClick={() => {
              setMaintenanceNotice('')
              setMaintenance(host.maintenance_mode ? 'exit' : 'enter')
            }}
            className={`flex items-center gap-2 px-4 py-2 rounded-lg text-sm font-medium transition-colors ${
              host.maintenance_mode
                ? 'bg-vmm-accent/10 text-vmm-accent hover:bg-vmm-accent/20'
                : 'bg-yellow-500/10 text-yellow-400 hover:bg-yellow-500/20'
            }`}
          >
            <Wrench size={14} />
            {!admin ? 'Maintenance impact' : host.maintenance_mode ? 'Exit Maintenance' : 'Enter Maintenance'}
          </button>
          {admin && <button
            onClick={async () => { if (confirm('Remove this host from the cluster?')) { await runAction(async () => { await deregisterHost(host.id); navigate('/cluster/hosts') }) } }}
            className="flex items-center gap-2 px-4 py-2 bg-vmm-danger/10 text-vmm-danger hover:bg-vmm-danger/20 rounded-lg text-sm font-medium transition-colors"
          >
            <Trash2 size={14} /> Remove
          </button>}
        </div>}
      </div>

      {maintenanceNotice && <p role="status" className="text-vmm-warning">{maintenanceNotice}</p>}
      {actionError && <p role="alert" className="text-vmm-danger">{actionError}</p>}
      {vmState === 'error' && <p role="alert">Cannot load host VMs. Retrying…</p>}
      <TabBar
        tabs={[
          { id: 'overview', label: 'Overview' },
          { id: 'logs', label: 'Logs' },
          ...(admin ? [{ id: 'gpu', label: 'GPU diagnostics' }] : []),
        ]}
        active={activeTab}
        onChange={setActiveTab}
      />

      {admin && activeTab === 'gpu' && <GpuDiagnostics key={host.id} hostId={host.id}
        disconnected={host.connection_state === 'disconnected' || !['online', 'maintenance'].includes(host.status)}
        refreshHost={load} />}
      {activeTab === 'logs' && <HostLogs hostId={host.id} />}

      {activeTab === 'overview' && <>
      <div className="grid grid-cols-1 lg:grid-cols-3 gap-4">
        <Card padding={false}>
          <div className="p-4">
            <h3 className="text-sm font-semibold text-vmm-text mb-3">Status</h3>
            <div className="space-y-2">
              <SpecRow icon={<Circle size={14} />} label="Status" value={host.status} />
              <SpecRow icon={<Server size={14} />} label="Version" value={`v${host.version}`} />
              <SpecRow icon={<Cpu size={14} />} label="CPU" value={host.cpu_model || 'Unavailable'} />
              <SpecRow icon={<Cpu size={14} />} label="Cores / Threads" value={`${host.cpu_cores} / ${host.cpu_threads}`} />
              <SpecRow icon={<Cpu size={14} />} label="CPU Usage" value={Number.isFinite(host.cpu_usage_pct) ? `${host.cpu_usage_pct.toFixed(1)}%` : 'Unavailable'} />
            </div>
          </div>
        </Card>

        <Card padding={false}>
          <div className="p-4">
            <h3 className="text-sm font-semibold text-vmm-text mb-3">Memory</h3>
            {ramPct === null ? <p>Unavailable</p> : <>
              <div className="text-2xl font-bold text-vmm-text mb-1">{ramPct}%</div>
              <div className="text-xs text-vmm-text-muted mb-3">
                {formatRam(host.total_ram_mb - host.free_ram_mb)} used of {formatRam(host.total_ram_mb)}
              </div>
              <div className="w-full bg-vmm-bg rounded-full h-2">
                <div
                  className={`h-2 rounded-full ${ramPct > 90 ? 'bg-vmm-danger' : ramPct > 70 ? 'bg-yellow-400' : 'bg-vmm-accent'}`}
                  style={{ width: `${ramPct}%` }}
                />
              </div>
            </>}
          </div>
        </Card>

        <Card padding={false}>
          <div className="p-4">
            <h3 className="text-sm font-semibold text-vmm-text mb-3">Virtual Machines</h3>
            {vmState === 'ready' ? <>
              <div className="text-2xl font-bold text-vmm-text mb-1">{hostVms.length}</div>
              <div className="text-xs text-vmm-text-muted">
                {hostVms.filter(v => v.state === 'running').length} running &bull; {' '}
                {hostVms.filter(v => v.state === 'stopped').length} stopped
              </div>
            </> : <p>{vmState === 'loading' ? 'Loading…' : 'Unavailable'}</p>}
          </div>
        </Card>
      </div>

      {/* CoreSAN Status */}
      <Card padding={false}>
        <section aria-label="CoreSAN" lang={de ? 'de' : 'en'} className="p-4 wrap-anywhere">
          <div className="flex flex-wrap items-center gap-2 mb-3">
            <Boxes size={16} className={active ? 'text-vmm-accent' : 'text-vmm-text-muted'} />
            <h3 className="text-sm font-semibold text-vmm-text">CoreSAN</h3>
            {active ? (
              <span className="inline-flex items-center gap-1 px-2 py-0.5 rounded text-[10px] font-bold bg-vmm-success/20 text-vmm-success border border-vmm-success/30">
                <Check size={8} /> ACTIVE
              </span>
            ) : (
              <span className="text-xs text-vmm-warning">{de ? 'Nicht bestätigt' : 'Unconfirmed'}</span>
            )}
          </div>
          {active ? (
            <div className="grid grid-cols-1 sm:grid-cols-2 xl:grid-cols-4 gap-3">
              <SpecRow label={de ? 'Knoten-ID' : 'Node ID'} value={<bdi>{nodeId}</bdi>} />
              <SpecRow label={de ? 'API-Adresse' : 'API Address'} value={host.san_address || '—'} />
              <SpecRow label="Volumes" value={host.san_volumes ?? '—'} />
              <SpecRow label="Peers" value={host.san_peers ?? '—'} />
            </div>
          ) : (
            <p className="text-sm text-vmm-text-dim">
              {!reporting ? (de
                ? 'Keine aktuelle Online-Meldung. Prüfen Sie die Hostverbindung und warten Sie auf die nächste Meldung.'
                : 'No current online report. Check the host connection and wait for the next report.')
                : host.san_enabled === true ? (de
                  ? 'Die Knoten-ID fehlt. Prüfen Sie die CoreSAN-Konfiguration auf dem Host und warten Sie auf die nächste Meldung.'
                  : 'The node ID is missing. Check the CoreSAN configuration on the host and wait for the next report.')
                  : (de
                    ? 'Der Host meldet keinen aktiven CoreSAN-Dienst. Lassen Sie vmm-san auf dem Host prüfen.'
                    : 'The host has not reported an active CoreSAN service. Ask an administrator to check vmm-san on the host.')}
            </p>
          )}
        </section>
      </Card>

      {vmState === 'ready' && hostVms.length > 0 && (
        <div>
          <h3 className="text-sm font-semibold text-vmm-text mb-3">VMs on this Host</h3>
          <VmTable items={hostVms} />
        </div>
      )}

      </>}

      {/* Maintenance dialog */}
      {operator && maintenance && <MaintenanceDialog
        onClose={() => setMaintenance(undefined)}
        ready={vmState === 'ready' && hostState === 'ready'}
        exiting={maintenance === 'exit'}
        host={host}
        onAccepted={message => {
          setMaintenance(undefined)
          setMaintenanceNotice(message)
          void Promise.all([fetchHosts(), fetchVms()]).catch(() => setMaintenanceNotice(message + ' Inventory refresh failed.'))
        }}
      />}

      {/* Recent events for this host */}
      <EventFeed hostId={host.id} title="Host Events" limit={15} />

      {/* Edit Host Dialog */}
      <HostEditDialog
        open={editOpen}
        onClose={() => setEditOpen(false)}
        host={host}
        onSaved={fetchHosts}
      />
    </div>
  )
}
