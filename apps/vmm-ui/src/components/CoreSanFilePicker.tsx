/**
 * CoreSAN file picker — select a file from a CoreSAN volume.
 * Used in VM Create for selecting ISOs and disk images from CoreSAN storage.
 */
import { useEffect, useState } from 'react'
import { Folder, File, ArrowLeft, Boxes } from 'lucide-react'
import type { CoreSanVolume } from '../api/types'
import Dialog from './Dialog'
import Button from './Button'
import Select from './Select'
import { formatBytes } from '../utils/format'
import VolumeScope from './coresan/VolumeScope'
import { adminVolumeUrl, pathPart, volumeUuid } from '../api/coreSan'
import api from '../api/client'

interface BrowseEntry {
  name: string
  is_dir: boolean
  size_bytes: number
  updated_at: string
}

interface Props {
  clusterId?: string
  open: boolean
  onClose: () => void
  title: string
  filterExt?: string
  onSelect: (fusePath: string) => void
}

const LOCAL_SAN_API = `${window.location.protocol}//${window.location.hostname}:7443`

export default function CoreSanFilePicker(props: Props) {
  if (!props.open) return null
  return <Dialog open onClose={props.onClose} title={props.title} width="max-w-3xl">
    <VolumeScope picker inherited={props.clusterId}>
      {clusterId => <PickerContents {...props} clusterId={clusterId} />}
    </VolumeScope>
    <div className="flex justify-end pt-1">
      <Button variant="ghost" onClick={props.onClose}>Cancel</Button>
    </div>
  </Dialog>
}

async function readList<T>(path: string, clusterId: string, signal: AbortSignal): Promise<T[]> {
  const data = clusterId
    ? (await api.get(adminVolumeUrl(path, clusterId), { signal })).data
    : await fetch(LOCAL_SAN_API + path, { signal }).then(r => {
        if (!r.ok) throw Error()
        return r.json()
      })
  if (!Array.isArray(data)) throw Error()
  return data
}

