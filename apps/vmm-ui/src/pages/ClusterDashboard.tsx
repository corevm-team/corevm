import CloseNotice from '../components/CloseNotice'
import { useVmStore } from '../stores/vmStore'
import { useEffect, useState } from 'react'
import { Link, useNavigate } from 'react-router-dom'
import { Server, Monitor, HardDrive, Activity, AlertTriangle, Circle } from 'lucide-react'
import { useClusterStore } from '../stores/clusterStore'
import { useUiStore } from '../stores/uiStore'
import useAccess from '../hooks/useAccess'
import MetricCard from '../components/MetricCard'
import Card from '../components/Card'
import SectionLabel from '../components/SectionLabel'
import { formatBytes, formatRam } from '../utils/format'

export default function ClusterDashboard() {
  const { admin, operator } = useAccess()
  const holds = useVmStore(state => state.haHolds)
  const [unavailable, setUnavailable] = useState(false)
  const navigate = useNavigate()
  const { dashboardRefreshSecs } = useUiStore()
  const {
    clusterStats, fetchClusterStats,
    hosts, fetchHosts,
    datastores, fetchDatastores,
    events, fetchEvents,
    alarms, fetchAlarms,
    drsRecommendations, fetchDrsRecommendations,
  } = useClusterStore()

  useEffect(() => {
    const refresh = () => Promise.allSettled([
      fetchClusterStats(), fetchHosts(), fetchDatastores(), fetchEvents(), fetchAlarms(), fetchDrsRecommendations(),
    ]).then(results => setUnavailable(results.some(result => result.status === 'rejected')))
    refresh()
    const interval = setInterval(refresh, dashboardRefreshSecs * 1000)
    return () => clearInterval(interval)
  }, [dashboardRefreshSecs, fetchClusterStats, fetchHosts, fetchDatastores, fetchEvents, fetchAlarms, fetchDrsRecommendations])

  const s = clusterStats
  const totalRam = s?.total_ram_mb || 0
  const usedRam = s?.used_ram_mb || 0
  const ramPct = totalRam > 0 ? Math.round((usedRam / totalRam) * 100) : 0
  const totalDisk = s?.total_disk_bytes || 0
  const usedDisk = s?.used_disk_bytes || 0
  const diskPct = totalDisk > 0 ? Math.round((usedDisk / totalDisk) * 100) : 0
  const onlineHosts = s?.online_hosts || 0
  const totalHosts = s?.total_hosts || 0
  const runningVms = s?.running_vms || 0
  const totalVms = s?.total_vms || 0
  const triggeredAlarms = alarms.filter(a => a.triggered && !a.acknowledged)
  const pending = drsRecommendations.filter(rec => rec?.status === 'pending')
  const pendingDrs = pending.length
  const recentEvents = events.slice(0, 8)
  const affected = new Set([
    ...pending.map(rec => rec.vm_id),
    ...recentEvents.filter(event => event.target_type === 'vm').map(event => event.target_id),
  ].filter((vm): vm is string => !!vm && !!holds.get(vm)?.close))

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap gap-3 justify-between items-center">
        <h1 id="cluster-overview" tabIndex={-1} className="text-2xl font-bold text-vmm-text">Cluster Overview</h1>
        {admin && <Link className="text-sm text-vmm-accent" to="/cluster/setup">Guided setup →</Link>}
      </div>
      {unavailable && <p role="alert" className="text-vmm-warning">Some cluster data is unavailable. Displayed values may be out of date. Retrying…</p>}
      {!s && !unavailable && <p role="status">Loading cluster inventory…</p>}
      {s && !s.total_hosts && <Card>
        <h2 className="font-semibold">No hosts registered</h2>
        <p className="text-sm text-vmm-text-dim mt-1">Virtual machines need an online host in a cluster.</p>
        {admin ? <div className="flex flex-wrap gap-4 mt-4 text-sm text-vmm-accent">
          <Link to="/cluster/setup">Set up a cluster</Link><Link to="/cluster/hosts/add">Add a host directly</Link>
        </div> : <p className="text-sm mt-2">Ask an administrator to connect a host.</p>}
      </Card>}

      {/* Top metrics */}
      {s && <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-3">
        <MetricCard label="Hosts" value={`${onlineHosts}/${totalHosts} Online`}
          subtitle={`${s?.maintenance_hosts || 0} maintenance, ${s?.offline_hosts || 0} offline`}
          icon={<Server size={18} />} progress={totalHosts > 0 ? Math.round((onlineHosts / totalHosts) * 100) : 0}
          color={onlineHosts === totalHosts ? 'accent' : 'warning'} />
        <MetricCard label="Virtual Machines" value={`${runningVms} Running`}
          subtitle={`${totalVms} total, ${s?.stopped_vms || 0} stopped`}
          icon={<Monitor size={18} />} progress={totalVms > 0 ? Math.round((runningVms / totalVms) * 100) : 0}
          color="accent" />
        <MetricCard label="Memory" value={totalRam ? `${ramPct}% Used` : '—'}
          subtitle={`${formatRam(usedRam)} / ${formatRam(totalRam)}`}
          icon={<Activity size={18} />} progress={ramPct}
          color={ramPct > 90 ? 'danger' : ramPct > 70 ? 'warning' : 'accent'} />
        <MetricCard label="Storage" value={totalDisk ? `${diskPct}% Used` : '—'}
          subtitle={`${formatBytes(usedDisk)} / ${formatBytes(totalDisk)}`}
          icon={<HardDrive size={18} />} progress={diskPct}
          color={diskPct > 90 ? 'danger' : diskPct > 70 ? 'warning' : 'accent'} />
      </div>}

      <details className="text-sm text-vmm-text-dim wrap-anywhere">
        <summary className="cursor-pointer text-vmm-accent">Live migration · CPU profile guidance</summary>
        <p className="mt-2">Live migration is not approved. Matching CPU model names do not prove compatibility.
          Open a running or paused VM and choose CPU profile diagnosis to check a destination. A DRS proposal can only be applied to a confirmed stopped VM.</p>
        <p className="mt-2">How to read a controller’s CPU profile report</p>
        <ul className="list-disc pl-5">
          <li><code>unavailable</code> · No verified source measurement.</li>
          <li><code>source_only</code> · Source measured. No target measurement was returned, so comparison is pending.</li>
          <li><code>incompatible</code> · The controller compared two measured profiles and found a mismatch.</li>
        </ul>
        <p>Without a profile report, compatibility is unknown.</p>
      </details>

      {operator && affected.size > 0 && <section aria-label="CoreSAN holds" className="space-y-2">
        {Array.from(affected, vm => <CloseNotice key={vm} vm={vm} focusId="cluster-overview" />)}
      </section>}

      {/* Warnings / Alerts */}
      {(triggeredAlarms.length > 0 || pendingDrs > 0) && (
        <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
          {triggeredAlarms.length > 0 && (
            <Card padding={false}>
              <div onClick={() => navigate('/operations/alarms')} className="p-4 cursor-pointer hover:bg-vmm-surface-hover rounded-lg">
                <div className="flex items-center gap-2 text-vmm-danger mb-2">
                  <AlertTriangle size={16} />
                  <span className="text-sm font-semibold">{triggeredAlarms.length} Active Alarms</span>
                </div>
                {triggeredAlarms.slice(0, 3).map(a => (
                  <div key={a.id} className="text-xs text-vmm-text-muted py-0.5">{a.name} ({a.severity})</div>
                ))}
              </div>
            </Card>
          )}
          {pendingDrs > 0 && (
            <Card padding={false}>
              <Link to="/cluster/drs" className="block p-4 cursor-pointer hover:bg-vmm-surface-hover rounded-lg">
                <div className="flex items-center gap-2 text-vmm-accent mb-2">
                  <Activity size={16} />
                  <span className="text-sm font-semibold">{pendingDrs} DRS Recommendations</span>
                </div>
                <div className="text-xs text-vmm-text-muted">Proposed moves only. Remote migration requires a confirmed stopped source. Check VM holds before applying.</div>
              </Link>
            </Card>
          )}
        </div>
      )}

      <div className="grid grid-cols-1 xl:grid-cols-[minmax(0,1.5fr)_minmax(0,1fr)] gap-5">
        {/* Hosts overview */}
        <div>
          <SectionLabel className="mb-2"><Link className="hover:text-vmm-accent" to="/cluster/hosts">Hosts →</Link></SectionLabel>
          <div className="space-y-2 mt-2">
            {!hosts.length && <p className="text-sm text-vmm-text-muted">No hosts to display.</p>}
            {hosts.map(host => {
              const hostRamPct = host.total_ram_mb > 0
                ? Math.round(((host.total_ram_mb - host.free_ram_mb) / host.total_ram_mb) * 100) : 0
              return (
                <Card key={host.id} padding={false}>
                  <Link to={`/cluster/hosts/${host.id}`}
                    className="p-3 flex items-center gap-3 cursor-pointer hover:bg-vmm-surface-hover rounded-lg">
                    <Circle size={6} className={
                      host.status === 'online' ? 'fill-vmm-success text-vmm-success' :
                      host.status === 'maintenance' ? 'fill-yellow-400 text-yellow-400' :
                      'fill-vmm-danger text-vmm-danger'
                    } />
                    <div className="flex-1 min-w-0">
                      <div className="text-sm font-medium text-vmm-text">{host.hostname}</div>
                      <div className="text-xs text-vmm-text-muted">{host.vm_count} VMs &bull; CPU {host.cpu_usage_pct.toFixed(0)}%</div>
                    </div>
                    <div className="w-24">
                      <div className="text-xs text-vmm-text-muted text-right mb-0.5">RAM {hostRamPct}%</div>
                      <div className="w-full bg-vmm-bg rounded-full h-1.5">
                        <div className={`h-1.5 rounded-full ${hostRamPct > 90 ? 'bg-vmm-danger' : 'bg-vmm-accent'}`}
                          style={{ width: `${hostRamPct}%` }} />
                      </div>
                    </div>
                  </Link>
                </Card>
              )
            })}
          </div>
        </div>

        {/* Recent events */}
        <div>
          <SectionLabel className="mb-2"><Link className="hover:text-vmm-accent" to="/operations/events">Recent Events →</Link></SectionLabel>
          <Card>
            <div className="divide-y divide-vmm-border">
              {recentEvents.length === 0 ? (
                <div className="text-xs text-vmm-text-muted py-6 text-center">No recent events</div>
              ) : recentEvents.map(event => (
                <div key={event.id} className="px-3 py-2">
                  <div className="flex items-start gap-2">
                    <Circle size={5} className={`mt-1.5 flex-shrink-0 ${
                      event.severity === 'critical' || event.severity === 'error' ? 'fill-vmm-danger text-vmm-danger' :
                      event.severity === 'warning' ? 'fill-yellow-400 text-yellow-400' :
                      'fill-vmm-accent text-vmm-accent'
                    }`} />
                    <div className="min-w-0">
                      <div className="text-xs text-vmm-text leading-relaxed">{event.message}</div>
                      <div className="text-xs text-vmm-text-muted mt-0.5">
                        {new Date(event.created_at).toLocaleTimeString()}
                      </div>
                    </div>
                  </div>
                </div>
              ))}
            </div>
          </Card>

          <div className="mt-4">
            <SectionLabel className="mb-2"><Link className="hover:text-vmm-accent" to="/cluster/datastores">Datastores →</Link></SectionLabel>
            <div className="space-y-2 mt-2">
              {!datastores.length && <p className="text-sm text-vmm-text-muted">No datastores to display.</p>}
              {datastores.map(ds => {
                const dsPct = ds.total_bytes > 0 ? Math.round(((ds.total_bytes - ds.free_bytes) / ds.total_bytes) * 100) : 0
                return (
                  <Card key={ds.id} padding={false}>
                    <div className="p-3">
                      <div className="flex items-center justify-between mb-1">
                        <Link to={`/cluster/datastores?id=${encodeURIComponent(ds.id)}`} className="text-sm font-medium hover:text-vmm-accent">{ds.name}</Link>
                        <span className="text-xs text-vmm-text-muted">{ds.store_type}</span>
                      </div>
                      <div className="w-full bg-vmm-bg rounded-full h-1.5">
                        <div className={`h-1.5 rounded-full ${dsPct > 90 ? 'bg-vmm-danger' : 'bg-vmm-accent'}`}
                          style={{ width: `${dsPct}%` }} />
                      </div>
                      <div className="text-xs text-vmm-text-muted mt-1">
                        {formatBytes(ds.total_bytes - ds.free_bytes)} / {formatBytes(ds.total_bytes)}
                      </div>
                    </div>
                  </Card>
                )
              })}
            </div>
          </div>
        </div>
      </div>

    </div>
  )
}
