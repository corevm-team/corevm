import { registeredVolumes } from '../api/registeredVolumes'
import { pathPart, volumeQuery } from '../api/coreSan'
import axios from 'axios'
import { useLayoutEffect, useRef, useState } from 'react'
import { Boxes, HardDrive } from 'lucide-react'
import api from '../api/client'
import type { StoragePool, CoreSanVolume } from '../api/types'
import { formatBytes } from '../utils/format'
import Dialog from './Dialog'
import FormField from './FormField'
import TextInput from './TextInput'
import Button from './Button'

interface Props {
  open: boolean
  onClose: () => void
  vmName: string
  vmId: string
  /** Called with the created disk path */
  onCreated: (path: string, volumeId?: string) => void
  /** In cluster mode: only show pools accessible by all hosts in this cluster */
  clusterId?: string
  hostId?: string
}

type StorageTarget =
  | { type: 'pool'; pool: StoragePool }
  | { type: 'san'; volume: CoreSanVolume }

export default function CreateDiskDialog({ open, onClose, vmName, vmId, onCreated, clusterId, hostId }: Props) {
  const [targets, setTargets] = useState<StorageTarget[]>([])
  const [selectedIdx, setSelectedIdx] = useState(0)
  const [sizeGb, setSizeGb] = useState(32)
  const [error, setError] = useState('')
  const [saving, setSaving] = useState(false)

  const lifetime = useRef<AbortController | null>(null)
  useLayoutEffect(() => {
    if (!open) return
    const controller = new AbortController()
    lifetime.current = controller
    const { signal } = controller
    const results: StorageTarget[] = []

    const fetchPools = async () => {
      // The local disk creation endpoint exists only on vmm-server.
      if (clusterId) return
      try {
        const params = clusterId ? `?cluster_id=${encodeURIComponent(clusterId)}` : ''
        const { data } = await api.get<StoragePool[]>(`/api/storage/pools${params}`)
        for (const p of data.filter(p => p.total_bytes > 0)) {
          results.push({ type: 'pool', pool: p })
        }
      } catch { /* no pools available */ }
    }

    const fetchSanVolumes = async () => {
      try {
        const sanBase = clusterId ? '/api/san' : `${window.location.protocol}//${window.location.hostname}:7443/api`
        const vols: CoreSanVolume[] = clusterId
          ? await registeredVolumes(clusterId, hostId, signal)
          : await fetch(`${sanBase}/volumes`).then(r => r.json())
        for (const v of vols.filter(v => v.status === 'online')) {
          results.push({ type: 'san', volume: v })
        }
      } catch { /* SAN not available */ }
    }

    Promise.all([fetchPools(), fetchSanVolumes()]).then(() => {
      if (signal.aborted) return
      setTargets(results)
      setSelectedIdx(index => index < results.length ? index : 0)
    })
    return () => controller.abort()
  }, [open, clusterId, hostId])

  const selected = targets[selectedIdx]
  const safeName = vmName.replace(/\s/g, '_').replace(/\//g, '_').toLowerCase()

  const previewPath = selected
    ? selected.type === 'pool'
      ? `${selected.pool.path}/${safeName}/disk.raw`
      : `/vmm/san/${selected.volume.name}/${safeName}/disk.raw`
    : '—'

  const freeBytes = selected
    ? selected.type === 'pool'
      ? selected.pool.free_bytes
      : selected.volume.free_bytes
    : 0

  const handleCreate = async () => {
    const signal = lifetime.current?.signal
    if (!signal || signal.aborted || saving) return
    if (!selected) { setError('Select a storage target'); return }
    if (sizeGb < 1 || sizeGb > 2048) { setError('Choose a size between 1 and 2048 GB'); return }
    setSaving(true)
    setError('')

    try {
      if (selected.type === 'pool') {
        const { data } = await api.post('/api/storage/vm-disk', {
          vm_name: vmName, vm_id: vmId, size_gb: sizeGb, pool_id: selected.pool.id,
        })
        onCreated(data.path)
      } else {
        // Create disk on CoreSAN volume — server-side allocation (not from browser)
        const sanBase = clusterId ? '/api/san' : `${window.location.protocol}//${window.location.hostname}:7443/api`
        const dirPath = `${safeName}`
        const diskPath = `${dirPath}/disk.raw`

        // Use the allocate-disk endpoint which creates the file server-side with full size
        const allocUrl = `${sanBase}/volumes/${selected.volume.id}/allocate-disk`
        if (clusterId) {
          if (!pathPart(safeName)) { setError('Choose a machine name suitable for a disk folder.'); return }
          const live = await registeredVolumes(clusterId, hostId, signal)
          if (signal.aborted) return
          if (!live.some(v => v.id === selected.volume.id && v.name === selected.volume.name)) {
            setError('CoreSAN registration changed. Close and reopen this dialog to check the available volumes.')
            return
          }
          await api.post(allocUrl, { path: diskPath, size_gb: sizeGb }, {
            signal, params: volumeQuery(clusterId, selected.volume.name),
          })
          if (signal.aborted) return
        } else {
          const response = await fetch(allocUrl, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ path: diskPath, size_gb: sizeGb }),
          })
          if (!response.ok) throw new Error('Disk allocation failed')
        }
        onCreated(`/vmm/san/${selected.volume.name}/${diskPath}`, selected.volume.id)
      }
      onClose()
    } catch (e) {
      if (signal.aborted) return
      setError(axios.isAxiosError(e) ? e.response?.data?.error || e.message : 'Failed to create disk')
    } finally {
      if (!signal.aborted) setSaving(false)
    }
  }

  return (
    <Dialog open={open} onClose={() => { if (!saving) onClose() }} title="Create VM Disk" width="max-w-lg">
      <div className="space-y-4">
        <FormField label="Storage Target">
          <div className="space-y-1.5 max-h-48 overflow-y-auto">
            {targets.length === 0 && (
              <p className="text-sm text-vmm-text-muted py-3 text-center">{clusterId ? 'No confirmed CoreSAN volume. Check the cluster, host, datastore registration and connection.' : 'No storage targets available'}</p>
            )}
            {targets.map((t, i) => {
              const isSan = t.type === 'san'
              const name = isSan ? t.volume.name : t.pool.name
              const free = isSan ? t.volume.free_bytes : t.pool.free_bytes
              const total = isSan ? t.volume.total_bytes : t.pool.total_bytes
              const label = isSan ? 'CoreSAN' : t.pool.pool_type
              return (
                <label key={i} className={`flex items-center gap-3 p-2.5 rounded-lg border cursor-pointer transition-colors
                  ${selectedIdx === i ? 'bg-vmm-accent/5 border-vmm-accent/30' : 'border-vmm-border hover:border-vmm-accent/20'}`}>
                  <input type="radio" name="storage-target" checked={selectedIdx === i}
                    onChange={() => setSelectedIdx(i)} className="accent-vmm-accent" />
                  {isSan
                    ? <Boxes size={14} className="text-vmm-accent flex-shrink-0" />
                    : <HardDrive size={14} className="text-vmm-text-muted flex-shrink-0" />}
                  <div className="flex-1 min-w-0">
                    <div className="flex items-center gap-2">
                      <span className="text-sm text-vmm-text font-medium truncate">{name}</span>
                      <span className="text-[10px] px-1.5 py-0.5 rounded bg-vmm-surface border border-vmm-border text-vmm-text-muted uppercase font-bold">
                        {label}
                      </span>
                    </div>
                    <span className="text-[10px] text-vmm-text-muted">
                      {formatBytes(free)} free of {formatBytes(total)}
                    </span>
                  </div>
                </label>
              )
            })}
          </div>
        </FormField>

        <FormField label="Disk Size (GB)">
          <TextInput aria-label="Disk size in GB" type="number" min={1} max={2048} value={sizeGb}
            onChange={(e) => setSizeGb(parseInt(e.target.value) || 1)} />
          {freeBytes > 0 && sizeGb * 1024 * 1024 * 1024 > freeBytes && (
            <p className="text-[10px] text-vmm-warning mt-1">
              Warning: requested size exceeds available space ({formatBytes(freeBytes)} free)
            </p>
          )}
        </FormField>

        <div className="bg-vmm-bg-alt border border-vmm-border rounded-lg px-4 py-3">
          <div className="text-xs text-vmm-text-muted">Disk will be created at:</div>
          <div className="text-sm text-vmm-text font-mono mt-1 wrap-anywhere">{previewPath}</div>
        </div>

        {error && <div role="alert" className="text-xs text-vmm-danger">{error}</div>}

        <div className="flex justify-end gap-3 pt-2">
          <Button variant="ghost" disabled={saving} onClick={onClose}>Cancel</Button>
          <Button variant="primary" onClick={handleCreate} disabled={saving || targets.length === 0}>
            {saving ? 'Creating...' : `Create ${sizeGb} GB Disk`}
          </Button>
        </div>
      </div>
    </Dialog>
  )
}
