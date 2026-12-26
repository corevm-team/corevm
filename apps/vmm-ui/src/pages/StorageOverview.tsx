import useAccess from '../hooks/useAccess'
import { useEffect, useState, useCallback, useRef } from 'react'
import { Link, useNavigate } from 'react-router-dom'
import { HardDrive, Plus, AlertTriangle, Trash2, Pencil, Workflow, Boxes, ArrowRight } from 'lucide-react'
import api from '../api/client'
import type { StoragePool, StorageStats, DiskImage, Iso, Cluster, CoreSanStatus } from '../api/types'
import { useClusterStore } from '../stores/clusterStore'
import Card from '../components/Card'
import SectionLabel from '../components/SectionLabel'
import SpecRow from '../components/SpecRow'
import Button from '../components/Button'
import InventoryTable, { StateLabel } from '../components/InventoryTable'
import AddPoolDialog from '../components/AddPoolDialog'
import ConfirmDialog from '../components/ConfirmDialog'
import axios from 'axios'
import { formatBytes } from '../utils/format'

export default function Storage() {
  const { admin, operator } = useAccess()
  const navigate = useNavigate()
  const { backendMode } = useClusterStore()
  const isCluster = backendMode === 'cluster'
  const managePools = isCluster ? operator : admin
  const [pools, setPools] = useState<StoragePool[]>([])
  const [stats, setStats] = useState<StorageStats | null>(null)
  const [imageError, setImageError] = useState(false)
  const [images, setImages] = useState<DiskImage[]>([])
  const [isos, setIsos] = useState<Iso[]>([])
  const [addPoolOpen, setAddPoolOpen] = useState(false)
  const [deletePool, setDeletePool] = useState<StoragePool | null>(null)
  const [deleteImage, setDeleteImage] = useState<DiskImage | null>(null)
  const [poolError, setPoolError] = useState(false)
  const [sanUnavailable, setSanUnavailable] = useState(false)
  const [sanStatus, setSanStatus] = useState<CoreSanStatus | null>(null)

  // Cluster-mode: cluster selector
  const poolRequest = useRef(0)
  const [clusters, setClusters] = useState<Cluster[]>([])
  const [selectedClusterId, setSelectedClusterId] = useState('')

  useEffect(() => {
    if (isCluster) {
      api.get<Cluster[]>('/api/clusters').then(({ data }) => {
        setClusters(data)
        if (data.length === 1) setSelectedClusterId(current => current || data[0].id)
      }).catch(() => setPoolError(true))
    }
  }, [isCluster])

  const refresh = useCallback(() => {
    const request = ++poolRequest.current
    const clusterParam = isCluster && selectedClusterId ? `?cluster_id=${encodeURIComponent(selectedClusterId)}` : ''
    api.get<StoragePool[]>(`/api/storage/pools${clusterParam}`)
      .then(({ data }) => {
        if (request === poolRequest.current) {
          setPools(data)
          setPoolError(false)
        }
      })
      .catch(() => { if (request === poolRequest.current) setPoolError(true) })
    api.get<StorageStats>('/api/storage/stats').then(({ data }) => setStats(data)).catch(() => {})
    api.get<DiskImage[]>('/api/storage/images').then(({ data }) => { setImages(data); setImageError(false) }).catch(() => setImageError(true))
    api.get<Iso[]>('/api/storage/isos').then(({ data }) => setIsos(data)).catch(() => {})
    // Fetch CoreSAN status — use cluster proxy in cluster mode, direct in standalone
    const sanUrl = isCluster ? '/api/san/status' : `${window.location.protocol}//${window.location.hostname}:7443/api/status`
    const sanHeaders: HeadersInit = isCluster ? { Authorization: `Bearer ${localStorage.getItem('vmm_token') || ''}` } : {}
    fetch(sanUrl, { headers: sanHeaders })
      .then(r => {
        if (!r.ok) throw Error()
        return r.json()
      })
      .then((data: CoreSanStatus | CoreSanStatus[]) => {
        // A node reports its own view. Combining peer counts would misstate quorum.
        const node = Array.isArray(data) ? data.find(status => status.running) : data
        if (request !== poolRequest.current) return
        if (!node?.running || !Array.isArray(node.volumes)) throw Error()
        setSanStatus(node)
        setSanUnavailable(false)
      })
      .catch(() => {
        if (request === poolRequest.current) { setSanStatus(null); setSanUnavailable(true) }
      })
  }, [selectedClusterId, isCluster])

  useEffect(() => { refresh() }, [refresh])

  // CoreSAN capacity from volume summaries
  const sanTotalBytes = sanStatus?.volumes?.reduce((s, v) => s + (v.total_bytes || 0), 0) || 0
  const sanFreeBytes = sanStatus?.volumes?.reduce((s, v) => s + (v.free_bytes || 0), 0) || 0
  const sanUsedBytes = sanTotalBytes - sanFreeBytes
  const sanDedupSavedBytes = sanStatus?.volumes?.reduce((s, v) =>
    s + (v.dedup_stats?.saved_bytes || 0), 0) || 0

  // Keep CoreSAN separate. Its volumes can already back a datastore.
  const usedBytes = stats?.used_bytes || 0
  const totalBytes = stats?.total_bytes || 0
  const freeBytes = stats?.free_bytes || 0
  const vmDiskBytes = stats?.vm_disk_bytes || 0
  const orphanedCount = stats?.orphaned_images || 0

  const handleDeletePool = async () => {
    if (!deletePool) return
    try {
      await api.delete(`/api/storage/pools/${deletePool.id}`)
      setDeletePool(null)
      refresh()
    } catch (err) {
      alert(axios.isAxiosError(err) ? err.response?.data?.error || err.message : 'Failed to delete pool')
    }
  }

  const handleDeleteImage = async () => {
    if (!deleteImage) return
    try {
      await api.delete(`/api/storage/images/${deleteImage.id}`)
      setDeleteImage(null)
      refresh()
    } catch (err) {
      alert(axios.isAxiosError(err) ? err.response?.data?.error || err.message : 'Failed to delete image')
    }
  }

  return (
    <div className="space-y-6">
      {/* ── Header ────────────────────────────────────────────────── */}
      <div className="flex flex-wrap gap-3 items-center justify-between">
        <div>
          <h1 className="text-2xl font-bold text-vmm-text">Storage</h1>
          <p className="text-sm text-vmm-text-muted mt-1">
            {isCluster ? 'Cluster-wide datastores and disk images' : 'Manage storage pools, disk images and ISO files'}
          </p>
        </div>
        {managePools && <div className="flex flex-wrap items-center gap-3">
          {isCluster && admin && (
            <Button variant="outline" icon={<HardDrive size={14} />} onClick={() => navigate('/storage/wizard?cluster=' + encodeURIComponent(selectedClusterId))}>
              CoreSAN wizard
            </Button>
          )}
          <Button disabled={isCluster && !selectedClusterId} variant="primary" icon={<Plus size={14} />} onClick={() => isCluster
            ? navigate('/cluster/datastores?new=1&cluster=' + encodeURIComponent(selectedClusterId)) : setAddPoolOpen(true)}>
            {isCluster ? 'Register CoreSAN' : 'Add Storage Pool'}
          </Button>
        </div>}
      </div>

      {/* Cluster selector — only in cluster mode */}
      {isCluster && clusters.length > 0 && (
        <div className="flex flex-wrap items-center gap-3 bg-vmm-surface border border-vmm-border rounded-xl px-4 py-3">
          <Workflow size={16} className="text-vmm-accent flex-shrink-0" />
          <span className="text-sm text-vmm-text-muted flex-shrink-0">Cluster:</span>
          <select
            aria-label="Filter pools by cluster" value={selectedClusterId}
            onChange={(e) => { setPools([]); setSanStatus(null); setSanUnavailable(false); setSelectedClusterId(e.target.value) }}
            className="bg-vmm-bg border border-vmm-border rounded-lg px-3 py-1.5 text-sm text-vmm-text min-w-0 flex-1 max-w-xs"
          >
            <option value="">All clusters</option>
            {clusters.map(c => (
              <option key={c.id} value={c.id}>{c.name} · {c.id} ({c.host_count} hosts)</option>
            ))}
          </select>
          <span className="text-xs text-vmm-text-muted">
            Filters the pool list. Capacity and images cover all clusters. CoreSAN reports one responding node.
          </span>
        </div>
      )}

      {/* ── Aggregate Capacity + Health ────────────────────────────── */}
      <div className="grid grid-cols-1 lg:grid-cols-[1fr_300px] gap-5">
        <Card>
          <SectionLabel className="mb-3">{isCluster ? 'Datastore capacity · all clusters' : 'Pool capacity'}</SectionLabel>
          {stats && totalBytes > 0 ? <>
            <div className="flex flex-wrap items-baseline gap-2">
              <strong className="text-2xl">{formatBytes(usedBytes)}</strong>
              <span className="text-sm text-vmm-text-dim">used of {formatBytes(totalBytes)}</span>
            </div>
            <progress className="block h-4 w-full my-3 accent-vmm-accent" value={usedBytes} max={totalBytes} />
            <div className="text-xs text-vmm-text-dim">
              {formatBytes(freeBytes)} available
              {!isCluster && ` · ${formatBytes(vmDiskBytes)} in VM disks`}
            </div>
          </> : <p className="text-sm text-vmm-text-muted">Capacity unavailable</p>}
          {sanDedupSavedBytes > 0 && <p className="mt-2 text-xs">CoreSAN deduplication saved {formatBytes(sanDedupSavedBytes)}</p>}
        </Card>

        <Card>
          <SectionLabel className="mb-4">Inventory</SectionLabel>
          <SpecRow icon={<HardDrive size={16} className="text-vmm-text-muted" />}
            label="Pools online" value={stats ? `${stats.online_pools} / ${stats.total_pools}` : '—'} />
          <SpecRow icon={<HardDrive size={16} className="text-vmm-text-muted" />}
            label="Disk Images" value={stats ? String(stats.total_images) : '—'} />
          {sanStatus?.running && (
            <>
              {sanTotalBytes > 0 && (
                <SpecRow
                  icon={<HardDrive size={16} className="text-vmm-accent" />}
                  label={`CoreSAN · ${sanStatus.hostname || sanStatus.node_id}`}
                  value={`${formatBytes(sanUsedBytes)} / ${formatBytes(sanTotalBytes)} (${Math.round(sanUsedBytes / sanTotalBytes * 100)}%)`}
                />
              )}
            </>
          )}
          <SpecRow icon={<AlertTriangle size={16} className={orphanedCount ? 'text-vmm-warning' : 'text-vmm-text-muted'} />}
            label="Orphaned images" value={stats ? String(orphanedCount) : '—'} />
        </Card>
      </div>

      {/* ── CoreSAN Status ────────────────────────────────────────── */}
      {isCluster && sanUnavailable && <p role="status">CoreSAN live status unavailable. Inventory entries cannot confirm access. <button className="text-vmm-accent" onClick={refresh}>Refresh storage</button></p>}
      {sanStatus && sanStatus.running && (
        <Card>
          <div className="flex flex-wrap gap-2 items-center justify-between mb-3">
            <div className="flex items-center gap-2.5">
              <div className="w-8 h-8 rounded-lg bg-vmm-accent/10 flex items-center justify-center">
                <Boxes size={16} className="text-vmm-accent" />
              </div>
              <div>
                <div className="flex items-center gap-2">
                  <h2 className="text-sm font-bold text-vmm-text">CoreSAN</h2>
                  <span className={`px-1.5 py-0.5 rounded text-[9px] font-bold border tracking-wider uppercase ${
                    sanStatus.quorum_status === 'active' || sanStatus.quorum_status === 'solo' ? 'bg-vmm-success/20 text-vmm-success border-vmm-success/30' :
                    sanStatus.quorum_status === 'degraded' ? 'bg-vmm-warning/20 text-vmm-warning border-vmm-warning/30' :
                    sanStatus.quorum_status === 'fenced' || sanStatus.quorum_status === 'sanitizing' ? 'bg-vmm-danger/20 text-vmm-danger border-vmm-danger/30' :
                    'bg-vmm-surface text-vmm-text-muted border-vmm-border'
                  }`}>{sanStatus.quorum_status || 'unknown'}</span>
                </div>
                <p className="text-[10px] text-vmm-text-muted">
                  {sanStatus.volumes.length} volume{sanStatus.volumes.length !== 1 ? 's' : ''} &middot; {sanStatus.peer_count + 1} node{sanStatus.peer_count !== 0 ? 's' : ''} &middot; {sanStatus.hostname}{sanStatus.is_leader ? ' (leader)' : ''}
                </p>
              </div>
            </div>
            <button onClick={() => navigate(selectedClusterId ? '/storage/coresan?' + new URLSearchParams({ cluster_id: selectedClusterId }) : '/storage/coresan')}
              className="flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-vmm-accent hover:text-vmm-accent-hover transition-colors cursor-pointer">
              Manage <ArrowRight size={12} />
            </button>
          </div>
          {sanStatus.volumes.length > 0 && (
            <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 gap-2">
              {sanStatus.volumes.map(vol => {
                const used = vol.total_bytes - vol.free_bytes
                const pct = vol.total_bytes > 0 ? Math.round((used / vol.total_bytes) * 100) : 0
                return (
                  <div key={vol.volume_id} className="flex items-center gap-3 p-3 rounded-lg bg-vmm-bg/50 border border-vmm-border">
                    <div className="flex-1 min-w-0">
                      <div className="flex items-center gap-2 mb-1">
                        <span className="text-xs font-medium text-vmm-text truncate">{vol.volume_name}</span>
                        <span className={`px-1.5 py-0.5 rounded text-[9px] font-bold border tracking-wider uppercase ${
                          vol.status === 'online' ? 'bg-vmm-success/20 text-vmm-success border-vmm-success/30' :
                          vol.status === 'degraded' ? 'bg-vmm-warning/20 text-vmm-warning border-vmm-warning/30' :
                          'bg-vmm-danger/20 text-vmm-danger border-vmm-danger/30'
                        }`}>{vol.status}</span>
                        <span className="px-1.5 py-0.5 rounded text-[9px] font-bold border tracking-wider uppercase bg-vmm-surface text-vmm-text-muted border-vmm-border">
                          FTT={vol.ftt}
                        </span>
                      </div>
                      <div className="w-full h-1 bg-vmm-border rounded-full overflow-hidden">
                        <div className={`h-full rounded-full ${pct > 80 ? 'bg-vmm-danger' : 'bg-vmm-accent'}`}
                          style={{ width: `${pct}%` }} />
                      </div>
                      <div className="flex justify-between mt-1 text-[10px] text-vmm-text-muted">
                        <span>{formatBytes(used)} / {formatBytes(vol.total_bytes)}</span>
                        <span>{vol.stale_chunks > 0 ? `${vol.stale_chunks} syncing` : `${vol.synced_chunks} synced`}</span>
                      </div>
                    </div>
                  </div>
                )
              })}
            </div>
          )}
        </Card>
      )}

      <div>
        <h2 className="text-lg font-semibold mb-3">Storage Pools</h2>
        {poolError ? <p role="alert">Cannot load storage pools. <button className="text-vmm-accent" onClick={refresh}>Retry</button></p>
          : <InventoryTable label="storage pools" items={pools}
            search={pool => [pool.name, pool.shared ? 'shared' : 'local', pool.pool_type, pool.mount_source, pool.path].join(' ')}
            columns={[
              ['Pool', pool => pool.name],
              ['Access', pool => pool.shared ? 'Shared' : 'Local'],
              ['Type', pool => pool.pool_type.toUpperCase()],
              ['Path', pool => pool.mount_source || pool.path],
              ['Capacity used', pool => pool.total_bytes > 0 ? <div>
                {formatBytes(pool.total_bytes - pool.free_bytes)} / {formatBytes(pool.total_bytes)}
                <progress className="block h-2 w-full accent-vmm-accent" max={pool.total_bytes} value={pool.total_bytes - pool.free_bytes} />
              </div> : 'Unavailable'],
              managePools && ['Actions', pool => isCluster && pool.pool_type !== 'coresan' ? 'Inventory only' : <div className="flex gap-1">
                {isCluster && <button title="Rename pool" onClick={() => {
                  const name = prompt('Pool name:', pool.name)?.trim()
                  if (!name || name === pool.name) return
                  api.put(`/api/storage/pools/${pool.id}`, { name }).then(refresh)
                    .catch(e => alert(e.response?.data?.error || 'Failed to update'))
                }}><Pencil size={15} /></button>}
                <button title="Delete pool" onClick={() => setDeletePool(pool)}><Trash2 size={15} /></button>
              </div>],
            ]} />}
      </div>
      <div>
        <h2 className="text-lg font-semibold mb-3">Disk Images</h2>
        {imageError ? <p role="alert">Cannot load disk images. <button className="text-vmm-accent" onClick={refresh}>Retry</button></p>
          : <InventoryTable label="disk images" items={images}
          status={img => img.vm_id ? 'attached' : 'orphaned'}
          search={img => [img.name, img.vm_name, img.format, img.path].join(' ')}
          columns={[
            ['Image', img => img.name],
            ['Status', img => <StateLabel value={img.vm_id ? 'attached' : 'orphaned'} />],
            ['Format', img => img.format.toUpperCase()],
            ['Size', img => formatBytes(img.size_bytes)],
            ['Virtual machine', img => img.vm_id ? <Link to={`/vms/${img.vm_id}`}>{img.vm_name || img.vm_id}</Link> : '—'],
            !isCluster && operator && ['Actions', img => <button title="Delete image" onClick={() => setDeleteImage(img)}><Trash2 size={15} /></button>],
          ]} />}
      </div>
      {isos.length > 0 && <div>
        <h2 className="text-lg font-semibold mb-3">ISO Library</h2>
        <InventoryTable label="ISO files" items={isos} search={iso => iso.name}
          columns={[
            ['ISO', iso => iso.name],
            ['Size', iso => formatBytes(iso.size_bytes)],
            ['Uploaded', iso => iso.uploaded_at],
          ]} />
      </div>}

      {/* Dialogs */}
      {!isCluster && <AddPoolDialog open={addPoolOpen} onClose={() => setAddPoolOpen(false)} onCreated={refresh} />}

      <ConfirmDialog
        open={!!deletePool}
        title="Delete Storage Pool"
        message={`Are you sure you want to delete the pool "${deletePool?.name}"? This will NOT delete the files on disk, only the pool configuration.`}
        confirmLabel="Delete Pool"
        danger
        onConfirm={handleDeletePool}
        onCancel={() => setDeletePool(null)}
      />

      <ConfirmDialog
        open={!!deleteImage}
        title="Delete Disk Image"
        message={`Are you sure you want to delete "${deleteImage?.name}"? This will permanently remove the disk image file from disk.`}
        confirmLabel="Delete Image"
        danger
        onConfirm={handleDeleteImage}
        onCancel={() => setDeleteImage(null)}
      />
    </div>
  )
}
