import { useAuthStore } from '../stores/authStore'
import useAccess from '../hooks/useAccess'
import ClusterIdentity from '../components/coresan/ClusterIdentity'
import VolumeScope from '../components/coresan/VolumeScope'
import Dialog from '../components/Dialog'
import { removalReceipt, adminVolumeUrl, pathPart, volumeUuid } from '../api/coreSan'
import VolumeMachines from '../components/coresan/VolumeMachines'
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react'
import { useLocation, useNavigationType, useNavigate, useSearchParams } from 'react-router-dom'
import { Boxes, Plus, Trash2, RefreshCw, Shield, Zap, WifiOff, HardDrive, Activity, Server, AlertTriangle, Disc, FolderOpen, Grid3x3, Pencil, X } from 'lucide-react'
import type { User, CoreSanVolume, CoreSanBackend, CoreSanPeer, CoreSanStatus, CoreSanBenchmarkMatrix, DiscoveredDisk } from '../api/types'
import { useClusterStore } from '../stores/clusterStore'
import Card from '../components/Card'
import SectionLabel from '../components/SectionLabel'
import SpecRow from '../components/SpecRow'
import Button from '../components/Button'
import ProgressBar from '../components/ProgressBar'
import ConfirmDialog from '../components/ConfirmDialog'
import VolumeBrowser from '../components/VolumeBrowser'
import { formatBytes } from '../utils/format'
import { Badge, fttLabels, fttColors, raidLabels, statusColors } from '../components/coresan/constants'
import CreateVolumeDialog from '../components/coresan/CreateVolumeDialog'
import AddHostDialog from '../components/coresan/AddHostDialog'
import ClaimDiskDialog from '../components/coresan/ClaimDiskDialog'
import AutoClaimDialog from '../components/coresan/AutoClaimDialog'
import SmartDetailDialog from '../components/coresan/SmartDetailDialog'
import CreateFileDiskDialog from '../components/coresan/CreateFileDiskDialog'
import EventFeed from '../components/EventFeed'

function removalMessage(result: ReturnType<typeof removalReceipt>, de: boolean) {
  if (typeof result === 'number') return de
    ? `Entfernte Replikatzuordnungen für dieses Volume: ${result}. Die Knotenpools bleiben erhalten.`
    : `Replica mappings removed for this volume: ${result}. Node pools are unchanged.`
  switch (result) {
    case 'registration':
      return de ? 'Entfernen abgelehnt. Die Host- oder Volume-Registrierung hat sich geändert.'
        : 'Removal rejected. The host or volume registration changed.'
    case 'coresan_replicas_pending':
      return de ? 'Replikate oder Reparaturen sind noch offen. Prüfen Sie deren Status.'
        : 'Replicas or repairs are pending. Check their status.'
    case 'coresan_ftt_insufficient':
      return de ? 'Es blieben zu wenige Kopien. Prüfen Sie die Replikate auf den anderen Knoten.'
        : 'Too few copies would remain. Check the replicas on the other nodes.'
    case 'coresan_no_replicas':
      return de ? 'Für diesen Knoten wurden keine Replikatzuordnungen gefunden. Das bestätigt keine frühere Entfernung.'
        : 'No replica mappings were found for this node. This does not confirm an earlier removal.'
    case 'coresan_removal_incomplete':
      return de ? 'Entfernung zurückgerollt. Lassen Sie die Replikatzuordnungen prüfen.'
        : 'Removal rolled back. Have the replica mappings checked.'
    default:
      return de ? 'Entfernen nicht bestätigt. Senden Sie den Auftrag nicht erneut.'
        : 'Removal unconfirmed. Do not send the request again.'
  }
}

function uniqueVolume(volumes: CoreSanVolume[], id: string | null, name: string | null) {
  if (!volumeUuid(id) || !pathPart(name)) return
  const matches = volumes.filter(v => v?.id === id || v?.name === name)
  if (matches.length === 1 && matches[0].id === id && matches[0].name === name) return matches[0]
}

// One navigation hint per signed-in user object. Recheck inventory on Back.
const guideOrigins = new WeakMap<User, {
  key: string, cluster: string, volume: string, host: string, disks: boolean
}>()

export default function StorageCoresan() {
  const [query] = useSearchParams()
  const { operator } = useAccess()
  // Discard pending dialogs and file selections when write access changes.
  return <VolumeScope>{clusterId => <VolumeInventory key={JSON.stringify([query.toString(), operator])}
    clusterId={clusterId} operator={operator} />}</VolumeScope>
}

