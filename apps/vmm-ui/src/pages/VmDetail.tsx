import { VmDrsSettings } from '../components/DrsSettings'
import { CpuProfilePicker } from '../components/CpuProfile'
import ClusterIdentity from '../components/coresan/ClusterIdentity'
import PowerNotice from '../components/PowerNotice'
import { startFailure } from '../api/startFailure'
import { pathPart, volumeUuid } from '../api/coreSan'
import MigrationDiagnostics from '../components/MigrationDiagnostics'
import DeleteVmDialog from '../components/DeleteVmDialog'
import useAccess from '../hooks/useAccess'
import ColdMigration from '../components/ColdMigration'
import VmHaPolicy from '../components/VmHaPolicy'
import useInventoryRefresh from '../hooks/useInventoryRefresh'
import { useCallback, useEffect, useRef, useState } from 'react'
import { Link, useLocation, useNavigationType, useParams, useNavigate, useSearchParams } from 'react-router-dom'
import { Power, RefreshCw, Square, Cpu, MemoryStick, HardDrive, Camera, Clock, FileText, Minimize2, Keyboard, Trash2, ArrowRightLeft } from 'lucide-react'
import { useMobileLandscape } from '../hooks/useMobileLandscape'
import api from '../api/client'
import axios from 'axios'
import type { VmDetail as VmDetailType, AuditEntry } from '../api/types'
import StatusBadge from '../components/StatusBadge'
import Button from '../components/Button'
import Card from '../components/Card'
import SectionLabel from '../components/SectionLabel'
import SpecRow from '../components/SpecRow'
import ProgressBar from '../components/ProgressBar'
import TabBar from '../components/TabBar'
import ConsoleCanvas from '../components/ConsoleCanvas'
import ConsolePreview from '../components/ConsolePreview'
import ActivityCard from '../components/ActivityCard'
import OsIcon from '../components/OsIcon'
import { guestOsLabel, formatRam, formatBytes } from '../utils/format'
import { getActionLabel, getActionSeverity } from '../utils/auditLabels'
import { useVmStore } from '../stores/vmStore'
import { useClusterStore } from '../stores/clusterStore'

const holdLabels = {
  de: {
    writer: 'Migration prüfen · Wer hat die CoreSAN-Schreibrechte?',
    review: 'HA prüfen · Aktivierung unklar',
    close: 'HA prüfen · CoreSAN-Übergabe offen',
    both: 'HA prüfen · Aktivierung unklar und CoreSAN-Übergabe offen',
  },
  en: {
    writer: 'Check migration · Who has CoreSAN write access?',
    review: 'Check HA · Activation uncertain',
    close: 'Check HA · CoreSAN handover pending',
    both: 'Check HA · Activation uncertain and CoreSAN handover pending',
  },
}

const tabs = [
  { id: 'general', label: 'General' },
  { id: 'storage', label: 'Storage' },
  { id: 'network', label: 'Network' },
  { id: 'logs', label: 'Logs' },
]

