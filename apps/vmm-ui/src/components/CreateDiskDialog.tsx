import ClusterIdentity from './coresan/ClusterIdentity'
import PoolBrowser from './PoolBrowser'
import { allocationConfirmed, allocationFailure, allocationMessages, type AllocationIssue } from '../api/diskAllocation'
import { hostLostMessage, registeredVolumes, StorageHostLost } from '../api/registeredVolumes'
import { pathPart, volumeQuery } from '../api/coreSan'
import axios from 'axios'
import { useCallback, useId, useLayoutEffect, useRef, useState } from 'react'
import { Boxes, HardDrive } from 'lucide-react'
import api from '../api/client'
import type { Host, StoragePool, CoreSanVolume } from '../api/types'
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
  onHostLost?: (hosts: Host[]) => void
  hostId?: string
}

type StorageTarget =
  | { type: 'pool'; pool: StoragePool }
  | { type: 'san'; volume: CoreSanVolume }

export default function CreateDiskDialog({ open, onClose, vmName, vmId, onCreated, clusterId, hostId, onHostLost }: Props) {
  const [targets, setTargets] = useState<StorageTarget[]>([])
  const [selectedIdx, setSelectedIdx] = useState(0)
  const [sizeGb, setSizeGb] = useState(32)
  const [error, setError] = useState('')
  const [issue, setIssue] = useState<AllocationIssue>()
  const [checking, setChecking] = useState(false)
  const [checked, setChecked] = useState(false)
  const notice = useRef<HTMLDivElement>(null)
  const [fileName, setFileName] = useState('disk.raw')
  const [browse, setBrowse] = useState(false)
  const [saving, setSaving] = useState(false)

  const lostWhileBrowsing = useCallback((nodes: Host[]) => {
    setBrowse(false)
    setTargets([])
    setError(hostLostMessage)
    onHostLost?.(nodes)
  }, [onHostLost])

  const message = error || (issue && allocationMessages[issue])
  const locked = saving || checking || issue === 'unknown' || issue === 'registration'
  const fieldId = useId()
  const rejected = issue === 'exists' ? 'name' : issue === 'capacity' ? 'size' : undefined
  function fieldProps(field: 'name' | 'size') {
    return {
      id: fieldId + field,
      'aria-invalid': rejected === field || undefined,
      'aria-describedby': rejected === field ? fieldId + 'error' : undefined,
    }
  }
  useLayoutEffect(() => {
    if (!message || locked && rejected) return
    const target = rejected ? document.getElementById(fieldId + rejected) : notice.current
    target?.focus()
  }, [message, rejected, fieldId, locked])
  function clearIssue() {
    setIssue(undefined)
    setChecked(false)
    setError('')
  }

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
      } catch (reason) {
        if (signal.aborted || !clusterId) return
        if (reason instanceof StorageHostLost) onHostLost?.(reason.hosts)
        setError(reason instanceof StorageHostLost ? reason.message : 'Cannot verify CoreSAN storage. Check host connectivity and registration.')
      }
    }

    Promise.all([fetchPools(), fetchSanVolumes()]).then(() => {
      if (signal.aborted) return
      setTargets(results)
      setSelectedIdx(index => index < results.length ? index : 0)
    })
    return () => controller.abort()
  }, [open, clusterId, hostId, onHostLost])

  const selected = targets[selectedIdx]
  const safeName = vmName.replace(/\s/g, '_').replace(/\//g, '_').toLowerCase()

  const validFile = pathPart(fileName) && !fileName.includes('\\') && fileName.length > 4 && fileName.toLowerCase().endsWith('.raw')
  const previewPath = selected
    ? selected.type === 'pool'
      ? `${selected.pool.path}/${safeName}/${fileName}`
      : `/vmm/san/${selected.volume.name}/${safeName}/${fileName}`
    : '—'

  const freeBytes = selected
    ? selected.type === 'pool'
      ? selected.pool.free_bytes
      : selected.volume.free_bytes
    : 0

  async function checkPath() {
    const signal = lifetime.current?.signal
    if (!clusterId || !signal || signal.aborted || selected?.type !== 'san' || checking) return
    setChecking(true)
    setError('')
    try {
      const { id, name } = selected.volume
      const { data } = await api.get(`/api/san/volumes/${id}/browse/${encodeURIComponent(safeName)}`, {
        signal, params: volumeQuery(clusterId, name), timeout: 15000,
      })
      if (signal.aborted) return
      if (!Array.isArray(data) || data.some(entry => !pathPart(entry?.name) || typeof entry.is_dir !== 'boolean')) throw Error()
      const exists = data.some(entry => entry.name === fileName)
      setIssue(exists ? 'exists' : undefined)
      setChecked(!exists)
    } catch {
      if (!signal.aborted) setError('Cannot verify this path. Check the volume and connection before retrying.')
    } finally {
      if (!signal.aborted) setChecking(false)
    }
  }

  const handleCreate = async () => {
    const signal = lifetime.current?.signal
    if (!signal || signal.aborted || locked || !!rejected) return
    if (!selected) { setError('Select a storage target'); return }
    if (sizeGb < 1 || sizeGb > 2048) { setError('Choose a size between 1 and 2048 GB'); return }
    if (clusterId && !validFile) { setError('Enter a .raw file name without folder separators.'); return }
    setSaving(true)
    clearIssue()

    try {
      if (selected.type === 'pool') {
        const { data } = await api.post('/api/storage/vm-disk', {
          vm_name: vmName, vm_id: vmId, size_gb: sizeGb, pool_id: selected.pool.id,
        })
        onCreated(data.path)
      } else {
        // Create disk on CoreSAN volume — server-side allocation (not from browser)
        const sanBase = clusterId ? '/api/san' : `${window.location.protocol}//${window.location.hostname}:7443/api`
        const diskPath = `${safeName}/${fileName}`

        // The server reserves a new path and never resizes an existing image.
        const allocUrl = `${sanBase}/volumes/${selected.volume.id}/allocate-disk`
        if (clusterId) {
          if (!pathPart(safeName)) { setError('Choose a machine name suitable for a disk folder.'); return }
          const live = await registeredVolumes(clusterId, hostId, signal)
          if (signal.aborted) return
          if (!live.some(v => v.id === selected.volume.id && v.name === selected.volume.name)) {
            setIssue('registration')
            return
          }
          try {
            const { data } = await api.post(allocUrl, { path: diskPath, size_gb: sizeGb }, {
              signal, params: volumeQuery(clusterId, selected.volume.name), timeout: 30000,
            })
            if (signal.aborted) return
            if (!allocationConfirmed(data, selected.volume.id, diskPath, sizeGb)) {
              setIssue('unknown')
              return
            }
          } catch (e) {
            const response = axios.isAxiosError(e) ? e.response : undefined
            if (!signal.aborted) setIssue(allocationFailure(response?.status, response?.data))
            return
          }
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
      if (e instanceof StorageHostLost) {
        setTargets([])
        setError(e.message)
        onHostLost?.(e.hosts)
      } else if (clusterId) setIssue('registration')
      else setError(axios.isAxiosError(e) ? e.response?.data?.error || e.message : 'Failed to create disk')
    } finally {
      if (!signal.aborted) setSaving(false)
    }
  }

  return (<>
    <Dialog open={open} onClose={() => { if (!saving) onClose() }} title="Create VM Disk" width="max-w-lg">
      <div className="space-y-4">
        <ClusterIdentity id={clusterId} />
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
                  <input type="radio" disabled={locked} name="storage-target" checked={selectedIdx === i}
                    onChange={() => { setSelectedIdx(i); clearIssue() }} className="accent-vmm-accent" />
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

        {clusterId && <FormField label="Disk file name">
          <TextInput {...fieldProps('name')} aria-label="Disk file name" disabled={locked} value={fileName}
            onChange={event => { setFileName(event.target.value); if (issue !== 'capacity') clearIssue() }} />
          <p className="mt-1 text-xs text-vmm-text-muted">Use a new .raw file name. Existing disks are never overwritten.</p>
        </FormField>}
        <FormField label="Disk Size (GB)">
          <TextInput {...fieldProps('size')} aria-label="Disk size in GB" disabled={locked} type="number" min={1} max={2048} value={sizeGb}
            onChange={e => {
              const next = parseInt(e.target.value) || 1
              setSizeGb(next)
              if (issue === 'capacity' && next !== sizeGb) clearIssue()
            }} />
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

        {message && <div id={fieldId + 'error'} ref={notice} tabIndex={-1} role="alert" className="text-sm text-vmm-danger">{message}</div>}
        {checked && <p role="status">No entry found at this path. Review the name and size before creating the disk.</p>}
        {issue === 'unknown' && <Button disabled={checking} onClick={checkPath}>
          {checking ? 'Checking…' : 'Check disk path'}
        </Button>}
        {clusterId && selected?.type === 'san' && (
          <Button variant="outline" size="sm" disabled={saving || checking || issue === 'registration'} onClick={() => setBrowse(true)}>Browse existing disks</Button>
        )}

        <div className="flex flex-wrap justify-end gap-3 pt-2">
          <Button variant="ghost" disabled={saving} onClick={onClose}>Cancel</Button>
          <Button variant="primary" onClick={handleCreate} disabled={locked || !!rejected || targets.length === 0}>
            {saving ? 'Creating...' : `Create ${sizeGb} GB Disk`}
          </Button>
        </div>
      </div>
    </Dialog>
    {browse && clusterId && selected?.type === 'san' && <PoolBrowser open onClose={() => setBrowse(false)} pinned={selected.volume} onHostLost={lostWhileBrowsing}
      title="Select existing CoreSAN disk" filterExt=".raw" clusterId={clusterId} hostId={hostId}
      onSelect={(path, volume) => { onCreated(path, volume); onClose() }} />}
  </>)
}
