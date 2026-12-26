import ClusterIdentity from './coresan/ClusterIdentity'
import { registeredVolumes, StorageHostLost } from '../api/registeredVolumes'
import { pathPart, volumeQuery } from '../api/coreSan'
import { useEffect, useRef, useState } from 'react'
import { Folder, File, ArrowLeft } from 'lucide-react'
import api from '../api/client'
import type { Host, StoragePool, PoolFile, CoreSanVolume } from '../api/types'
import PickerRetry from './coresan/PickerRetry'
import Dialog from './Dialog'
import Select from './Select'
import Button from './Button'
import { formatBytes } from '../utils/format'
import { useClusterStore } from '../stores/clusterStore'

interface Props {
  open: boolean
  onClose: () => void
  /** File extension filter (e.g. ".iso", ".raw") */
  filterExt?: string
  /** Called when user selects a file */
  onSelect: (path: string, volumeId?: string) => void
  title?: string
  /** In cluster mode: only show pools accessible by all hosts in this cluster */
  clusterId?: string
  onHostLost?: (hosts: Host[]) => void
  hostId?: string
  // Reopening an allocation conflict must never fall back to another volume.
  pinned?: Pick<CoreSanVolume, 'id' | 'name'>
}

type Source =
  | { type: 'pool'; pool: StoragePool }
  | { type: 'san'; volume: CoreSanVolume }