function VolumeInventory({ clusterId, operator }: { clusterId: string, operator: boolean }) {
  const [query, setQuery] = useSearchParams()
  const de = navigator.language.startsWith('de')
  const navigate = useNavigate()
  const { backendMode, hosts, fetchHosts, fetchClusters } = useClusterStore()
  const isCluster = backendMode === 'cluster'

  const location = useLocation()
  const navigation = useNavigationType()
  const user = useAuthStore(state => state.user)
  const [guide] = useState(() => {
    const hint = operator && user && navigation === 'POP' && guideOrigins.get(user)
    if (hint && hint.key === location.key && hint.cluster === clusterId) return hint
  })
  const [guideMissing, setGuideMissing] = useState(false)
  const missingGuide = useRef<HTMLParagraphElement>(null)
  const restoreGuideFocus = useRef(false)
  const guideLink = useRef<HTMLAnchorElement>(null)
  const [unreadable, setUnreadable] = useState<string[]>([])
  const mixedStatus = unreadable.length > 0
  const [status, setStatus] = useState<CoreSanStatus | null>(null)
  const [volumes, setVolumes] = useState<CoreSanVolume[]>([])
  const [localSelection, setLocalSelection] = useState('')
  const requested = query.get('volume')
  const sel = isCluster ? uniqueVolume(volumes, requested, query.get('name')) : volumes.find(v => v.id === localSelection)
  const selectedVolume = sel?.id || ''
  const activeCheck = useRef<AbortController | null>(null)
  const [checkError, setCheckError] = useState('')
  const detail = useRef<HTMLHeadingElement>(null)
  useEffect(() => { if (requested && selectedVolume) detail.current?.focus() }, [requested, selectedVolume])
  const [backendRead, setBackendRead] = useState<{ volume: string, failed: boolean, complete: boolean }>()
  const [backendRevision, setBackendRevision] = useState(0)
  const backendToggle = useRef<HTMLButtonElement>(null)
  const [backends, setBackends] = useState<CoreSanBackend[]>([])
  const [peers, setPeers] = useState<CoreSanPeer[]>([])
  const [benchmarkMatrix, setBenchmarkMatrix] = useState<CoreSanBenchmarkMatrix | null>(null)
  const [disks, setDisks] = useState<DiscoveredDisk[]>([])
  const [loading, setLoading] = useState(true)
  const unavailable = useRef<HTMLParagraphElement>(null)
  useEffect(() => {
    // A role change removes the dialog and its opener. If the selected volume
    // cannot be restored, focus the reason unless the user has moved on.
    if (requested && !loading && !selectedVolume && document.activeElement === document.body) {
      unavailable.current?.focus()
    }
  }, [requested, loading, selectedVolume])
  const [sanAvailable, setSanAvailable] = useState(true)
  const [sanHealth, setSanHealth] = useState<{ hosts: { hostname: string; resyncing: boolean; is_leader: boolean; health: string; stale_chunks: number }[] } | null>(null)

  // Disk claim dialog
  const [claimDisk, setClaimDisk] = useState<DiscoveredDisk | null>(null)
  const [claimConfirm, setClaimConfirm] = useState(false)
  const [claimError, setClaimError] = useState('')
  const [resetDisk, setResetDisk] = useState<DiscoveredDisk | null>(null)
  const [browseVolume, setBrowseVolume] = useState<CoreSanVolume | null>(null)
  const [backendsExpanded, setBackendsExpanded] = useState(!!guide && !guide.disks)

  // Auto-claim dialog
  const [autoClaimOpen, setAutoClaimOpen] = useState(false)
  const [autoClaimSelected, setAutoClaimSelected] = useState<Set<string>>(new Set())
  const [autoClaimRunning, setAutoClaimRunning] = useState(false)
  const [autoClaimError, setAutoClaimError] = useState('')

  // Dialogs
  const [createVolumeOpen, setCreateVolumeOpen] = useState(false)
  const [deleteVolume, setDeleteVolume] = useState<CoreSanVolume | null>(null)
  const [deleteError, setDeleteError] = useState('')
  const [forceDeleteVolume, setForceDeleteVolume] = useState(false)
  const [deleteBackend, setDeleteBackend] = useState<CoreSanBackend | null>(null)

  // Repair
  const [repairRunning, setRepairRunning] = useState(false)
  const [repairResult, setRepairResult] = useState<{ repaired: number; remaining: number; errors: string[] } | null>(null)

  // Volume health
  const [volumeHealth, setVolumeHealth] = useState<{
    status: string
    summary: { total_files: number; protected_files: number; degraded_files: number; error_chunks: number }
    affected_files: { rel_path: string; protection_status: string }[]
    integrity_failures: { rel_path: string; chunk_index: number; checked_at: string }[]
  } | null>(null)
  const [healthLoading, setHealthLoading] = useState(false)

  const [removal, setRemoval] = useState<{ node: string, volume: string, result: ReturnType<typeof removalReceipt> }>()
  const rejected = isCluster && typeof removal?.result === 'string' && removal.result !== 'unknown'
  const [reviewed, setReviewed] = useState<CoreSanVolume>()
  const returning = useRef(false)
  const removalNotice = useRef<HTMLParagraphElement>(null)
  const removing = useRef(false)
  // A submitted request can finish after this keyed inventory has unmounted.
  const inventoryActive = useRef(false)
  useLayoutEffect(() => {
    inventoryActive.current = true
    return () => { inventoryActive.current = false }
  }, [])
  useLayoutEffect(() => {
    if (removal && (document.activeElement === document.body || document.activeElement?.getAttribute('title') === 'Remove Host'))
      removalNotice.current?.focus()
  }, [removal, sanAvailable])

  // SMART detail dialog
  const [smartDisk, setSmartDisk] = useState<DiscoveredDisk | null>(null)

  // Create file disk dialog
  const [createFileDiskOpen, setCreateFileDiskOpen] = useState(false)

  // Edit volume dialog
  const [editVolumeOpen, setEditVolumeOpen] = useState(false)
  const [editFtt, setEditFtt] = useState(0)
  const [editRaid, setEditRaid] = useState('stripe')
  const [editDedup, setEditDedup] = useState(false)
  const [editError, setEditError] = useState('')
  const [editSaving, setEditSaving] = useState(false)

  // Tab navigation
  const [activeTab, setActiveTab] = useState<'volumes' | 'disks' | 'performance'>(guide?.disks ? 'disks' : 'volumes')

  // Create volume form
  const [newVolName, setNewVolName] = useState('')
  const [newVolSizeGb, setNewVolSizeGb] = useState(10)
  const [newVolFtt, setNewVolFtt] = useState(1)
  const [newVolRaid, setNewVolRaid] = useState('stripe')
  const [reportingNodes, setReportingNodes] = useState(0)
  const [newVolProtocols, setNewVolProtocols] = useState<string[]>(['fuse'])
  const [newVolDedup, setNewVolDedup] = useState(false)
  const [newVolError, setNewVolError] = useState('')

  // Add host form
  const [addHostId, setAddHostId] = useState('')
  const statusWarning = useRef<HTMLParagraphElement>(null)
  const addHostOpener = useRef<HTMLButtonElement | null>(null)
  function closeAddHost() {
    setAddHostId('')
  }

  useLayoutEffect(() => {
    if (!addHostId) {
      addHostOpener.current?.focus()
      addHostOpener.current = null
      return
    }
    if (sanAvailable && !mixedStatus) return
    addHostOpener.current = null
    closeAddHost()
    // Both openers disappear with the dialog. Focus the reason before Retry.
    const reason = sanAvailable ? statusWarning : unavailable
    reason.current?.focus()
  }, [addHostId, mixedStatus, sanAvailable])

  // SAN API helpers
  const localSanBase = `${window.location.protocol}//${window.location.hostname}:7443`
  const sanApi = useCallback((path: string) => {
    if (!isCluster) return localSanBase + path
    if (path.startsWith('/api/volumes')) return adminVolumeUrl(path, clusterId)
    return path.replace(/^\/api\//, '/api/san/')
  }, [isCluster, localSanBase, clusterId])
  const sanHosts = isCluster ? hosts.filter(h => h.cluster_id === clusterId && h.san_enabled && h.san_address) : []

  const sanFetch = useCallback((url: string, init?: RequestInit) => {
    if (isCluster) {
      const token = localStorage.getItem('vmm_token')
      const headers = new Headers(init?.headers)
      if (token) headers.set('Authorization', `Bearer ${token}`)
      return fetch(url, { ...init, headers })
    }
    return fetch(url, init)
  }, [isCluster])

  // ── Data fetching ────────────────────────────────────────────

  useLayoutEffect(() => {
    if (returning.current && !removal) {
      returning.current = false
      backendToggle.current?.focus()
    }
  }, [removal])

  async function reloadInventory() {
    const request = ++currentRequest.current
    setReviewed(undefined)
    if (isCluster) {
      try {
        await fetchClusters()
        if (request !== currentRequest.current) return
        if (!useClusterStore.getState().clusters.some(c => c.id === clusterId)) throw Error()
      } catch {
        if (request !== currentRequest.current) return
        setSanAvailable(false)
        return
      }
    }
    const fresh = await refresh()
    // Automatic reads after a POST never authorize a return to selection.
    if (!rejected || !fresh || !removal) return
    const volume = uniqueVolume(fresh, requested, removal.volume)
    if (!volume) return
    setReviewed(volume)
    reloadBackends()
  }
  const currentRequest = useRef(0)
  const refresh = useCallback(async () => {
    const request = ++currentRequest.current
    try {
      if (isCluster) await fetchHosts()
      if (request !== currentRequest.current) return
      const [sRes, vRes, pRes] = await Promise.all([
        sanFetch(sanApi('/api/status')),
        sanFetch(sanApi('/api/volumes')),
        sanFetch(sanApi('/api/peers')),
      ])
      if (!sRes.ok || !vRes.ok) throw Error()
      const [statusData, vols, peersData] = await Promise.all([sRes.json(), vRes.json(), pRes.ok ? pRes.json() : []])
      if (request !== currentRequest.current) return
      const members = useClusterStore.getState().hosts.filter(h => h.cluster_id === clusterId)
      const node = isCluster
        ? statusData.find((s: { running: boolean, _host_id: string }) => s?.running && members.some(h => h.id === s._host_id))
        : statusData
      if (!node?.running || !Array.isArray(node.volumes) || !Array.isArray(vols)) throw Error()
      setCheckError('')
      setSanAvailable(true)
      setUnreadable(isCluster ? members.filter(h => statusData.some(
        (row: { running: boolean, _host_id: string }) => row?.running === false && row._host_id === h.id,
      )).map(h => h.hostname || h.id) : [])
      // Status is per host. Only count distinct nodes matching this cluster's registration.
      const reports: { running: boolean, node_id: string, _host_id: string }[] = isCluster ? statusData : []
      setReportingNodes(isCluster ? new Set(reports.filter(row => row?.running === true &&
        members.some(h => h.id === row._host_id && h.status === 'online' && h.san_enabled &&
          h.san_address && h.san_node_id?.trim() && h.san_node_id === row.node_id)
      ).map(row => row.node_id)).size : 1)
      setStatus(node)
      setVolumes(vols)
      setPeers(Array.isArray(peersData) ? peersData.filter(p => !isCluster ||
        (p?.node_id && members.some(h => h.san_node_id === p.node_id))) : [])
      if (!isCluster) setLocalSelection(current => current || vols[0]?.id || '')
      sanFetch(sanApi('/api/disks')).then(r => r.ok ? r.json() : []).then(rows => {
        if (request !== currentRequest.current) return
        setDisks(Array.isArray(rows) ? rows.filter(d => !isCluster || members.some(h => h.id === d?._host_id)) : [])
      }).catch(() => { if (request === currentRequest.current) setDisks([]) })
      if (isCluster) {
        sanFetch(sanApi('/api/health')).then(r => r.ok ? r.json() : null).then(setSanHealth).catch(() => {})
      }
      setLoading(false)
      if (pRes.ok && Array.isArray(peersData)) return vols as CoreSanVolume[]
    } catch {
      if (request !== currentRequest.current) return
      setSanAvailable(false)
      setLoading(false)
    }
  }, [isCluster, clusterId, fetchHosts, sanApi, sanFetch])

  useEffect(() => {
    void refresh()
    const requests = currentRequest
    return () => { ++requests.current }
  }, [refresh])

  useEffect(() => {
    if (!selectedVolume) return
    const controller = new AbortController()
    const { signal } = controller
    sanFetch(sanApi(`/api/volumes/${selectedVolume}/backends`), { signal })
      .then(response => {
        if (!response.ok) throw Error()
        const complete = response.status === 200 && response.headers.get('X-CoreVM-Inventory') === 'complete'
        return response.json().then(rows => ({ rows, complete }))
      }).then(({ rows, complete }) => {
        if (signal.aborted) return
        if (!Array.isArray(rows)) throw Error()
        const usable = rows.filter(row => [row?.id, row?.node_id, row?.path].every(
          value => typeof value === 'string' && value.trim()))
        setBackends(usable)
        setBackendRead({ volume: selectedVolume, complete, failed: usable.length !== rows.length ||
          (isCluster && usable.some(row => typeof row._host_id !== 'string' || !row._host_id.trim())) })
      }).catch(() => {
        if (signal.aborted) return
        setBackends([])
        setBackendRead({ volume: selectedVolume, complete: false, failed: true })
      })
    return () => controller.abort()
  }, [selectedVolume, sanApi, sanFetch, backendRevision, isCluster])

  useEffect(() => {
    if (!sanAvailable) return
    sanFetch(sanApi('/api/benchmark/matrix'))
      .then(r => r.json()).then(setBenchmarkMatrix).catch(() => {})
  }, [sanAvailable, sanApi, sanFetch])

  useLayoutEffect(() => () => activeCheck.current?.abort(), [selectedVolume, sanAvailable])

  // An open dialog can outlive a volume rename or replacement. Never retarget by name.
  async function verifySelection(cancel?: AbortSignal) {
    if (!operator || !sel) return false
    if (!isCluster) return true
    activeCheck.current?.abort()
    const check = new AbortController()
    activeCheck.current = check
    const signal = cancel ? AbortSignal.any([cancel, check.signal]) : check.signal
    try {
      const response = await sanFetch(sanApi('/api/volumes'), {
        cache: 'no-store', signal: AbortSignal.any([signal, AbortSignal.timeout(15000)]),
      })
      const current = response.ok ? await response.json() : null
      if (signal.aborted) return false
      if (Array.isArray(current) && uniqueVolume(current, sel.id, sel.name)) return true
    } catch {
      if (signal.aborted) return false
    }
    ++currentRequest.current
    setVolumes([])
    setBrowseVolume(null)
    setDeleteVolume(null)
    setForceDeleteVolume(false)
    setDeleteBackend(null)
    setEditVolumeOpen(false)
    setVolumeHealth(null)
    setRepairResult(null)
    setCheckError('No change sent. The CoreSAN volume name and UUID could not be verified. Refresh CoreSAN before retrying.')
    return false
  }

  // ── Handlers ─────────────────────────────────────────────────

  const handleCreateVolume = async () => {
    setNewVolError('')
    if (reportingNodes < newVolFtt + 1) return
    try {
      const resp = await sanFetch(sanApi('/api/volumes'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ name: newVolName, max_size_bytes: newVolSizeGb * 1024 * 1024 * 1024, ftt: newVolFtt, local_raid: newVolRaid, access_protocols: newVolProtocols, dedup: newVolDedup }),
      })
      if (!resp.ok) { setNewVolError(await resp.text() || 'Failed to create volume'); return }
    } catch {
      setNewVolError('Creation unconfirmed. Refresh CoreSAN and check the volume list before retrying.')
      return
    }
    setCreateVolumeOpen(false)
    setNewVolName('')
    setNewVolProtocols(['fuse'])
    setNewVolError('')
    refresh()
  }

  function reloadBackends() {
    setDeleteBackend(null)
    setBackendRead(undefined)
    setBackendRevision(n => n + 1)
  }


  const handleDeleteVolume = async () => {
    if (!deleteVolume || deleteVolume.id !== selectedVolume || !await verifySelection()) return
    const url = forceDeleteVolume
      ? sanApi(`/api/volumes/${deleteVolume.id}?force=true`)
      : sanApi(`/api/volumes/${deleteVolume.id}`)
    const signal = activeCheck.current?.signal
    try {
      const response = await sanFetch(url, { method: 'DELETE', signal })
      if (signal?.aborted) return
      if (!response.ok) {
        setDeleteError('Deletion rejected. Check permissions and confirm the volume is empty before retrying.')
        return
      }
    } catch {
      if (!signal?.aborted) setDeleteError('Deletion unconfirmed. Refresh CoreSAN before retrying.')
      return
    }
    setDeleteVolume(null)
    setForceDeleteVolume(false)
    if (selectedVolume === deleteVolume.id) {
      if (isCluster) return setQuery({ cluster_id: clusterId }, { replace: true })
      else setLocalSelection('')
    }
    refresh()
  }

  const handleRepair = async () => {
    if (!await verifySelection()) return
    setRepairRunning(true)
    setRepairResult(null)
    try {
      const resp = await sanFetch(sanApi(`/api/volumes/${selectedVolume}/repair`), { method: 'POST' })
      if (resp.ok) {
        const data = await resp.json()
        setRepairResult(data)
      }
    } catch { /* ignore */ }
    setRepairRunning(false)
    refresh()
  }

  const loadVolumeHealth = async (volId: string) => {
    setHealthLoading(true)
    try {
      const resp = await sanFetch(sanApi(`/api/volumes/${volId}/health`))
      if (resp.ok) {
        const report = await resp.json()
        setVolumeHealth(typeof report?.status === 'string' ? report : null)
      }
    } catch { /* ignore */ }
    setHealthLoading(false)
  }

  const handleRemoveHost = async (nodeId: string) => {
    if (!canRemove || !sel || removing.current || removal) return
    setReviewed(undefined)
    removing.current = true
    try {
      if (!await verifySelection()) return
      const resp = await sanFetch(sanApi(`/api/volumes/${selectedVolume}/remove-host`), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ node_id: nodeId }),
      })
      const result = removalReceipt(resp.status, await resp.json(), selectedVolume, nodeId)
      if (!inventoryActive.current) return
      setRemoval({ node: nodeId, volume: sel.name, result })
    } catch {
      if (!inventoryActive.current) return
      setRemoval({ node: nodeId, volume: sel.name, result: 'unknown' })
    } finally {
      removing.current = false
    }
    reloadBackends()
    refresh()
  }

  const openEditVolume = () => {
    if (!sel) return
    setEditFtt(sel.ftt)
    setEditRaid(sel.local_raid)
    setEditDedup(sel.dedup || false)
    setEditError('')
    setEditVolumeOpen(true)
  }

  const handleEditVolume = async () => {
    if (!sel) return
    setEditSaving(true)
    setEditError('')
    if (!await verifySelection()) { setEditSaving(false); return }
    try {
      const resp = await sanFetch(sanApi(`/api/volumes/${sel.id}`), {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ ftt: editFtt, local_raid: editRaid, dedup: editDedup }),
      })
      if (!resp.ok) {
        const data = await resp.text()
        setEditError(data || 'Failed to update volume')
        setEditSaving(false)
        return
      }
      setEditVolumeOpen(false)
      refresh()
    } catch (e) {
      setEditError(e instanceof Error ? e.message : 'Failed to update volume')
    }
    setEditSaving(false)
  }

  const handleDeleteBackend = async () => {
    if (!canRemove || !deleteBackend || deleteBackend.volume_id !== selectedVolume || !await verifySelection()) return
    await sanFetch(sanApi(`/api/volumes/${selectedVolume}/backends/${deleteBackend.id}`), {
      method: 'DELETE',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ host_id: deleteBackend._host_id || '' }),
    })
    reloadBackends()
    refresh()
  }

  const handleRunBenchmark = async () => {
    await sanFetch(sanApi('/api/benchmark/run'), { method: 'POST' })
    setTimeout(() => {
      sanFetch(sanApi('/api/benchmark/matrix'))
        .then(r => r.json()).then(setBenchmarkMatrix).catch(() => {})
    }, 3000)
  }

  const diskKey = (d: DiscoveredDisk) => d._host_id ? `${d._host_id}:${d.path}` : d.path

  const openAutoClaim = () => {
    const claimable = disks.filter(d => d.status === 'available' || d.status === 'has_data')
    const preSelected = new Set(claimable.filter(d => d.status === 'available').map(diskKey))
    setAutoClaimSelected(preSelected)
    setAutoClaimError('')
    setAutoClaimOpen(true)
  }

  const handleAutoClaim = async () => {
    if (autoClaimSelected.size === 0) return
    setAutoClaimRunning(true)
    setAutoClaimError('')
    const keys = Array.from(autoClaimSelected)
    let ok = 0, fail = 0
    for (const key of keys) {
      const disk = disks.find(d => diskKey(d) === key)
      if (!disk) { fail++; continue }
      const resp = await sanFetch(sanApi('/api/disks/claim'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ host_id: disk._host_id || '', device_path: disk.path, confirm_format: true }),
      })
      if (resp.ok) { ok++ } else { fail++ }
    }
    setAutoClaimRunning(false)
    if (fail > 0) { setAutoClaimError(`${ok} claimed, ${fail} failed`) } else { setAutoClaimOpen(false) }
    refresh()
  }

  const handleClaimDisk = async () => {
    setClaimError('')
    if (!claimDisk) return
    const resp = await sanFetch(sanApi('/api/disks/claim'), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        host_id: claimDisk._host_id || '',
        device_path: claimDisk.path,
        confirm_format: claimConfirm || claimDisk.status === 'available',
      }),
    })
    if (!resp.ok) { setClaimError(await resp.text() || 'Claim failed'); return }
    setClaimDisk(null)
    setClaimConfirm(false)
    refresh()
  }

  const handleResetDisk = async () => {
    if (!resetDisk) return
    const resp = await sanFetch(sanApi('/api/disks/reset'), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ host_id: resetDisk._host_id || '', device_path: resetDisk.path }),
    })
    if (!resp.ok) alert(await resp.text() || 'Reset failed')
    setResetDisk(null)
    refresh()
  }

  const handleReleaseDisk = async (disk: DiscoveredDisk) => {
    if (!confirm('Release this disk? Data will be drained to other backends.')) return
    await sanFetch(sanApi('/api/disks/release'), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ host_id: disk._host_id || '', device_path: disk.path }),
    })
    refresh()
  }

  // ── Derived state ────────────────────────────────────────────

  // Only the controller can confirm cluster coverage. backend_count describes a node pool.
  const awaitingBackends = isCluster && backendRead?.volume !== selectedVolume
  const uncertain = isCluster && (awaitingBackends || backendRead?.failed || !backendRead?.complete)
  const emptyPool = isCluster && !uncertain && !backends.length
  const canRemove = operator && !mixedStatus && !uncertain && !emptyPool
  const backendCount = awaitingBackends || (isCluster && backendRead?.failed && !backends.length)
    ? '—' : emptyPool ? (de ? '0 bestätigt' : '0 confirmed')
      : uncertain ? backends.length + (de ? ' gemeldet' : ' reported') : backends.length
  const backendHint = emptyPool
    ? (de ? 'Alle abgefragten CoreSAN-Hosts haben geantwortet. Ihre Speicherpools sind leer.'
      : 'All queried CoreSAN hosts responded. Their storage pools are empty.')
    : awaitingBackends
      ? (de ? 'Speicher wird abgefragt…' : 'Loading storage details…')
      : backendRead?.failed && !backends.length
        ? (de ? 'Speicherdaten nicht abrufbar.' : 'Storage details unavailable.')
        : (de ? 'Die Liste kann unvollständig sein. Prüfen Sie die Angaben auf den CoreSAN-Hosts.'
          : 'The list may be incomplete. Check the CoreSAN hosts for storage details.')
  const backendsByNode = backends.reduce<Record<string, CoreSanBackend[]>>((acc, b) => {
    if (!acc[b.node_id]) acc[b.node_id] = []
    acc[b.node_id].push(b)
    return acc
  }, Object.create(null))
  const canReturn = rejected && !!reviewed && reviewed === sel && canRemove &&
    Object.keys(backendsByNode).length >= 2
  const totalNodes = 1 + peers.length
  const onlineNodes = 1 + peers.filter(p => p.status === 'online').length
  const availableHosts = mixedStatus ? [] : hosts.filter(h => (!isCluster || h.cluster_id === clusterId) && h.status === 'online' && !h.san_enabled)

  const hostStillAvailable = guide && availableHosts.filter(h => h.id === guide.host).length === 1
  useEffect(() => {
    if (!guide || !user || loading || guideOrigins.get(user) !== guide) return
    guideOrigins.delete(user)
    if (!sanAvailable || guide.volume !== selectedVolume || (requested && !sel)) return
    if (document.activeElement !== document.body && document.activeElement !== detail.current) return
    if (mixedStatus) {
      statusWarning.current?.focus()
      return
    }
    const opener = document.getElementById('host-guide-opener')
    if (!(opener instanceof HTMLButtonElement) || !hostStillAvailable) {
      setGuideMissing(true)
      return
    }
    addHostOpener.current = opener
    restoreGuideFocus.current = true
    setAddHostId(guide.host)
  }, [guide, user, loading, sanAvailable, selectedVolume, requested, sel, mixedStatus, hostStillAvailable])

  useEffect(() => {
    if (guideMissing) missingGuide.current?.focus()
    else if (restoreGuideFocus.current && addHostId) {
      restoreGuideFocus.current = false
      guideLink.current?.focus()
    }
  }, [guideMissing, addHostId])

  function openAddHost(opener: HTMLButtonElement) {
    setGuideMissing(false)
    addHostOpener.current = opener
    setAddHostId(availableHosts[0].id)
  }

  // ── Render ───────────────────────────────────────────────────

  if (loading) {
    return <div className="p-6 text-vmm-text-dim">Loading CoreSAN status...</div>
  }

  const removed = typeof removal?.result === 'number'
  const notice = removal && <p ref={removalNotice} role={removed ? 'status' : 'alert'} tabIndex={-1}
    lang={de ? 'de' : 'en'} className={removed ? 'text-sm wrap-anywhere' : 'text-sm text-vmm-warning wrap-anywhere'}>
    <strong>{de ? 'Knoten' : 'Node'} <bdi>{removal.node}</bdi> · Volume <bdi>{removal.volume}</bdi></strong>
    {' · '}{removalMessage(removal.result, de)}
    {' '}{canReturn
      ? (de ? 'Inventar aktualisiert. Wählen Sie „Zur Knotenauswahl“, um die aktuellen Knoten zu prüfen.'
        : 'Inventory refreshed. Choose “Return to node selection” to review the current nodes.')
      : rejected && sanAvailable
        ? (de ? 'Aktualisieren Sie das Inventar mit „Refresh CoreSAN“. Nach vollständiger Prüfung können Sie zur Knotenauswahl zurückkehren.'
          : 'Use “Refresh CoreSAN” to reload the inventory. After a complete check you can return to node selection.')
        : (de ? 'Laden Sie das Inventar neu und prüfen Sie Cluster, Volume und Knoten. Bei Lesefehlern nichts entfernen.'
          : 'Reload the inventory and check the cluster, volume and node. Do not remove anything if the read fails.')}
  </p>

  if (!sanAvailable) {
    return (
      <div className="p-6 max-w-2xl mx-auto">
        <Card>
          <div className="flex flex-col items-center gap-4 py-8">
            <div className="w-16 h-16 rounded-2xl bg-vmm-danger/10 flex items-center justify-center">
              <WifiOff size={32} className="text-vmm-danger" />
            </div>
            <h2 className="text-lg font-bold text-vmm-text">CoreSAN Not Available</h2>
            <p ref={unavailable} tabIndex={-1} className="text-sm text-vmm-text-dim text-center max-w-md">
              Cannot reach CoreSAN. Check the service and access permissions before managing volumes.
            </p>
            {notice}
            <Button onClick={reloadInventory}>Retry</Button>
          </div>
        </Card>
      </div>
    )
  }

  const zeroCapacity = isCluster && volumes.length > 0 && volumes.every(v => v.backend_count === 0)
  const totalBytes = volumes.reduce((sum, v) => sum + v.total_bytes, 0)
  const freeBytes = volumes.reduce((sum, v) => sum + v.free_bytes, 0)
  const usedBytes = totalBytes - freeBytes
  const usedPct = totalBytes > 0 ? (usedBytes / totalBytes) * 100 : 0

  return (
    <div className="sm:p-6 space-y-6 max-w-7xl wrap-anywhere">
      {notice}
      {mixedStatus && <p ref={statusWarning} tabIndex={-1} role="status" lang={de ? 'de' : 'en'} className="text-sm text-vmm-warning wrap-anywhere">
        {de ? `CoreSAN-Zähler für ${unreadable.join(', ')} sind nicht lesbar. Das bedeutet keinen leeren Speicherpool. Prüfen Sie die Knoten und wählen Sie „Refresh CoreSAN“, bevor Sie Hosts ändern.`
          : `Cannot read CoreSAN counters for ${unreadable.join(', ')}. This does not imply an empty storage pool. Check the nodes and select “Refresh CoreSAN” before changing hosts.`}
      </p>}
      {guideMissing && <p ref={missingGuide} role="alert" tabIndex={-1} lang={de ? 'de' : 'en'}>
        {de ? 'Der vorherige Host steht für diese Prüfung nicht mehr zur Auswahl. Prüfen Sie die Hostliste.'
          : 'The previous host is no longer available for this check. Review the host list.'}
      </p>}
      {/* Header */}
      <div className="flex flex-wrap gap-2 items-center justify-between">
        <div className="flex items-center gap-3">
          <div className="w-10 h-10 rounded-xl bg-vmm-accent/10 flex items-center justify-center">
            <Boxes size={22} className="text-vmm-accent" />
          </div>
          <div>
            <h1 className="text-lg font-bold text-vmm-text">CoreSAN</h1>
            <p className="text-xs text-vmm-text-muted">Software-Defined Storage</p>
          </div>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <Button variant="ghost" aria-label="Refresh CoreSAN" onClick={reloadInventory}><RefreshCw size={14} /></Button>
          {canReturn && <Button variant="outline" lang={de ? 'de' : 'en'} onClick={() => {
            returning.current = true
            setActiveTab('volumes')
            setBackendsExpanded(true)
            setReviewed(undefined)
            setRemoval(undefined)
          }}>{de ? 'Zur Knotenauswahl' : 'Return to node selection'}</Button>}
          {operator && <Button variant="outline" onClick={openAutoClaim} disabled={!sanAvailable}>
            <Disc size={14} /> Auto-Claim
          </Button>}
          {operator && <Button variant="primary" onClick={() => setCreateVolumeOpen(true)} disabled={!sanAvailable}>
            <Plus size={14} /> New Volume
          </Button>}
        </div>
      </div>

      {/* Cluster Health Banner */}
      {(() => {
        const q = status?.quorum_status || 'unknown'
        const degradedVolumes = volumes.filter(v => v.status === 'degraded').length
        const offlineVolumes = volumes.filter(v => v.status === 'offline').length
        const totalStaleChunks = (status?.volumes || []).reduce((sum, v) => sum + (v.stale_chunks || 0), 0)
        const totalDegradedFiles = (status?.volumes || []).reduce((sum, v) => sum + (v.degraded_files || 0), 0)
        const isResyncing = totalStaleChunks > 0
        const hasProblem = q === 'fenced' || q === 'degraded' || degradedVolumes > 0 || offlineVolumes > 0 || onlineNodes < totalNodes || isResyncing || totalDegradedFiles > 0
        const isCritical = q === 'fenced' || offlineVolumes > 0

        if (hasProblem) {
          return (
            <div className={`flex items-center gap-3 px-4 py-3 rounded-lg border ${
              isCritical
                ? 'bg-vmm-danger/10 border-vmm-danger/30 text-vmm-danger'
                : isResyncing && !degradedVolumes && onlineNodes >= totalNodes
                  ? 'bg-vmm-accent/10 border-vmm-accent/30 text-vmm-accent'
                  : 'bg-vmm-warning/10 border-vmm-warning/30 text-vmm-warning'
            }`}>
              {isResyncing && !isCritical && !degradedVolumes
                ? <RefreshCw size={18} className="shrink-0 animate-spin" />
                : <AlertTriangle size={18} className="shrink-0" />}
              <div className="flex-1 text-sm">
                {q === 'fenced' && <strong>FENCED — </strong>}
                {q === 'degraded' && <strong>DEGRADED — </strong>}
                {isResyncing && !isCritical && <strong>RESYNCING — </strong>}
                {onlineNodes < totalNodes && `${totalNodes - onlineNodes} of ${totalNodes} node${totalNodes > 1 ? 's' : ''} offline. `}
                {degradedVolumes > 0 && `${degradedVolumes} volume${degradedVolumes > 1 ? 's' : ''} degraded. `}
                {offlineVolumes > 0 && `${offlineVolumes} volume${offlineVolumes > 1 ? 's' : ''} offline. `}
                {totalDegradedFiles > 0 && `${totalDegradedFiles} file${totalDegradedFiles > 1 ? 's' : ''} with reduced protection. `}
                {isResyncing && `${totalStaleChunks} chunk${totalStaleChunks > 1 ? 's' : ''} syncing. `}
                {q === 'fenced' && 'Writes are blocked — restore quorum to resume operations.'}
                {q === 'degraded' && onlineNodes >= totalNodes && 'Cluster is operating with reduced redundancy.'}
                {isResyncing && !isCritical && !degradedVolumes && 'Data is being redistributed across nodes.'}
              </div>
            </div>
          )
        }
        return null
      })()}

      {/* Status Overview */}
      <div className="grid grid-cols-2 md:grid-cols-5 gap-4">
        <Card>
          <div className="text-xs text-vmm-text-muted mb-1">Cluster Status</div>
          <div className={`text-lg font-bold capitalize ${
            status?.quorum_status === 'healthy' ? 'text-vmm-success' :
            status?.quorum_status === 'degraded' ? 'text-vmm-warning' :
            status?.quorum_status === 'fenced' ? 'text-vmm-danger' :
            'text-vmm-text'
          }`}>{status?.quorum_status || '—'}</div>
          <div className="text-xs text-vmm-text-muted mt-1">
            {status?.is_leader ? 'Leader' : 'Follower'}
          </div>
        </Card>
        <Card>
          <div className="text-xs text-vmm-text-muted mb-1">{mixedStatus || zeroCapacity
            ? (de ? 'Nutzbare Kapazität am meldenden Knoten' : 'Usable capacity on the reporting node')
            : 'Total Capacity'}</div>
          <div className="text-lg font-bold text-vmm-text">{mixedStatus || zeroCapacity && (totalBytes !== 0 || freeBytes !== 0) ? '—' : formatBytes(totalBytes)}</div>
          {!mixedStatus && !zeroCapacity && <ProgressBar value={usedPct} detail={`${formatBytes(usedBytes)} used`}
            color={usedPct > 80 ? 'bg-vmm-danger' : usedPct > 60 ? 'bg-vmm-warning' : 'bg-vmm-accent'} />}
        </Card>
        <Card>
          <div className="text-xs text-vmm-text-muted mb-1">Volumes</div>
          <div className="text-lg font-bold text-vmm-text">{volumes.length}</div>
          <div className="text-xs text-vmm-text-muted mt-1">{volumes.filter(v => v.status === 'online').length} online</div>
        </Card>
        <Card>
          <div className="text-xs text-vmm-text-muted mb-1">Nodes</div>
          <div className={`text-lg font-bold ${onlineNodes < totalNodes ? 'text-vmm-warning' : 'text-vmm-text'}`}>
            {mixedStatus ? '—' : `${onlineNodes}/${totalNodes}`}
          </div>
          <div className="text-xs text-vmm-text-muted mt-1">
            {status?.claimed_disks || 0} disks claimed
          </div>
        </Card>
        <Card>
          <div className="text-xs text-vmm-text-muted mb-1">This Node</div>
          <div className="text-sm font-bold text-vmm-text truncate">{status?.hostname}</div>
          <div className="text-xs text-vmm-text-muted mt-1 font-mono">{status?.node_id?.slice(0, 8)}...</div>
        </Card>
      </div>

      {/* Tab Navigation */}
      <div className="flex flex-wrap items-center gap-1 border-b border-vmm-border">
        {([
          { key: 'volumes' as const, label: 'Volumes', icon: Boxes },
          { key: 'disks' as const, label: 'Disks & Nodes', icon: HardDrive },
          { key: 'performance' as const, label: 'Performance', icon: Activity },
        ]).map(tab => (
          <button key={tab.key} onClick={() => setActiveTab(tab.key)}
            className={`flex items-center gap-2 px-4 py-2.5 text-sm font-medium transition-colors border-b-2 -mb-px cursor-pointer ${
              activeTab === tab.key
                ? 'border-vmm-accent text-vmm-accent'
                : 'border-transparent text-vmm-text-muted hover:text-vmm-text hover:border-vmm-border'
            }`}>
            <tab.icon size={14} /> {tab.label}
          </button>
        ))}
      </div>

      {/* ── Tab: Disks & Nodes ──────────────────────────────────── */}
      {activeTab === 'disks' && <>

      {/* Virtual Disk Creation */}
      <div className="flex justify-end">
        {operator && <Button variant="outline" onClick={() => setCreateFileDiskOpen(true)} disabled={!sanAvailable}>
          <Plus size={14} /> Create Virtual Disk
        </Button>}
      </div>

      {/* Physical Disks */}
      {disks.length > 0 && (
        <Card>
          <div className="flex items-center justify-between mb-3">
            <SectionLabel>Physical Disks</SectionLabel>
            <span className="text-xs text-vmm-text-muted">
              {disks.filter(d => d.status === 'available' || d.status === 'has_data').length} available,{' '}
              {disks.filter(d => d.status === 'claimed').length} claimed
            </span>
          </div>
          <div className="overflow-x-auto">
            <table className="w-full text-xs">
              <thead>
                <tr className="border-b border-vmm-border">
                  {isCluster && <th className="text-left py-2 px-2 text-vmm-text-muted">Host</th>}
                  <th className="text-left py-2 px-2 text-vmm-text-muted">Device</th>
                  <th className="text-left py-2 px-2 text-vmm-text-muted">Size</th>
                  <th className="text-left py-2 px-2 text-vmm-text-muted">Model</th>
                  <th className="text-left py-2 px-2 text-vmm-text-muted">Health</th>
                  <th className="text-left py-2 px-2 text-vmm-text-muted">Temp</th>
                  <th className="text-left py-2 px-2 text-vmm-text-muted">Hours</th>
                  <th className="text-left py-2 px-2 text-vmm-text-muted">Status</th>
                  <th className="text-right py-2 px-2 text-vmm-text-muted">Actions</th>
                </tr>
              </thead>
              <tbody>
                {disks.map(d => (
                  <tr key={diskKey(d)} className="border-b border-vmm-border/50">
                    {isCluster && <td className="py-2 px-2 text-vmm-text-dim text-xs">{d._host_name || '—'}</td>}
                    <td className="py-2 px-2 text-vmm-text font-mono flex items-center gap-2">
                      <Disc size={13} className={d.status === 'claimed' ? 'text-vmm-accent' : 'text-vmm-text-muted'} />
                      {d.path}
                    </td>
                    <td className="py-2 px-2 text-vmm-text">{formatBytes(d.size_bytes)}</td>
                    <td className="py-2 px-2 text-vmm-text-dim">{d.model || '—'}</td>
                    {/* SMART Health */}
                    <td className="py-2 px-2">
                      {!d.smart ? (
                        <span className="text-vmm-text-muted">—</span>
                      ) : !d.smart.supported ? (
                        <span className="text-vmm-warning text-[10px] font-medium cursor-help" title="This disk does not support S.M.A.R.T. — proactive failure detection unavailable">
                          No SMART
                        </span>
                      ) : d.smart.health_passed === false ? (
                        <button onClick={() => { setSmartDisk(d) }}
                          className="text-vmm-danger font-bold text-[10px] cursor-pointer hover:underline">FAILED</button>
                      ) : d.smart.reallocated_sectors && d.smart.reallocated_sectors > 0 ? (
                        <button onClick={() => { setSmartDisk(d) }}
                          className="text-vmm-warning font-medium text-[10px] cursor-pointer hover:underline">Warning</button>
                      ) : (
                        <button onClick={() => { setSmartDisk(d) }}
                          className="text-vmm-success text-[10px] cursor-pointer hover:underline">OK</button>
                      )}
                    </td>
                    {/* Temperature */}
                    <td className="py-2 px-2">
                      {d.smart?.supported && d.smart?.temperature_celsius != null ? (
                        <span className={d.smart.temperature_celsius > 55 ? 'text-vmm-warning font-medium' : d.smart.temperature_celsius > 65 ? 'text-vmm-danger font-bold' : 'text-vmm-text'}>
                          {d.smart.temperature_celsius}&deg;C
                        </span>
                      ) : <span className="text-vmm-text-muted">—</span>}
                    </td>
                    {/* Power-On Hours */}
                    <td className="py-2 px-2 text-vmm-text-dim">
                      {d.smart?.supported && d.smart?.power_on_hours != null
                        ? `${Math.round(d.smart.power_on_hours / 24)}d`
                        : '—'}
                    </td>
                    <td className="py-2 px-2">
                      <Badge label={d.status.replace('_', ' ')} color={
                        d.status === 'available' ? statusColors.online :
                        d.status === 'claimed' ? 'bg-vmm-accent/20 text-vmm-accent border-vmm-accent/30' :
                        d.status === 'has_data' ? statusColors.degraded :
                        statusColors.offline
                      } />
                    </td>
                    <td className="py-2 px-2 text-right">
                      {operator && (d.status === 'available' || d.status === 'has_data') && volumes.length > 0 && (
                        <button onClick={() => { setClaimDisk(d); setClaimConfirm(d.status === 'available'); setClaimError('') }}
                          className="px-2 py-1 text-[10px] font-bold text-vmm-accent hover:bg-vmm-accent/10 rounded transition-colors cursor-pointer">
                          CLAIM
                        </button>
                      )}
                      {operator && d.status === 'has_data' && (
                        <button onClick={() => setResetDisk(d)}
                          className="px-2 py-1 text-[10px] font-bold text-vmm-warning hover:bg-vmm-warning/10 rounded transition-colors cursor-pointer ml-1">
                          RESET
                        </button>
                      )}
                      {operator && d.status === 'claimed' && (
                        <button onClick={() => handleReleaseDisk(d)}
                          className="px-2 py-1 text-[10px] font-bold text-vmm-danger hover:bg-vmm-danger/10 rounded transition-colors cursor-pointer">
                          RELEASE
                        </button>
                      )}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </Card>
      )}

      {/* Participating Nodes */}
      <Card>
        <div className="flex items-center justify-between mb-3">
          <SectionLabel>Participating Nodes</SectionLabel>
          {operator && isCluster && availableHosts.length > 0 && (
            <Button variant="primary" id="host-guide-opener" onClick={event => openAddHost(event.currentTarget)}>
              <Plus size={13} /> {de ? 'CoreSAN-Aufnahme prüfen' : 'Check CoreSAN setup'}
            </Button>
          )}
        </div>
        <div className="space-y-2">
          <div className="flex items-center gap-3 p-3 rounded-lg bg-vmm-bg/50 border border-vmm-border">
            <Server size={16} className="text-vmm-success shrink-0" />
            <div className="flex-1">
              <div className="flex items-center gap-2">
                <span className="text-sm font-medium text-vmm-text">{status?.hostname}</span>
                <Badge label="online" color={statusColors.online} />
                {status?.is_leader && <Badge label="leader" color="bg-vmm-accent/20 text-vmm-accent border-vmm-accent/30" />}
                <span className="text-[10px] text-vmm-text-muted">(this node)</span>
              </div>
              <div className="text-xs text-vmm-text-muted font-mono">{status?.node_id?.slice(0, 12)}...</div>
            </div>
            <div className="text-right">
              <div className="text-xs text-vmm-text-muted">
                {backendsByNode[status?.node_id || '']?.length ?? (isCluster ? '—' : 0)} backends
              </div>
              {(status?.volumes || []).some(v => v.stale_chunks > 0) && (
                <div className="flex items-center gap-1 text-[10px] text-vmm-accent mt-0.5">
                  <RefreshCw size={10} className="animate-spin" /> resyncing
                </div>
              )}
            </div>
          </div>
          {peers.map(p => {
            const hostHealth = sanHealth?.hosts?.find(h => h.hostname === p.hostname)
            const peerResyncing = hostHealth?.resyncing
            const peerIsLeader = hostHealth?.is_leader
            return (
            <div key={p.node_id} className="flex items-center gap-3 p-3 rounded-lg bg-vmm-bg/50 border border-vmm-border">
              <Server size={16} className={p.status === 'online' ? 'text-vmm-success' : 'text-vmm-danger'} />
              <div className="flex-1">
                <div className="flex items-center gap-2">
                  <span className="text-sm font-medium text-vmm-text">{p.hostname}</span>
                  <Badge label={p.status} color={statusColors[p.status] || statusColors.offline} />
                  {peerIsLeader && <Badge label="leader" color="bg-vmm-accent/20 text-vmm-accent border-vmm-accent/30" />}
                  {hostHealth?.health === 'degraded' && <Badge label="degraded" color={statusColors.degraded} />}
                </div>
                <div className="text-xs text-vmm-text-muted">{p.address}</div>
              </div>
              <div className="text-right">
                <div className="text-xs text-vmm-text-muted">
                  {backendsByNode[p.node_id]?.length ?? (isCluster ? '—' : 0)} backends
                </div>
                {peerResyncing && (
                  <div className="flex items-center gap-1 text-[10px] text-vmm-accent mt-0.5">
                    <RefreshCw size={10} className="animate-spin" /> {hostHealth?.stale_chunks || 0} chunks
                  </div>
                )}
                {p.last_heartbeat && (
                  <div className="text-[10px] text-vmm-text-muted mt-0.5">{new Date(p.last_heartbeat).toLocaleTimeString()}</div>
                )}
              </div>
            </div>
            )
          })}
          {!mixedStatus && peers.length === 0 && (
            <p className="text-xs text-vmm-text-muted py-2 px-3">
              {operator ? <>Single-node mode — {isCluster ? 'add cluster hosts above for redundancy.' : 'add peers for redundancy.'}</>
                : <span lang={de ? 'de' : 'en'}>{de ? 'Nur ein Knoten. Lassen Sie die Redundanz prüfen.' : 'Single node. Ask an administrator to check redundancy.'}</span>}
            </p>
          )}
        </div>
      </Card>

      </>}

      {/* ── Tab: Performance ───────────────────────────────────── */}
      {activeTab === 'performance' && <>

      {/* Benchmark Summary */}
      {status?.benchmark_summary && (
        <Card>
          <div className="flex items-center justify-between mb-3">
            <SectionLabel>Network Performance</SectionLabel>
            {operator && <Button variant="ghost" onClick={handleRunBenchmark}><Activity size={13} /> Run Benchmark</Button>}
          </div>
          <div className="grid grid-cols-3 gap-4">
            <SpecRow label="Avg Bandwidth" value={`${status.benchmark_summary.avg_bandwidth_mbps.toFixed(0)} Mbit/s`} />
            <SpecRow label="Avg Latency" value={`${status.benchmark_summary.avg_latency_us.toFixed(0)} μs`} />
            <SpecRow label="Worst Peer" value={status.benchmark_summary.worst_peer?.slice(0, 8) || 'N/A'} />
          </div>
        </Card>
      )}

      </>}

      {/* ── Tab: Volumes ───────────────────────────────────────── */}
      {activeTab === 'volumes' && <>

      {checkError && <p role="alert" className="text-vmm-warning">{checkError}</p>}
      {/* Volume List */}
      <div>
        <SectionLabel>Volumes</SectionLabel>
        <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4 gap-3 mt-3">
          {checkError ? null : volumes.length === 0 ? (
            <Card><p className="text-sm text-vmm-text-dim text-center py-4">{mixedStatus ? (de ? 'Keine Volumes gemeldet' : 'No volumes reported') : 'No volumes yet'}</p></Card>
          ) : volumes.map(vol => {
            const volUsed = vol.total_bytes - vol.free_bytes
            const volPct = vol.total_bytes > 0 ? (volUsed / vol.total_bytes) * 100 : 0
            const effectiveCapacity = vol.ftt === 0 ? vol.total_bytes : Math.floor(vol.total_bytes / (vol.ftt + 1))
            const needsWarning = vol.backend_count === 0
            return (
              <Card key={vol.id} className={`cursor-pointer transition-all ${selectedVolume === vol.id ? 'ring-1 ring-vmm-accent' : 'hover:border-vmm-accent/30'}`}
                padding={false}>
                <button type="button" className="p-4 w-full text-left" aria-label={'Select volume ' + vol.name + ' ' + vol.id}
                  aria-pressed={selectedVolume === vol.id}
                  onClick={() => isCluster ? setQuery({ cluster_id: clusterId, volume: vol.id, name: vol.name }) : setLocalSelection(vol.id)}>
                  <div className="flex flex-wrap items-center justify-between mb-2">
                    <span className="min-w-0 wrap-anywhere text-sm font-bold text-vmm-text">{vol.name}</span>
                    <div className="flex items-center gap-1.5">
                      <Badge label={vol.status} color={statusColors[vol.status] || statusColors.offline} />
                      <Badge label={`FTT=${vol.ftt}`} color={fttColors[vol.ftt] || fttColors[0]} />
                    </div>
                  </div>
                  {needsWarning ? (
                    <div className="flex items-center gap-2 py-1 text-xs text-vmm-warning">
                      <AlertTriangle size={12} />
                      {!isCluster && operator ? 'No backends — add hosts to provide storage'
                        : <span lang={de ? 'de' : 'en'}>{de ? 'Der meldende Knoten zählt keine Datenträger zur Kapazität. Prüfen Sie „Storage Backends“ in den Volume-Details.'
                          : 'The reporting node counts no disks toward capacity. Review Storage Backends in the volume details.'}</span>}
                    </div>
                  ) : (
                    <>
                      <ProgressBar value={volPct} detail={`${formatBytes(volUsed)} / ${formatBytes(vol.total_bytes)}`}
                        color={volPct > 80 ? 'bg-vmm-danger' : 'bg-vmm-accent'} />
                      <div className="flex items-center justify-between mt-2 text-xs text-vmm-text-muted">
                        <span>{vol.backend_count} backend{vol.backend_count !== 1 ? 's' : ''}</span>
                        <span>Effective: {formatBytes(effectiveCapacity)}</span>
                      </div>
                      {vol.dedup && vol.dedup_stats && vol.dedup_stats.saved_bytes > 0 && (
                        <div className="flex items-center gap-1.5 mt-1 text-xs" style={{ color: '#a855f7' }}>
                          <span>Dedup: {formatBytes(vol.dedup_stats.saved_bytes)} saved ({vol.dedup_stats.dedup_ratio.toFixed(1)}x)</span>
                        </div>
                      )}
                    </>
                  )}
                  {isCluster && <span className="text-xs text-vmm-text-muted">{vol.id}</span>}
                </button>
              </Card>
            )
          })}
        </div>
      </div>

      {/* Volume Detail */}
      <div className="space-y-4">
          {sel ? (
            <>
              <Card>
                <div className="flex flex-wrap gap-2 items-center justify-between mb-4">
                  <div className="flex min-w-0 items-center gap-2">
                    <h2 id="volume-heading" tabIndex={-1} ref={detail} className="min-w-0 wrap-anywhere font-semibold">Volume · {sel.name}</h2>
                    {operator && <button onClick={openEditVolume} className="p-1 rounded hover:bg-vmm-accent/10 text-vmm-text-muted hover:text-vmm-accent transition-colors cursor-pointer" title="Edit Volume">
                      <Pencil size={13} />
                    </button>}
                  </div>
                  <div className="flex flex-wrap items-center gap-2">
                    <Button variant="outline" onClick={() => { loadVolumeHealth(sel.id) }}>
                      <Activity size={13} /> Health
                    </Button>
                    {operator && sel.status === 'degraded' && (
                      <Button variant="outline" onClick={handleRepair} disabled={repairRunning}>
                        <RefreshCw size={13} className={repairRunning ? 'animate-spin' : ''} />
                        {repairRunning ? 'Repairing...' : 'Repair'}
                      </Button>
                    )}
                    <Button variant="outline" onClick={() => navigate(`/storage/coresan/volume/${sel.id}/chunks` + (isCluster ? '?' + new URLSearchParams({ cluster_id: clusterId }) : ''))}>
                      <Grid3x3 size={13} /> Allocation Details
                    </Button>
                    <Button variant="outline" onClick={() => setBrowseVolume(sel)}>
                      <FolderOpen size={13} /> Browse
                    </Button>
                    {operator && <Button variant="danger" onClick={() => { setDeleteError(''); setDeleteVolume(sel) }}>
                      <Trash2 size={13} /> Delete
                    </Button>}
                  </div>
                </div>
                {isCluster && <VolumeMachines clusterId={clusterId} volume={sel} live={volumes} />}
                {!mixedStatus && sel.ftt > 0 && totalNodes < (sel.ftt + 1) && (
                  <div className="flex items-center gap-2 p-3 mb-4 rounded-lg bg-vmm-warning/10 border border-vmm-warning/30 text-sm text-vmm-warning">
                    <AlertTriangle size={16} />
                    {operator ? <>FTT={sel.ftt} requires {sel.ftt + 1} nodes, but only {totalNodes} available.
                      {isCluster ? ' Add more cluster hosts to CoreSAN.' : ' Add more peers.'}</>
                      : <span lang={de ? 'de' : 'en'}>{de
                        ? `FTT=${sel.ftt} benötigt ${sel.ftt + 1} Knoten. Verfügbar sind ${totalNodes}. Lassen Sie die Redundanz prüfen.`
                        : `FTT=${sel.ftt} requires ${sel.ftt + 1} nodes. Available: ${totalNodes}. Ask an administrator to check redundancy.`}</span>}
                  </div>
                )}
                <div className="grid grid-cols-2 md:grid-cols-4 gap-3">
                  <SpecRow label="FTT" value={fttLabels[sel.ftt] || `FTT=${sel.ftt}`} icon={<Shield size={14} />} />
                  <SpecRow label="Local RAID" value={raidLabels[sel.local_raid] || sel.local_raid} />
                  <SpecRow label="Chunk Size" value={`${sel.chunk_size_bytes / (1024 * 1024)} MB`} icon={<Zap size={14} />} />
                  <SpecRow label={isCluster ? (de ? 'Für Kapazität gezählt (meldender Knoten)' : 'Counted for capacity (reporting node)') : 'Backends'} value={`${sel.backend_count}`} icon={<HardDrive size={14} />} />
                </div>
                {sel.dedup && sel.dedup_stats && (
                  <div className="mt-3 pt-3 border-t border-vmm-border">
                    <div className="grid grid-cols-2 md:grid-cols-4 gap-3">
                      <SpecRow label="Deduplication" value={`Enabled \u00b7 ${sel.dedup_stats.dedup_ratio.toFixed(2)}x ratio`} />
                      <SpecRow label="Saved" value={formatBytes(sel.dedup_stats.saved_bytes)} />
                      <SpecRow label="Dedup Chunks" value={`${sel.dedup_stats.dedup_chunk_count}`} />
                      {sel.dedup_stats.pending_chunk_count > 0 && (
                        <SpecRow label="Pending" value={`${sel.dedup_stats.pending_chunk_count} chunks`} />
                      )}
                    </div>
                  </div>
                )}
              </Card>

              {/* Repair Result */}
              {repairResult && (
                <Card>
                  <SectionLabel>Repair Result</SectionLabel>
                  <div className="mt-2 text-sm space-y-1">
                    <div className="text-vmm-success">Repaired: {repairResult.repaired} chunks</div>
                    {repairResult.remaining > 0 && (
                      <div className="text-vmm-warning">Remaining: {repairResult.remaining} under-replicated</div>
                    )}
                    {repairResult.errors?.length > 0 && (
                      <div className="text-vmm-danger">Errors: {repairResult.errors.length}</div>
                    )}
                  </div>
                </Card>
              )}

              {/* Volume Health */}
              {volumeHealth && (
                <Card>
                  <div className="flex items-center justify-between mb-3">
                    <SectionLabel>Volume Health</SectionLabel>
                    <button onClick={() => setVolumeHealth(null)} className="text-xs text-vmm-text-muted hover:text-vmm-text cursor-pointer">Close</button>
                  </div>
                  {healthLoading ? (
                    <div className="text-sm text-vmm-text-muted">Analyzing...</div>
                  ) : (
                    <div className="space-y-3">
                      <div className="flex items-center gap-3">
                        <Badge label={volumeHealth.status} color={
                          volumeHealth.status === 'healthy' ? 'bg-vmm-success/20 text-vmm-success' :
                          volumeHealth.status === 'degraded' ? 'bg-vmm-warning/20 text-vmm-warning' :
                          'bg-vmm-danger/20 text-vmm-danger'
                        } />
                      </div>
                      <div className="grid grid-cols-2 md:grid-cols-4 gap-3 text-sm">
                        <div><span className="text-vmm-text-muted">Files:</span> {volumeHealth.summary?.total_files || 0}</div>
                        <div className="text-vmm-success">Protected: {volumeHealth.summary?.protected_files || 0}</div>
                        <div className="text-vmm-warning">Degraded: {volumeHealth.summary?.degraded_files || 0}</div>
                        <div className="text-vmm-danger">Lost chunks: {volumeHealth.summary?.error_chunks || 0}</div>
                      </div>
                      {volumeHealth.affected_files?.length > 0 && (
                        <div>
                          <div className="text-xs font-semibold text-vmm-text-muted uppercase tracking-wider mb-2">Affected Files</div>
                          <div className="space-y-1 max-h-40 overflow-y-auto">
                            {volumeHealth.affected_files.map((f, i) => (
                              <div key={i} className="flex items-center justify-between text-sm p-2 rounded bg-vmm-bg">
                                <span className="truncate">{f.rel_path}</span>
                                <Badge label={f.protection_status} color={
                                  f.protection_status === 'degraded' ? 'bg-vmm-warning/20 text-vmm-warning' : 'bg-vmm-danger/20 text-vmm-danger'
                                } />
                              </div>
                            ))}
                          </div>
                        </div>
                      )}
                      {volumeHealth.integrity_failures?.length > 0 && (
                        <div>
                          <div className="text-xs font-semibold text-vmm-danger uppercase tracking-wider mb-2">Integrity Failures</div>
                          <div className="space-y-1 max-h-32 overflow-y-auto text-xs">
                            {volumeHealth.integrity_failures.map((f, i) => (
                              <div key={i} className="p-2 rounded bg-vmm-danger/5 text-vmm-danger">
                                {f.rel_path} — chunk {f.chunk_index} — {f.checked_at}
                              </div>
                            ))}
                          </div>
                        </div>
                      )}
                    </div>
                  )}
                </Card>
              )}

              {/* Backends grouped by node — collapsible */}
              <Card>
                <button
                  ref={backendToggle}
                  aria-expanded={backendsExpanded}
                  onClick={() => setBackendsExpanded(prev => !prev)}
                  className="flex items-center justify-between w-full cursor-pointer">
                  <div className="flex items-center gap-2">
                    <SectionLabel>Storage Backends</SectionLabel>
                    <span className="text-xs text-vmm-text-muted">({backendCount})</span>
                  </div>
                  <span className={`text-vmm-text-muted transition-transform ${backendsExpanded ? 'rotate-180' : ''}`}>
                    <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round"><polyline points="6 9 12 15 18 9"/></svg>
                  </span>
                </button>
                {backendsExpanded && (
                  <div className="mt-3">
                    {(uncertain || emptyPool) && <div lang={de ? 'de' : 'en'} className="flex flex-wrap items-center gap-2 mb-2">
                      <p role="status" className={emptyPool ? 'text-sm wrap-anywhere' : 'text-sm text-vmm-warning wrap-anywhere'}>{backendHint}</p>
                      {!awaitingBackends && <Button size="sm" onClick={() => {
                        backendToggle.current?.focus()
                        reloadBackends()
                      }}>{de ? 'Speicherdaten erneut laden' : 'Retry storage details'}</Button>}
                    </div>}
                    {awaitingBackends || (isCluster && !backends.length) ? null : backends.length === 0 ? (
                      <div className="text-center py-4">
                        <p className="text-sm text-vmm-text-dim">No backends configured.</p>
                        {operator && <p className="text-xs text-vmm-text-muted mt-1">
                          {isCluster ? 'Add cluster hosts to contribute storage to this volume.' : 'Add a local mountpoint to provide storage.'}
                        </p>}
                      </div>
                    ) : (
                      <div className="space-y-3">
                        {Object.entries(backendsByNode).map(([nodeId, nodeBackends]) => {
                          const isLocal = nodeId === status?.node_id
                          const peer = peers.find(p => p.node_id === nodeId)
                          const nodeName = isLocal ? status?.hostname : peer?.hostname || nodeId.slice(0, 8)
                          return (
                            <div key={nodeId}>
                              <div className="flex items-center gap-2 mb-1.5">
                                <Server size={12} className={isLocal || peer?.status === 'online' ? 'text-vmm-success' : 'text-vmm-danger'} />
                                <span className="text-xs font-semibold text-vmm-text-muted uppercase tracking-wider">{nodeName}</span>
                                {isLocal && <span className="text-[9px] text-vmm-text-muted">(local)</span>}
                                {canRemove && !removal && Object.keys(backendsByNode).length >= 2 && (
                                  <button
                                    onClick={() => { if (confirm(de
                                      ? `Replikatzuordnungen für Knoten „${nodeId}“ aus Volume „${sel.name}“ entfernen?`
                                      : `Remove replica mappings for node "${nodeId}" from volume "${sel.name}"?`)) handleRemoveHost(nodeId) }}
                                    className="p-0.5 rounded hover:bg-vmm-danger/10 text-vmm-text-muted hover:text-vmm-danger transition-colors cursor-pointer ml-auto"
                                    aria-label={de ? `Knoten ${nodeId} entfernen` : `Remove host ${nodeId}`}
                                    title="Remove Host">
                                    <X size={12} />
                                  </button>
                                )}
                              </div>
                              {nodeBackends.map(b => {
                                // The cluster list spans node pools. Only online, claimed
                                // disks contribute to their own node's capacity.
                                const excluded = isCluster && (b.status !== 'online' || typeof b.claimed_disk_id !== 'string' || !b.claimed_disk_id.trim())
                                const bUsed = b.total_bytes - b.free_bytes
                                const bPct = b.total_bytes > 0 ? (bUsed / b.total_bytes) * 100 : 0
                                return (
                                  <div key={b.id} className="flex items-center gap-3 p-3 ml-4 rounded-lg bg-vmm-bg/50 border border-vmm-border mb-1.5">
                                    <HardDrive size={14} className="text-vmm-text-muted shrink-0" />
                                    <div className="flex-1 min-w-0">
                                      <div className="flex items-center gap-2 mb-1">
                                        <span className="text-xs font-medium text-vmm-text truncate">{b.path}</span>
                                        <Badge label={b.status} color={statusColors[b.status] || statusColors.offline} />
                                      </div>
                                      {excluded ? <p lang={de ? 'de' : 'en'} className="text-xs text-vmm-text-dim wrap-anywhere">
                                        {b.status !== 'online'
                                          ? (de ? 'Nicht online. Zählt nicht zur Kapazität.' : 'Not online. Excluded from capacity.')
                                          : (de ? 'Keine Datenträgerbindung gemeldet. Zählt nicht zur Kapazität.'
                                            : 'No disk claim reported. Excluded from capacity.')}
                                      </p> : <ProgressBar value={bPct} detail={`${formatBytes(bUsed)} / ${formatBytes(b.total_bytes)}`}
                                        color={bPct > 80 ? 'bg-vmm-danger' : 'bg-vmm-accent'} />}
                                    </div>
                                    {canRemove && b.volume_id === selectedVolume && <button
                                      onClick={() => setDeleteBackend(b)}
                                      className="p-1.5 rounded hover:bg-vmm-danger/10 text-vmm-text-muted hover:text-vmm-danger transition-colors cursor-pointer shrink-0"
                                      title="Remove Backend">
                                      <Trash2 size={12} />
                                    </button>}
                                  </div>
                                )
                              })}
                            </div>
                          )
                        })}
                      </div>
                    )}
                    {operator && isCluster && availableHosts.length > 0 && (
                      <div className="mt-3 pt-3 border-t border-vmm-border">
                        <Button variant="outline" size="sm" id="host-guide-opener" onClick={event => openAddHost(event.currentTarget)}>
                          <Plus size={13} /> {de ? 'CoreSAN-Aufnahme prüfen' : 'Check CoreSAN setup'}
                        </Button>
                      </div>
                    )}
                  </div>
                )}
              </Card>
            </>
          ) : (
            <Card>
              {checkError ? null : isCluster && requested ? <p ref={unavailable} tabIndex={-1} role="alert">Volume selection changed or is unavailable. Verify the name and UUID before selecting a volume again.</p>
                : <p className="text-sm text-vmm-text-dim text-center py-8">Select a volume to view its details{operator ? ', or create a new one.' : '.'}</p>}
            </Card>
          )}

      </div>

      </>}

      {/* ── Tab: Performance — Benchmark Matrix ────────────────── */}
      {activeTab === 'performance' && benchmarkMatrix && benchmarkMatrix.entries.length > 0 && (
        <Card>
          <div className="flex items-center justify-between mb-3">
            <SectionLabel>Network Performance Matrix</SectionLabel>
            {operator && <Button variant="ghost" onClick={handleRunBenchmark}><Activity size={13} /> Retest</Button>}
          </div>
          <div className="overflow-x-auto">
            <table className="w-full text-xs">
              <thead>
                <tr className="border-b border-vmm-border">
                  <th className="text-left py-2 px-2 text-vmm-text-muted">From → To</th>
                  <th className="text-right py-2 px-2 text-vmm-text-muted">Bandwidth</th>
                  <th className="text-right py-2 px-2 text-vmm-text-muted">Latency</th>
                  <th className="text-right py-2 px-2 text-vmm-text-muted">Jitter</th>
                  <th className="text-right py-2 px-2 text-vmm-text-muted">Loss</th>
                </tr>
              </thead>
              <tbody>
                {benchmarkMatrix.entries.map((e, i) => (
                  <tr key={i} className="border-b border-vmm-border/50">
                    <td className="py-2 px-2 text-vmm-text font-mono">
                      {e.from_node_id.slice(0, 8)} → {e.to_node_id.slice(0, 8)}
                    </td>
                    <td className="text-right py-2 px-2 text-vmm-text font-medium">{e.bandwidth_mbps.toFixed(0)} Mbit/s</td>
                    <td className="text-right py-2 px-2 text-vmm-text">{e.latency_us.toFixed(0)} μs</td>
                    <td className="text-right py-2 px-2 text-vmm-text">{e.jitter_us.toFixed(1)} μs</td>
                    <td className="text-right py-2 px-2">
                      <span className={e.packet_loss_pct > 0 ? 'text-vmm-danger' : 'text-vmm-success'}>
                        {e.packet_loss_pct.toFixed(1)}%
                      </span>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </Card>
      )}

      {/* ── Dialogs ───────────────────────────────────────────── */}

      <CreateVolumeDialog clusterId={clusterId}
        open={createVolumeOpen}
        onClose={() => { setCreateVolumeOpen(false); setNewVolError('') }}
        onSubmit={handleCreateVolume}
        status={status}
        reportingNodes={reportingNodes} de={de}
        newVolName={newVolName} setNewVolName={setNewVolName}
        newVolSizeGb={newVolSizeGb} setNewVolSizeGb={setNewVolSizeGb}
        newVolFtt={newVolFtt} setNewVolFtt={setNewVolFtt}
        newVolRaid={newVolRaid} setNewVolRaid={setNewVolRaid}
        newVolProtocols={newVolProtocols} setNewVolProtocols={setNewVolProtocols}
        newVolDedup={newVolDedup} setNewVolDedup={setNewVolDedup}
        newVolError={newVolError}
        volumes={volumes}
      />

      <AddHostDialog
        open={!!addHostId && !mixedStatus}
        onClose={closeAddHost}
        linkRef={guideLink}
        onVisit={() => {
          if (user) guideOrigins.set(user, { key: location.key, cluster: clusterId, volume: selectedVolume,
            host: addHostId, disks: activeTab === 'disks' })
        }}
        de={de}
        availableHosts={availableHosts}
        addHostId={addHostId} setAddHostId={setAddHostId}
      />

      <ClaimDiskDialog
        disk={claimDisk}
        onClose={() => { setClaimDisk(null); setClaimError('') }}
        onSubmit={handleClaimDisk}
        claimConfirm={claimConfirm} setClaimConfirm={setClaimConfirm}
        claimError={claimError}
      />

      <ConfirmDialog
        open={!!deleteVolume && deleteVolume.id === selectedVolume}
        title="Delete Volume"
        message={deleteVolume ? (
          <div className="space-y-3">
            <ClusterIdentity id={clusterId} />
            {deleteError && <p role="alert">{deleteError}</p>}
            <p>Are you sure you want to delete volume "{deleteVolume.name}"?</p>
            {!isCluster && <label className="flex items-center gap-2 text-sm cursor-pointer">
              <input
                type="checkbox"
                checked={forceDeleteVolume}
                onChange={e => setForceDeleteVolume(e.target.checked)}
                className="rounded"
              />
              <span className="text-vmm-danger font-medium">Force delete — remove all files and chunks</span>
            </label>}
            {!forceDeleteVolume && (
              <p className="text-xs text-vmm-text-muted">Without force delete, the volume must be empty.</p>
            )}
          </div>
        ) : ''}
        confirmLabel={forceDeleteVolume ? 'Force Delete' : 'Delete'}
        danger
        onConfirm={handleDeleteVolume}
        onCancel={() => { activeCheck.current?.abort(); setDeleteVolume(null); setForceDeleteVolume(false) }}
      />

      <ConfirmDialog
        open={canRemove && !!deleteBackend && deleteBackend.volume_id === selectedVolume}
        title="Remove Backend"
        message={deleteBackend && <><ClusterIdentity id={clusterId} />Remove backend "{deleteBackend.path}"? Any data will be drained to other backends first.</>}
        confirmLabel="Remove"
        danger
        onConfirm={handleDeleteBackend}
        onCancel={() => { activeCheck.current?.abort(); setDeleteBackend(null) }}
      />

      <ConfirmDialog
        open={!!resetDisk}
        title="Reset Disk"
        message={resetDisk ? `Reset disk "${resetDisk.path}" (${resetDisk.model || 'Unknown'}, ${formatBytes(resetDisk.size_bytes)})?\n\nThis will DESTROY all data, partition tables, and filesystem signatures. The disk will become available for CoreSAN.` : ''}
        confirmLabel="Reset & Wipe"
        danger
        onConfirm={handleResetDisk}
        onCancel={() => setResetDisk(null)}
      />

      {browseVolume && browseVolume.id === selectedVolume && <VolumeBrowser clusterId={clusterId}
        open
        canWrite={operator}
        beforeWrite={verifySelection}
        onClose={() => { activeCheck.current?.abort(); setBrowseVolume(null) }}
        volumeId={browseVolume?.id || ''}
        volumeName={browseVolume?.name || ''}
        sanApi={sanApi}
        sanFetch={sanFetch}
      />}

      <AutoClaimDialog
        open={autoClaimOpen}
        onClose={() => setAutoClaimOpen(false)}
        onSubmit={handleAutoClaim}
        disks={disks}
        diskKey={diskKey}
        status={status}
        autoClaimSelected={autoClaimSelected} setAutoClaimSelected={setAutoClaimSelected}
        autoClaimRunning={autoClaimRunning}
        autoClaimError={autoClaimError}
      />

      {/* SAN Events */}
      <EventFeed category="san" limit={10} title="CoreSAN Events" />
      <EventFeed category="disk" limit={5} title="Disk Events" />

      {/* SMART Detail Dialog */}
      <SmartDetailDialog
        open={!!smartDisk}
        onClose={() => setSmartDisk(null)}
        deviceName={smartDisk?.name || ''}
        hostId={smartDisk?._host_id}
        hostName={smartDisk?._host_name}
        sanAddress={smartDisk?._san_address}
      />

      <CreateFileDiskDialog
        open={createFileDiskOpen}
        onClose={() => setCreateFileDiskOpen(false)}
        onCreated={() => { setCreateFileDiskOpen(false); refresh() }}
        isCluster={isCluster}
        sanHosts={sanHosts}
        sanFetch={sanFetch}
        sanApi={sanApi}
      />

      {/* Edit Volume Dialog */}
      {editVolumeOpen && sel && (
        <Dialog open title={'Edit Volume · ' + sel.name} width="max-w-md"
          onClose={() => { if (!editSaving) setEditVolumeOpen(false) }}>
            <ClusterIdentity id={clusterId} />
            <div className="mb-3 text-xs">UUID · {sel.id}</div>
            <div className="space-y-4">
              <div>
                <label className="block text-xs font-medium text-vmm-text-muted mb-1">Failure Tolerance (FTT)</label>
                <select
                  aria-label="Failure tolerance" value={editFtt}
                  onChange={e => setEditFtt(Number(e.target.value))}
                  className="w-full px-3 py-2 text-sm rounded-lg bg-vmm-bg border border-vmm-border text-vmm-text focus:outline-none focus:ring-1 focus:ring-vmm-accent">
                  <option value={0}>FTT=0 — No redundancy</option>
                  <option value={1}>FTT=1 — Tolerate 1 failure</option>
                  <option value={2}>FTT=2 — Tolerate 2 failures</option>
                </select>
              </div>
              <div>
                <label className="block text-xs font-medium text-vmm-text-muted mb-1">RAID Mode</label>
                <select
                  aria-label="Local RAID" value={editRaid}
                  onChange={e => setEditRaid(e.target.value)}
                  className="w-full px-3 py-2 text-sm rounded-lg bg-vmm-bg border border-vmm-border text-vmm-text focus:outline-none focus:ring-1 focus:ring-vmm-accent">
                  <option value="stripe">Stripe — Distribute across disks</option>
                  <option value="mirror">Mirror — Mirror across disks</option>
                  <option value="stripe_mirror">Stripe+Mirror — Striped mirrors</option>
                </select>
              </div>
              <div>
                <label className="block text-xs font-medium text-vmm-text-muted mb-1">Deduplication</label>
                <div className="flex items-center justify-between px-3 py-2 rounded-lg bg-vmm-bg border border-vmm-border">
                  <div>
                    <div className="text-sm text-vmm-text">{editDedup ? 'Enabled' : 'Disabled'}</div>
                    <div className="text-xs text-vmm-text-muted">Consolidates identical data blocks to save space.</div>
                  </div>
                  <button
                    type="button"
                    onClick={() => setEditDedup(!editDedup)}
                    className={`relative w-11 h-6 rounded-full transition-colors cursor-pointer shrink-0 ml-3
                      ${editDedup ? 'bg-vmm-accent' : 'bg-vmm-border-light'}`}>
                    <span className={`absolute top-0.5 left-0.5 w-5 h-5 rounded-full bg-white transition-transform
                      ${editDedup ? 'translate-x-5' : 'translate-x-0'}`} />
                  </button>
                </div>
              </div>
              {editError && (
                <div className="text-sm text-vmm-danger bg-vmm-danger/10 border border-vmm-danger/30 rounded-lg px-3 py-2">{editError}</div>
              )}
              <div className="flex justify-end gap-2 pt-2">
                <Button variant="ghost" disabled={editSaving} onClick={() => setEditVolumeOpen(false)}>Cancel</Button>
                <Button variant="primary" onClick={handleEditVolume} disabled={editSaving}>
                  {editSaving ? 'Saving...' : 'Save Changes'}
                </Button>
              </div>
            </div>
        </Dialog>
      )}
    </div>
  )
}