export default function VmDetail() {
  const { operator, admin } = useAccess()
  const { id } = useParams<{ id: string }>()
  const navigate = useNavigate()
  const [vm, setVm] = useState<(VmDetailType & { inventoryProvided: boolean }) | null>(null)
  const [params, setParams] = useSearchParams()
  const location = useLocation()
  const navigation = useNavigationType()
  const volume = params.get('volume')
  const name = params.get('name')
  const volumeCluster = params.get('cluster_id')
  const backToVolume = volumeCluster && volumeCluster === vm?.cluster_id && volume && volumeUuid(volume) && name && pathPart(name)
    ? '/storage/coresan?' + new URLSearchParams({ cluster_id: volumeCluster, volume, name }) : null
  const [activities, setActivities] = useState<AuditEntry[]>([])
  const { startVm, stopVm, forceStopVm, deleteVm, writerHolds, haHolds } = useVmStore()
  const { backendMode, placementRevision, migrationHolds } = useClusterStore()
  const isCluster = backendMode === 'cluster'
  const requested = params.get('tab')
  const activeTab = requested && (tabs.some(tab => tab.id === requested) ||
    (isCluster && (requested === 'ha' || (operator && requested === 'migration'))))
    ? requested : volumeCluster && volume && name ? 'storage' : 'general'
  type Context = { key: string, target?: string | null, source?: string | null }
  // Source and destination hints belong only to the transition from a live HA check.
  const haContext: Context | undefined = navigation === 'PUSH' ? location.state?.haContext : undefined
  function setActiveTab(tab: string, manual = false, context?: Context) {
    if (manual && tab === activeTab) return
    const next = new URLSearchParams(params)
    next.set('tab', tab)
    setParams(next, { state: { manual, haContext: context } })
  }
  useEffect(() => {
    if (!vm?.id || (navigation !== 'POP' && location.state?.manual)) return
    const heading = activeTab === 'migration' ? 'migration-diagnosis' : activeTab === 'ha' ? 'ha-heading'
      : activeTab === 'logs' ? 'vm-activity' : activeTab === 'storage' ? 'vm-disks' : null
    if (heading) document.getElementById(heading)?.focus()
  }, [activeTab, location.key, location.state, navigation, vm?.id])
  const isMobileLandscape = useMobileLandscape()
  const [landscapeExitOverride, setLandscapeExitOverride] = useState(false)
  const [showDeleteConfirm, setShowDeleteConfirm] = useState(false)
  const [deleteError, setDeleteError] = useState<string | null>(null)
  const [deleting, setDeleting] = useState(false)
  const [showMigrateDialog, setShowMigrateDialog] = useState(false)
  const [powerError, setPowerError] = useState('')
  const [failedStart, setFailedStart] = useState(false)
  const [switching, setSwitching] = useState(false)
  const writerHeld = !!id && isCluster && writerHolds.has(id)
  const haHold = id && isCluster ? haHolds.get(id) : undefined
  const migrationHold = id && isCluster ? migrationHolds.get(id) : undefined
  const holdLanguage = navigator.language.startsWith('de') ? 'de' : 'en'
  const reviewLink = useRef<HTMLAnchorElement>(null)
  useEffect(() => {
    if (!showMigrateDialog && migrationHold) reviewLink.current?.focus()
  }, [showMigrateDialog, migrationHold])
  const held = writerHeld || !!haHold || !!migrationHold
  const labels = holdLabels[holdLanguage]
  const diagnosis = activeTab === 'migration' || activeTab === 'ha'
  // Keep the HA link to attached disks usable on touch devices in landscape.
  const showLandscapeConsole = !held && !diagnosis && !(isCluster && activeTab === 'storage') &&
    isMobileLandscape && !landscapeExitOverride && !showMigrateDialog && !showDeleteConfirm
  const load = useCallback(async () => {
    const { data } = await api.get(`/api/vms/${id}`)
    const detail = data.vm ? { ...data.vm, config: data.config || data.vm.config } : data
    if (!detail.config || detail.id !== id) throw new Error('Invalid machine response')
    setVm({ ...detail, disks: data.disks ?? [], inventoryProvided: data.disks !== undefined })
    api.get<AuditEntry[]>(`/api/system/activity?limit=50&target_id=${id}`)
      .then(({ data }) => setActivities(data.filter(entry => entry.target_id === id)))
      .catch(() => setActivities([]))
  }, [id])
  const state = useInventoryRefresh(load, 3000)
  const [expiredRefusal, setExpiredRefusal] = useState<string>()
  if (!vm) return state === 'error'
    ? <p role="alert">Cannot load this VM. Retrying… <Link className="text-vmm-accent" to="/machines/list">Return to machines</Link></p>
    : <p role="status">Loading machine…</p>

  const refusal = navigation === 'PUSH' && expiredRefusal !== location.key ? location.state?.proofRefusal : undefined
  const refusedTarget = state === 'ready' && refusal?.vm === vm.id && refusal.cluster === vm.cluster_id &&
    refusal.source === vm.host_id && typeof refusal.target === 'string' && refusal.target !== vm.host_id
    ? refusal.target : undefined
  // Returning to the original placement cannot restore an earlier rejection.
  if (refusal && state === 'ready' && !refusedTarget) setExpiredRefusal(location.key)
  const isRunning = vm.state === 'running'
  const isStopped = vm.state === 'stopped'
  const policyKey = JSON.stringify([vm.id, vm.cluster_id, vm.host_id, vm.config.disk_images, state === 'error', placementRevision])
  const pending = switching || state === 'error' || vm.state === 'starting' || vm.state === 'stopping'
  const power = async (action: (id: string) => Promise<void>) => {
    if (!id || switching) return
    setSwitching(true)
    setPowerError('')
    try {
      if (action === startVm) await startVm(id, isCluster)
      else await action(id)
      await load()
    } catch (e) {
      setFailedStart(action === startVm)
      setPowerError(action === startVm ? startFailure(e) : axios.isAxiosError(e) && e.response?.data?.error || 'Power operation could not be confirmed. Check permissions and machine state.')
    } finally { setSwitching(false) }
  }
  const handleStart = () => power(startVm)
  const handleStop = () => power(stopVm)
  const handleForceStop = () => power(forceStopVm)

  const handleDelete = async () => {
    setDeleting(true)
    setDeleteError(null)
    try {
      await deleteVm(vm.id)
      navigate('/machines/list')
    } catch (err) {
      setDeleteError(axios.isAxiosError(err) ? err.response?.data?.error || err.message : 'Failed to delete VM')
      setDeleting(false)
    }
  }

  const disks = Array.isArray(vm.disks) ? vm.disks : []
  const paths = Array.isArray(vm.config.disk_images) ? vm.config.disk_images : []
  const hasPath = (path: unknown): path is string => typeof path === 'string' && !!path.trim()
  const hasUsage = (disk: VmDetailType['disks'][number]) =>
    Number.isFinite(disk?.size_bytes) && disk.size_bytes > 0 && Number.isFinite(disk.used_bytes) && disk.used_bytes >= 0
  // The response order is not a slot number. Group exact paths once, retaining
  // all configured slots so a partial report cannot be assigned arbitrarily.
  const byPath = new Map<string, { slots: number[], reports: VmDetailType['disks'] }>()
  function entry(path: string) {
    const row = byPath.get(path) ?? { slots: [], reports: [] }
    byPath.set(path, row)
    return row
  }
  paths.forEach((path, slot) => {
    if (hasPath(path)) entry(path).slots.push(slot)
  })
  disks.forEach(disk => {
    if (hasPath(disk?.path)) entry(disk.path).reports.push(disk)
  })
  const rows = [...byPath]
  const missingPath = disks.some(disk => !hasPath(disk?.path))
  const incomplete = !Array.isArray(vm.disks) || !Array.isArray(vm.config.disk_images) ||
    paths.some(path => path !== '' && !hasPath(path)) || missingPath ||
    disks.some(disk => !hasUsage(disk)) ||
    // Matching counts cannot distinguish two measurements of the same path.
    (vm.inventoryProvided && rows.some(([, row]) => row.reports.length > 1 || row.slots.length !== row.reports.length))

  // Never present a partial inventory as the VM's total capacity.
  const totalDiskBytes = incomplete ? 0 : disks.reduce((sum, d) => sum + d.size_bytes, 0)
  const usedDiskBytes = incomplete ? 0 : disks.reduce((sum, d) => sum + d.used_bytes, 0)
  const diskPercent = totalDiskBytes > 0 ? Math.round((usedDiskBytes / totalDiskBytes) * 100) : 0

  // ── Mobile Landscape: Fullscreen Console Mode ──────────────────────────
  if (showLandscapeConsole && vm) {
    return (
      <div className="fixed inset-0 z-[100] bg-black flex">
        {powerError && <p role="alert" className="absolute left-14 bg-vmm-surface text-vmm-danger p-2">{powerError}</p>}
        {/* Left action bar */}
        <div className="w-12 bg-vmm-sidebar/90 flex flex-col items-center py-2 gap-2 border-r border-vmm-border/50 flex-shrink-0">
          {/* VM status dot */}
          <div className={`w-3 h-3 rounded-full mb-1 ${isRunning ? 'bg-vmm-success animate-pulse' : 'bg-vmm-danger'}`} />

          {/* Power controls */}
          {operator && (isStopped ? (
            <button aria-label="Power On" disabled={pending} onClick={handleStart} className="w-9 h-9 rounded-lg bg-vmm-success/20 flex items-center justify-center text-vmm-success active:bg-vmm-success/40">
              <Power size={16} />
            </button>
          ) : (
            <button disabled={pending} onClick={handleStop} className="w-9 h-9 rounded-lg bg-vmm-warning/20 flex items-center justify-center text-vmm-warning active:bg-vmm-warning/40">
              <Power size={16} />
            </button>
          ))}

          {operator && <button onClick={handleForceStop} disabled={isStopped || switching || state === 'error'}
            className="w-9 h-9 rounded-lg bg-vmm-danger/20 flex items-center justify-center text-vmm-danger active:bg-vmm-danger/40 disabled:opacity-30">
            <Square size={14} />
          </button>}

          <div className="flex-1" />

          {/* Ctrl+Alt+Del */}
          <button
            onClick={() => {
              const canvas = document.querySelector('canvas')
              if (canvas) canvas.dispatchEvent(new CustomEvent('ctrl-alt-del'))
            }}
            className="w-9 h-9 rounded-lg bg-vmm-surface/50 flex items-center justify-center text-vmm-text-muted active:bg-vmm-surface text-[8px] font-bold"
            title="Ctrl+Alt+Del"
          >
            <Keyboard size={14} />
          </button>

          {/* Exit landscape mode */}
          <button onClick={() => setLandscapeExitOverride(true)}
            className="w-9 h-9 rounded-lg bg-vmm-surface/50 flex items-center justify-center text-vmm-text-muted active:bg-vmm-surface">
            <Minimize2 size={14} />
          </button>
        </div>

        {/* Fullscreen console */}
        <div className="flex-1 flex items-center justify-center bg-black min-w-0">
          {isRunning ? (
            <ConsoleCanvas vmId={vm.id} />
          ) : (
            <div className="text-vmm-text-muted text-sm">VM state · {vm.state}</div>
          )}
        </div>
      </div>
    )
  }

  return (
    <div className="space-y-6">
      {state === 'error' && <p role="alert">Machine data may be out of date. Retrying…</p>}
      {powerError && <PowerNotice message={powerError} cluster={isCluster} vmId={failedStart ? vm.id : undefined}
        onLogs={() => {
          setActiveTab('logs')
        }} />}
      {isCluster && backToVolume && <Link className="text-sm text-vmm-accent wrap-anywhere" to={backToVolume} state={{ fromVolumeVm: vm.id }}>Return to CoreSAN · {name}<ClusterIdentity id={volumeCluster} /></Link>}
      {/* ── VM Header ─────────────────────────────────────────────── */}
      <div className="flex flex-col xl:flex-row xl:items-start xl:justify-between gap-3">
        <div className="flex items-center gap-3 sm:gap-4 min-w-0">
          <OsIcon guestOs={vm.config.guest_os} size={44} className="flex-shrink-0 sm:w-14 sm:h-14" />
          <div className="min-w-0">
            <div className="flex items-center gap-2 sm:gap-3 flex-wrap">
              <h1 className="text-lg sm:text-2xl font-bold text-vmm-text wrap-anywhere">{vm.name}</h1>
              {diagnosis && <span className="text-xs text-vmm-text-muted wrap-anywhere">VM ID · {vm.id}</span>}
              <StatusBadge state={vm.state} size="sm" />
            </div>
            <div className="flex items-center gap-2 text-xs sm:text-sm text-vmm-text-muted mt-0.5">
              <Clock size={12} /> Created {vm.created_at}
            </div>
          </div>
        </div>

        {operator && migrationHold && !showMigrateDialog && <div role="alert" lang={holdLanguage}
          className="min-w-0 text-sm wrap-anywhere text-vmm-warning">
          <p>{holdLanguage === 'de'
            ? `Migration für VM ${vm.id} von Host ${migrationHold.source} zu Host ${migrationHold.target} unbestätigt. Prüfen Sie beide Hosts. Keine Kopie starten und die Migration nicht wiederholen.`
            : `Migration of VM ${vm.id} from host ${migrationHold.source} to host ${migrationHold.target} is unconfirmed. Check both hosts. Do not start either copy or retry migration.`}</p>
          {activeTab !== 'migration' && <Link ref={reviewLink} className="block underline text-vmm-accent"
            to={'/vms/' + encodeURIComponent(vm.id) + '?tab=migration'}>
            {holdLanguage === 'de' ? 'Unbestätigte Migration prüfen' : 'Review unconfirmed migration'}
          </Link>}
        </div>}
        {/* Power controls */}
        {operator && writerHeld && !diagnosis && <Button variant="outline"
          lang={holdLanguage} className="min-w-0 max-w-full whitespace-normal wrap-anywhere" onClick={() => {
            setPowerError('')
            setActiveTab('migration')
          }}>{labels.writer}</Button>}
        {operator && haHold && !diagnosis && <Button variant="outline"
          lang={holdLanguage} className="min-w-0 max-w-full whitespace-normal wrap-anywhere" onClick={() => {
            setActiveTab('ha')
          }}>{haHold.review && haHold.close ? labels.both : haHold.review ? labels.review : labels.close}</Button>}
        {operator && !diagnosis && !held && <div className="flex items-center gap-2 flex-wrap">
          {isStopped ? (
            <Button variant="primary" size="sm" icon={<Power size={14} />} disabled={pending} onClick={handleStart}>Power On</Button>
          ) : (
            <Button variant="outline" size="sm" icon={<Power size={14} />} disabled={pending} onClick={handleStop}>Shutdown</Button>
          )}
          <Button variant="danger" size="icon" onClick={handleForceStop} title="Force Stop" disabled={isStopped || switching || state === 'error'}>
            <Square size={12} />
          </Button>
          {isStopped && <Button variant="outline" size="sm" onClick={() => navigate(`/vms/${vm.id}/settings`)}>Edit Settings</Button>}
          {isCluster && (
            <Button variant="outline" size="sm" icon={<ArrowRightLeft size={14} />} disabled={pending || !vm.host_id} onClick={() => setShowMigrateDialog(true)}>
              Cold migrate
            </Button>
          )}
          {isStopped && (
            <Button variant="danger" size="sm" icon={<Trash2 size={14} />} disabled={pending} onClick={() => setShowDeleteConfirm(true)}>
              Delete
            </Button>
          )}
        </div>}
      </div>

      {/* ── Tabs ──────────────────────────────────────────────────── */}
      <TabBar tabs={[
        tabs[0],
        ...(isCluster && operator ? [{ id: 'migration', label: 'Migration diagnosis' }] : []),
        ...tabs.slice(1),
        ...(isCluster ? [{ id: 'ha', label: admin ? 'HA policy' : 'HA information' }] : []),
      ]} active={activeTab} onChange={tab => setActiveTab(tab, true)} />

      {/* ── General Tab ────────────────────────────────────────────── */}
      {activeTab === 'general' && (
        <div className="grid grid-cols-1 lg:grid-cols-[1fr_300px] gap-6">
          <div className="space-y-6">
            {/* Console */}
            {isRunning ? (
              <ConsoleCanvas vmId={vm.id} />
            ) : (
              isStopped ? <ConsolePreview state="off" /> : <p className="text-sm text-vmm-text-dim">Console unavailable while the VM is {vm.state}.</p>
            )}

            {/* Recent Activity */}
            <div>
              <h2 className="text-base font-semibold text-vmm-text flex items-center gap-2 mb-3">
                <RefreshCw size={15} className="text-vmm-text-muted" /> Recent Activity
              </h2>
              <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                {activities.length > 0 ? activities.slice(0, 4).map((a) => (
                  <ActivityCard
                    key={a.id}
                    icon={a.action.includes('snapshot') ? <Camera size={16} /> : <RefreshCw size={16} />}
                    title={getActionLabel(a.action)}
                    subtitle={`${a.created_at}${a.details ? ` — ${a.details}` : ''}`}
                  />
                )) : (
                  <>
                    <ActivityCard icon={<RefreshCw size={16} />} title="No activity yet" subtitle="" />
                  </>
                )}
              </div>
            </div>
          </div>

          {/* Right column */}
          <div className="min-w-0 space-y-5">
            {isCluster && admin && !pending && vm.cluster_id && vm.id === id && (
              <VmDrsSettings key={JSON.stringify([vm.id, vm.cluster_id])} vm={vm.id} cluster={vm.cluster_id} />
            )}
            {isCluster && !pending && !showMigrateDialog && vm.host_id && (isRunning || vm.state === 'paused') &&
              <Card><CpuProfilePicker key={JSON.stringify([vm.id, vm.cluster_id, vm.host_id])} vm={vm} /></Card>}
            <Card>
              <SectionLabel className="mb-4">System Specifications</SectionLabel>
              <SpecRow icon={<OsIcon guestOs={vm.config.guest_os} size={20} />} label="OS" value={guestOsLabel(vm.config.guest_os)} />
              <SpecRow icon={<Cpu size={16} />} label="Processors" value={`${vm.config.cpu_cores} vCPUs`} />
              <SpecRow icon={<MemoryStick size={16} />} label="Memory" value={formatRam(vm.config.ram_mb)} />
              <div className="border-t border-vmm-border pt-3 mt-3">
                {totalDiskBytes > 0 ? <ProgressBar
                  label="Disk Usage"
                  detail={`${formatBytes(usedDiskBytes)} / ${formatBytes(totalDiskBytes)}`}
                  value={diskPercent}
                /> : <p className="text-sm text-vmm-text-muted" lang={holdLanguage}>
                  {holdLanguage === 'de' ? 'Datenträgerbelegung nicht verfügbar' : 'Disk usage unavailable'}
                </p>}
              </div>
            </Card>

          </div>
        </div>
      )}

      {/* ── Storage Tab ────────────────────────────────────────────── */}
      {activeTab === 'storage' && (
        <div className="space-y-4">
          <Card>
            <h3 id="vm-disks" tabIndex={-1} aria-describedby={incomplete ? 'disk-warning' : !disks.length ? 'disk-status' : undefined}
              className="mb-4 text-sm font-semibold">Attached Disks</h3>
            {incomplete && <p id="disk-warning" lang={holdLanguage} className="mb-3 text-sm text-vmm-warning">
              {holdLanguage === 'de'
                ? 'Datenträgerangaben unvollständig. Lassen Sie fehlende Pfade oder Größen prüfen. Die Liste bestätigt keine CoreSAN-Schreibrechte.'
                : 'Disk details are incomplete. Ask an administrator to check missing paths or sizes. This list does not confirm CoreSAN write access.'}
            </p>}
            {missingPath && <p className="text-sm" lang={holdLanguage}>
              {holdLanguage === 'de' ? 'Meldung ohne Pfad' : 'Report without a path'}
            </p>}
            {!incomplete && !disks.length && (
              <p id="disk-status" className="text-vmm-text-muted text-sm" lang={holdLanguage}>
                {rows.length
                  ? (holdLanguage === 'de' ? 'Datenträgergrößen nicht verfügbar' : 'Disk sizes unavailable')
                  : (holdLanguage === 'de' ? 'Keine Datenträger angeschlossen' : 'No disks attached')}
              </p>
            )}
            {rows.length > 0 && (
              <div className="space-y-3 text-sm wrap-anywhere" lang={holdLanguage}>
                <p className="text-vmm-text-muted">
                  {holdLanguage === 'de' ? 'Schreibgeschützte Ansicht' : 'Read-only view'}
                </p>
                {rows.map(([path, { slots, reports }]) => {
                  const de = holdLanguage === 'de'
                  const label = slots.length ? slots.map(slot => `Disk(${slot})`).join(', ')
                    : de ? 'Zusatzmeldung ohne konfigurierten Slot' : 'Additional report without a configured slot'
                  const disk = reports[0]
                  if (reports.length !== 1 || slots.length > 1 || !hasUsage(disk)) return (
                    <div key={path} className="space-y-1">
                      <p>{label}</p>
                      <p className="font-mono text-xs whitespace-pre-wrap">{path}</p>
                      {(incomplete || disks.length > 0) && <p className="text-vmm-text-muted">
                        {!reports.length ? (de ? 'Nur konfiguriert · Keine Nutzungsdaten' : 'Configuration only · No usage data')
                          : reports.length > 1 || slots.length > 1
                            ? (de ? 'Nutzung nicht eindeutig zuordenbar' : 'Usage cannot be assigned unambiguously')
                            : (de ? 'Nutzungsdaten fehlen' : 'Usage unavailable')}
                      </p>}
                    </div>
                  )
                  const pct = Math.round((disk.used_bytes / disk.size_bytes) * 100)
                  return (
                    <div key={path} className="bg-vmm-bg-alt rounded-lg p-4">
                      <div className="flex flex-wrap items-center justify-between gap-1 mb-2">
                        <div className="flex min-w-0 flex-wrap items-center gap-2 wrap-anywhere">
                          <HardDrive size={16} className="text-vmm-text-muted" />
                          <span className="text-sm font-semibold text-vmm-text">{label}</span>
                          <span className="text-xs text-vmm-text-muted font-mono">({disk.path.split('/').pop()})</span>
                        </div>
                        <span className="text-xs text-vmm-text-muted">{formatBytes(disk.size_bytes)}</span>
                      </div>
                      <ProgressBar
                        label="Used"
                        detail={`${formatBytes(disk.used_bytes)} / ${formatBytes(disk.size_bytes)}`}
                        value={pct}
                      />
                      <div className="text-xs text-vmm-text-muted mt-1 font-mono wrap-anywhere whitespace-pre-wrap">{disk.path}</div>
                    </div>
                  )
                })}
              </div>
            )}
          </Card>

          {vm.config.iso_image && (
            <Card>
              <SectionLabel className="mb-3">CD-ROM / ISO</SectionLabel>
              <div className="flex items-center gap-2 text-sm text-vmm-text">
                <FileText size={14} className="text-vmm-text-muted" />
                <span className="font-mono text-xs truncate">{vm.config.iso_image}</span>
              </div>
            </Card>
          )}
        </div>
      )}

      {/* ── Network Tab ────────────────────────────────────────────── */}
      {activeTab === 'network' && (
        <Card>
          <SectionLabel className="mb-4">Network Configuration</SectionLabel>
          <div className="space-y-2 text-sm">
            <div className="flex justify-between"><span className="text-vmm-text-muted">Enabled</span><span className="text-vmm-text">{vm.config.net_enabled ? 'Yes' : 'No'}</span></div>
            <div className="flex justify-between"><span className="text-vmm-text-muted">NIC Model</span><span className="text-vmm-text font-mono">{vm.config.nic_model}</span></div>
            <div className="flex justify-between"><span className="text-vmm-text-muted">Mode</span><span className="text-vmm-text">{vm.config.net_mode}</span></div>
            <div className="flex justify-between"><span className="text-vmm-text-muted">MAC Address</span><span className="text-vmm-text font-mono">{vm.config.mac_address || 'Auto'}</span></div>
            {vm.config.net_host_nic && (
              <div className="flex justify-between"><span className="text-vmm-text-muted">Host NIC</span><span className="text-vmm-text font-mono">{vm.config.net_host_nic}</span></div>
            )}
          </div>
        </Card>
      )}

      {operator && isCluster && activeTab === 'migration' && <MigrationDiagnostics vm={vm.id} refusedTarget={refusedTarget} currentHost={state === 'ready' ? vm.host_id : undefined}
        haTarget={haContext?.key === policyKey ? haContext.target : haContext?.target === undefined ? undefined : null}
        haSource={haContext?.key === policyKey ? haContext.source : haContext?.source === undefined ? undefined : null} />}
      {isCluster && activeTab === 'ha' && (admin ? <VmHaPolicy
        key={policyKey}
        vm={vm} stale={state === 'error'} onDiagnosis={(target, source) => {
          setActiveTab('migration', false, { key: policyKey, target, source })
        }} /> :
        <Card className="text-sm space-y-2">
          <h2 id="ha-heading" tabIndex={-1} aria-describedby={operator ? undefined : 'ha-reader-help'}
            className="font-semibold">High availability</h2>
          {operator ? <>
            <p>Inventory protection flag · {vm.ha_protected === true ? 'Enabled' : vm.ha_protected === false ? 'Disabled' : 'Unknown'}</p>
            <p>This flag cannot confirm recovery readiness. Ask an administrator to verify quorum, source isolation and exclusive access to each disk.</p>
            <Link className="text-vmm-accent" to={'/operations/tasks?vm=' + encodeURIComponent(vm.id)}>Recent VM tasks</Link>
          </> : <p id="ha-reader-help" lang={holdLanguage}>
            {holdLanguage === 'de'
              ? 'Die HA-Prüfung benötigt Administratorrechte für Cluster- und Speicherdaten. Öffnen Sie die Datenträgerliste und prüfen Sie die Pfade dieser VM. Die Liste ist schreibgeschützt und bestätigt keine Startfreigabe.'
              : 'HA checks require administrator access to cluster and storage data. Open the disk list to check this VM’s disk paths. This read-only list cannot confirm permission to start the VM.'}
          </p>}
          <Link className="block text-vmm-accent underline wrap-anywhere" lang={operator ? 'en' : holdLanguage}
            to={'/vms/' + encodeURIComponent(vm.id) + '?tab=storage'}>
            {!operator && holdLanguage === 'de' ? 'Angeschlossene Datenträger prüfen' : 'Review attached disks'}
          </Link>
        </Card>)}

      {/* ── Logs Tab ───────────────────────────────────────────────── */}
      {activeTab === 'logs' && (
        <Card>
          <h2 id="vm-activity" tabIndex={-1} className="mb-4 font-semibold">VM Activity Log</h2>
          {activities.length === 0 ? (
            <div className="text-vmm-text-muted text-sm py-8 text-center">No log entries</div>
          ) : (
            <div className="space-y-2">
              {activities.map((a) => {
                const sev = getActionSeverity(a.action)
                const sevCls = sev === 'danger' ? 'text-vmm-danger' : sev === 'warning' ? 'text-vmm-warning' : sev === 'success' ? 'text-vmm-success' : 'text-vmm-text'
                return (
                  <div key={a.id} className="flex flex-col sm:flex-row sm:items-start gap-1 sm:gap-3 text-sm py-2 border-b border-vmm-border last:border-0">
                    <span className="text-[10px] text-vmm-text-muted font-mono whitespace-nowrap">{a.created_at}</span>
                    <span className={sevCls}>{getActionLabel(a.action)}</span>
                    {a.details && <span className="text-vmm-text-muted">— {a.details}</span>}
                  </div>
                )
              })}
            </div>
          )}
        </Card>
      )}

      {showDeleteConfirm && <DeleteVmDialog vmId={vm.id} name={vm.name} busy={deleting} error={deleteError}
        onCancel={() => { setShowDeleteConfirm(false); setDeleteError(null) }} onDelete={handleDelete} />}

      {showMigrateDialog && operator && isCluster && <ColdMigration
        vm={vm} stale={state === 'error'} onClose={() => setShowMigrateDialog(false)} />}
    </div>
  )
}