function PickerContents({ clusterId = '', onClose, filterExt, onSelect }: Props) {
  const [volumes, setVolumes] = useState<CoreSanVolume[]>()
  const [selectedVolume, setSelectedVolume] = useState('')
  const [currentPath, setCurrentPath] = useState('')
  const [listing, setListing] = useState<{ id: string, path: string, files: BrowseEntry[] | null }>()
  const [failed, setFailed] = useState(false)
  const loading = listing?.id !== selectedVolume || listing?.path !== currentPath
  const entries = listing?.files || []

  useEffect(() => {
    const controller = new AbortController()
    const { signal } = controller
    readList<CoreSanVolume>('/api/volumes', clusterId, signal).then(vols => {
      if (signal.aborted) return
      if (clusterId && vols.some(v => !volumeUuid(v?.id) || !pathPart(v.name) ||
        vols.filter(other => other?.id === v.id || other?.name === v.name).length !== 1)) throw Error()
      setVolumes(vols)
      if (vols.length) setSelectedVolume(vols[0].id)
    }).catch(() => { if (!signal.aborted) setFailed(true) })
    return () => controller.abort()
  }, [clusterId])

  useEffect(() => {
    if (!selectedVolume) return
    const controller = new AbortController()
    const { signal } = controller
    const suffix = currentPath ? '/' + encodeURIComponent(currentPath) : ''
    const path = '/api/volumes/' + encodeURIComponent(selectedVolume) + '/browse' + suffix
    readList<BrowseEntry>(path, clusterId, signal).then(files => {
      if (files.some(f => !pathPart(f?.name) || typeof f.is_dir !== 'boolean')) throw Error()
      if (!signal.aborted) setListing({ id: selectedVolume, path: currentPath, files })
    }).catch(() => {
      if (!signal.aborted) setListing({ id: selectedVolume, path: currentPath, files: null })
    })
    return () => controller.abort()
  }, [clusterId, selectedVolume, currentPath])

  if (failed) return <p role="alert">Cannot verify CoreSAN volumes. Check access and reopen the picker.</p>
  if (!volumes) return <p role="status">Loading volumes…</p>
  if (!volumes.length) return <p>No CoreSAN volumes available.</p>

  const navigateUp = () => {
    const parts = currentPath.split('/').filter(Boolean)
    parts.pop()
    setCurrentPath(parts.join('/'))
  }

  const selectFile = (name: string) => {
    // Build the FUSE mount path that vmm-server can access
    if (!volName) return
    const filePath = currentPath ? `${currentPath}/${name}` : name
    const fusePath = `/vmm/san/${volName}/${filePath}`
    onSelect(fusePath)
    onClose()
  }

  const pathParts = currentPath.split('/').filter(Boolean)
  const volName = volumes.find(v => v.id === selectedVolume)?.name

  const filteredEntries = filterExt
    ? entries.filter(e => e.is_dir || e.name.toLowerCase().endsWith(filterExt.toLowerCase()))
    : entries

  return (
    <div className="space-y-3">
      {/* Volume selector */}
      <div className="flex items-center gap-2">
        <Boxes size={16} className="text-vmm-accent shrink-0" />
        <Select aria-label="CoreSAN volume" value={selectedVolume} onChange={(e) => { setSelectedVolume(e.target.value); setCurrentPath('') }}
          options={volumes.map(v => ({ value: v.id, label: v.name }))} />
      </div>

      {/* Breadcrumb */}
      <div className="flex flex-wrap items-center gap-1 text-sm">
        {currentPath && (
          <button aria-label="Parent folder" onClick={navigateUp}
            className="text-vmm-text-muted hover:text-vmm-text cursor-pointer mr-1">
            <ArrowLeft size={14} />
          </button>
        )}
        <button onClick={() => setCurrentPath('')}
          className="text-vmm-accent hover:underline cursor-pointer font-medium">
          {volName || '/'}
        </button>
        {pathParts.map((part, i) => (
          <span key={i} className="flex items-center gap-1">
            <span className="text-vmm-text-muted">/</span>
            <button onClick={() => setCurrentPath(pathParts.slice(0, i + 1).join('/'))}
              className="text-vmm-accent hover:underline cursor-pointer">{part}</button>
          </span>
        ))}
      </div>

      {/* File list */}
      <div className="border border-vmm-border rounded-lg overflow-hidden max-h-[40vh] overflow-y-auto">
        {loading ? (
          <div className="text-center py-6 text-sm text-vmm-text-muted">Loading...</div>
        ) : listing?.files === null ? (
          <p role="alert">Cannot read this folder. Check the volume and permissions.</p>
        ) : filteredEntries.length === 0 ? (
          <div className="text-center py-6 text-sm text-vmm-text-muted">
            {entries.length === 0 ? 'Empty directory' : `No ${filterExt || ''} files here`}
          </div>
        ) : (
          <div className="divide-y divide-vmm-border/50">
            {filteredEntries.map(entry => (
              <button
                key={entry.name}
                onClick={() => entry.is_dir ? setCurrentPath(currentPath ? `${currentPath}/${entry.name}` : entry.name) : selectFile(entry.name)}
                className="w-full flex items-center gap-3 px-3 py-2.5 text-left hover:bg-vmm-surface-hover transition-colors cursor-pointer"
              >
                {entry.is_dir
                  ? <Folder size={14} className="text-vmm-accent shrink-0" />
                  : <File size={14} className="text-vmm-text-muted shrink-0" />}
                <span className={`text-sm flex-1 truncate ${entry.is_dir ? 'text-vmm-accent' : 'text-vmm-text'}`}>
                  {entry.name}
                </span>
                {!entry.is_dir && (
                  <span className="text-xs text-vmm-text-muted shrink-0">{formatBytes(entry.size_bytes)}</span>
                )}
              </button>
            ))}
          </div>
        )}
      </div>
    </div>
  )
}