export default function PoolBrowser({ open, onClose, filterExt, onSelect, title, clusterId, hostId, pinned, onHostLost }: Props) {
  const { backendMode } = useClusterStore()
  const isCluster = backendMode === 'cluster'

  const contents = useRef<HTMLDivElement>(null)
  const [volumeAttempt, retryVolumes] = useState(0)
  const [folderAttempt, retryFolder] = useState(0)
  const [inventory, setInventory] = useState<'loading' | 'failed' | 'ready'>('loading')
  const [sources, setSources] = useState<Source[]>([])
  const [selectedIdx, setSelectedIdx] = useState(0)
  const [files, setFiles] = useState<PoolFile[]>([])
  const [sanEntries, setSanEntries] = useState<{ name: string; is_dir: boolean; size_bytes: number }[]>([])
  const [sanPath, setSanPath] = useState('')
  const [hostError, setHostError] = useState('')
  const [browseFailed, setBrowseFailed] = useState(false)
  const [loading, setLoading] = useState(false)

  const base = isCluster ? '/api/san' : `${window.location.protocol}//${window.location.hostname}:7443/api`
  useEffect(() => {
    if (!open || (isCluster && !clusterId)) return
    const controller = new AbortController()
    const signal = controller.signal
    const pools = isCluster ? Promise.resolve([]) : api.get<StoragePool[]>('/api/storage/pools', { signal })
      .then(r => r.data).catch(() => [])
    const volumes = isCluster
      ? registeredVolumes(clusterId!, hostId, signal)
      : fetch(base + '/volumes', { signal }).then(r => r.json() as Promise<CoreSanVolume[]>)
    Promise.all([pools, volumes.catch((reason: unknown) => {
      if (!signal.aborted && reason instanceof StorageHostLost) {
        setHostError(reason.message)
        onHostLost?.(reason.hosts)
      } else if (isCluster && !signal.aborted) {
        setInventory('failed')
        return null
      }
      return []
    })]).then(([local, san]) => {
      if (signal.aborted || san === null) return
      setInventory('ready')
      const result: Source[] = []
      if (Array.isArray(local)) for (const pool of local) result.push({ type: 'pool', pool })
      if (Array.isArray(san)) for (const volume of san) {
        if (pinned && (volume?.id !== pinned.id || volume?.name !== pinned.name)) continue
        if (volume?.status === 'online') result.push({ type: 'san', volume })
      }
      setSources(result)
      setSelectedIdx(0)
      setSanPath('')
    })
    return () => controller.abort()
  }, [open, clusterId, hostId, isCluster, base, pinned, onHostLost, volumeAttempt])

  useEffect(() => {
    const src = sources[selectedIdx]
    if (!open || !src || (isCluster && !clusterId)) return
    const controller = new AbortController()
    const signal = controller.signal
    async function load() {
      setLoading(true)
      setBrowseFailed(false)
      try {
        if (src.type === 'pool') {
          const { data } = await api.get<PoolFile[]>(`/api/storage/pools/${src.pool.id}/browse`, { signal, params: { ext: filterExt } })
          if (!signal.aborted) setFiles(data)
        } else {
          const url = base + '/volumes/' + encodeURIComponent(src.volume.id) + '/browse' + (sanPath ? '/' + encodeURIComponent(sanPath) : '')
          const entries: typeof sanEntries = isCluster ? (await api.get(url, { signal, params: volumeQuery(clusterId!, src.volume.name) })).data
            : await fetch(url, { signal }).then(r => r.json())
          if (!signal.aborted) setSanEntries(entries.filter(e => pathPart(e?.name) && (e.is_dir === true || (e.is_dir === false && (!filterExt || e.name.toLowerCase().endsWith(filterExt.toLowerCase()))))))
        }
      } catch {
        if (!signal.aborted) { setFiles([]); setSanEntries([]); setBrowseFailed(isCluster) }
      } finally { if (!signal.aborted) setLoading(false) }
    }
    void load()
    return () => controller.abort()
  }, [base, isCluster, clusterId, selectedIdx, sources, open, sanPath, filterExt, folderAttempt])

  const selected = sources[selectedIdx]

  const handleSelect = (path: string) => {
    onSelect(path, selected?.type === 'san' ? selected.volume.id : undefined)
    onClose()
  }

  const navigate = (path: string) => {
    if (path === sanPath) return
    setLoading(true)
    contents.current?.focus()
    setSanPath(path)
  }

  const handleSanFileClick = (entry: { name: string; is_dir: boolean }) => {
    const src = selected as { type: 'san'; volume: CoreSanVolume }
    if (entry.is_dir) {
      navigate(sanPath ? `${sanPath}/${entry.name}` : entry.name)
    } else {
      const filePath = sanPath ? `${sanPath}/${entry.name}` : entry.name
      handleSelect(`/vmm/san/${src.volume.name}/${filePath}`)
    }
  }

  const sanNavigateUp = () => {
    const parts = sanPath.split('/').filter(Boolean)
    parts.pop()
    navigate(parts.join('/'))
  }

  return (
    <Dialog open={open} onClose={onClose} title={title || 'Browse Storage'} width="max-w-2xl">
      <div className="space-y-4">
        {isCluster && <ClusterIdentity id={clusterId} />}
        {hostError && <p role="alert">{hostError}</p>}
        {/* Source selector */}
        <Select aria-label="Storage volume"
          options={sources.map((s, i) => ({
            value: String(i),
            label: s.type === 'pool'
              ? `${s.pool.name} (${s.pool.pool_type})`
              : `${s.volume.name} (CoreSAN)`,
          }))}
          value={String(selectedIdx)}
          onChange={(e) => { setLoading(true); setSelectedIdx(Number(e.target.value)); setSanPath('') }}
        />

        {/* SAN breadcrumb */}
        {selected?.type === 'san' && sanPath && (
          <div className="flex flex-wrap items-center gap-1 text-sm">
            <button aria-label="Parent folder" onClick={sanNavigateUp} className="text-vmm-text-muted hover:text-vmm-text cursor-pointer mr-1">
              <ArrowLeft size={14} />
            </button>
            <button onClick={() => navigate('')} className="text-vmm-accent hover:underline cursor-pointer font-medium">
              {selected.volume.name}
            </button>
            {sanPath.split('/').filter(Boolean).map((part, i, arr) => (
              <span key={i} className="flex min-w-0 items-center gap-1">
                <span className="text-vmm-text-muted">/</span>
                <button onClick={() => navigate(arr.slice(0, i + 1).join('/'))}
                  className="min-w-0 text-left wrap-anywhere text-vmm-accent hover:underline cursor-pointer">{part}</button>
              </span>
            ))}
          </div>
        )}

        {/* File list */}
        <div ref={contents} tabIndex={-1} role="group" aria-label="Folder contents" className="border border-vmm-border rounded-lg max-h-80 overflow-y-auto bg-vmm-bg-alt">
          {inventory === 'loading' ? (
            <p role="status" className="p-3">Loading volumes…</p>
          ) : inventory === 'failed' ? (
            <PickerRetry retry={() => { setInventory('loading'); retryVolumes(n => n + 1) }} />
          ) : loading ? (
            <div role="status" className="text-vmm-text-muted text-sm py-8 text-center">Loading folder…</div>
          ) : browseFailed ? (
            <PickerRetry folder retry={() => { setLoading(true); retryFolder(n => n + 1) }} />
          ) : selected?.type === 'pool' ? (
            // Local pool files
            files.length === 0 ? (
              <div className="text-vmm-text-muted text-sm py-8 text-center">No matching files found</div>
            ) : files.map((f, i) => (
              <div key={i}
                onClick={() => !f.is_dir && handleSelect(f.path)}
                className={`flex items-center gap-3 px-4 py-2.5 border-b border-vmm-border last:border-b-0
                  ${f.is_dir ? 'text-vmm-text-muted' : 'hover:bg-vmm-surface-hover cursor-pointer'}`}>
                {f.is_dir ? <Folder size={14} className="text-vmm-accent" /> : <File size={14} className="text-vmm-text-muted" />}
                <span className={`text-sm flex-1 ${f.is_dir ? 'text-vmm-accent font-medium' : 'text-vmm-text'}`}>{f.name}</span>
                {!f.is_dir && <span className="text-xs text-vmm-text-muted">{formatBytes(f.size_bytes)}</span>}
              </div>
            ))
          ) : selected?.type === 'san' ? (
            // CoreSAN volume files
            sanEntries.length === 0 ? (
              <div className="text-vmm-text-muted text-sm py-8 text-center">
                {sanPath ? 'Empty directory' : 'No files yet'}
              </div>
            ) : sanEntries.map((e, i) => (
              <button type="button" key={i}
                onClick={() => handleSanFileClick(e)}
                className="flex w-full flex-wrap items-center gap-2 px-3 py-2.5 border-b border-vmm-border last:border-b-0 hover:bg-vmm-surface-hover cursor-pointer">
                {e.is_dir
                  ? <Folder size={14} className="text-vmm-accent" />
                  : <File size={14} className="text-vmm-text-muted" />}
                <span className={`text-sm min-w-0 flex-1 text-left wrap-anywhere ${e.is_dir ? 'text-vmm-accent font-medium' : 'text-vmm-text'}`}>{e.name}</span>
                {!e.is_dir && <span className="text-xs text-vmm-text-muted shrink-0 max-sm:w-full max-sm:pl-6 text-left">{formatBytes(e.size_bytes)}</span>}
              </button>
            ))
          ) : (
            <div className="text-vmm-text-muted text-sm py-8 text-center">{isCluster ? 'No confirmed CoreSAN volume. Check the cluster, host, datastore registration and connection.' : 'No storage available'}</div>
          )}
        </div>

        <div className="flex justify-end">
          <Button variant="ghost" onClick={onClose}>Cancel</Button>
        </div>
      </div>
    </Dialog>
  )
}
