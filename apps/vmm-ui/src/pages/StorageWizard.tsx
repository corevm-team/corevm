import { pathPart, volumeUuid } from '../api/coreSan'
import { useEffect, useRef, useState } from 'react'
import { Link, useNavigate, useSearchParams } from 'react-router-dom'
import api from '../api/client'
import type { CoreSanVolume } from '../api/types'
import { useClusterStore } from '../stores/clusterStore'
import Button from '../components/Button'
import useAccess from '../hooks/useAccess'

const field = 'w-full min-w-0 px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg'
function validVolume(v: CoreSanVolume) {
  return volumeUuid(v?.id) && pathPart(v.name)
}

interface Props {
  guided?: boolean
  onCancel: () => void
  onRegistered: () => void
}

export function CoreSanRegistration({ guided = false, onCancel, onRegistered }: Props) {
  const { clusters, hosts, fetchClusters, fetchHosts } = useClusterStore()
  const [params, setParams] = useSearchParams()
  const [clusterId, setClusterId] = useState(params.get('cluster') || '')
  const [volumes, setVolumes] = useState<CoreSanVolume[]>([])
  const [volumeState, setVolumeState] = useState<'loading' | 'ready' | 'error'>('loading')
  const [volumeAttempt, setVolumeAttempt] = useState(0)
  const [volumeId, setVolumeId] = useState('')
  const [name, setName] = useState('')
  const [selected, setSelected] = useState<string[]>([])
  const [load, setLoad] = useState<'loading' | 'ready' | 'error'>('loading')
  const [attempt, setAttempt] = useState(0)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState('')
  const [review, setReview] = useState(false)
  const heading = useRef<HTMLHeadingElement>(null)
  useEffect(() => { heading.current?.focus() }, [review])

  useEffect(() => {
    const controller = new AbortController()
    Promise.all([fetchClusters(), fetchHosts()])
      .then(() => { if (!controller.signal.aborted) setLoad('ready') })
      .catch(() => { if (!controller.signal.aborted) setLoad('error') })
    return () => controller.abort()
  }, [attempt, fetchClusters, fetchHosts])

  const cluster = clusters.find(c => c.id === clusterId)
  const activeCluster = load === 'ready' ? cluster?.id : undefined
  useEffect(() => {
    if (!activeCluster) return
    const controller = new AbortController()
    api.get<CoreSanVolume[]>('/api/san/volumes', {
      params: { cluster_id: activeCluster }, signal: controller.signal, timeout: 15000,
    }).then(({ data }) => {
      if (controller.signal.aborted) return
      if (!Array.isArray(data) || !data.every(validVolume) ||
        new Set(data.map(v => v.id)).size !== data.length ||
        new Set(data.map(v => v.name)).size !== data.length) throw Error()
      setVolumes(data)
      setVolumeState('ready')
    }).catch(() => { if (!controller.signal.aborted) setVolumeState('error') })
    return () => controller.abort()
  }, [activeCluster, volumeAttempt])

  const eligible = hosts.filter(h => cluster && h.cluster_id === cluster.id && h.san_enabled === true)
  const volume = volumes.find(v => v.id === volumeId)
  const path = volume ? '/vmm/san/' + volume.name : ''
  const targets = eligible.filter(h => selected.includes(h.id))
  const distinct = new Set(targets.map(h => h.san_node_id)).size === targets.length
  const valid = volumeState === 'ready' && volume?.status === 'online' && distinct && load === 'ready' && cluster && volume && name.trim() && selected.length &&
    targets.length === selected.length && targets.every(h => h.status === 'online' && h.san_node_id?.trim())

  async function submit() {
    if (!valid || !volume || saving) return
    setError('')
    if (guided && !review) { setReview(true); return }
    setSaving(true)
    const common = { cluster_id: clusterId, mount_path: path, host_ids: selected }
    try {
      const response = guided
        ? await api.post('/api/storage/wizard/setup', { ...common, datastore_name: name.trim(), fs_type: 'coresan',
          coresan_volume_id: volume.id, coresan_volume_name: volume.name })
        : await api.post('/api/storage/datastores', { ...common, name: name.trim(), store_type: 'coresan',
          mount_source: 'coresan://' + volume.id, mount_opts: '' })
      if (!response.data?.id || (guided && response.data.ok !== true)) throw Error()
      onRegistered()
    } catch {
      setError('Registration was not confirmed. Check the inventory before retrying. Verify permissions and the same volume UUID and name on every selected host.')
      setSaving(false)
    }
  }

  return <form className="p-4 space-y-4 text-sm [overflow-wrap:anywhere]" onSubmit={e => { e.preventDefault(); void submit() }}
    onKeyDown={e => { if (e.key === 'Escape' && !saving) onCancel() }}>
    <h2 tabIndex={-1} ref={heading} className="text-lg font-semibold">{review ? 'Review CoreSAN registration' : 'Register a CoreSAN volume'}</h2>
    <p>Register existing storage in the cluster inventory. The controller checks the volume UUID and name on each selected host. Nothing is installed or mounted.</p>
    {load === 'loading' && <p role="status">Loading clusters and hosts…</p>}
    {load === 'error' && <div role="alert">Cannot verify the CoreSAN inventory. <Button type="button" onClick={() => { setLoad('loading'); setAttempt(n => n + 1) }}>Retry</Button></div>}
    {load === 'ready' && (review ? <div className="space-y-2">
      <p>Datastore · {name.trim()}</p><p>Cluster · {cluster?.name} · {clusterId}</p>
      <p>Hosts · {targets.map(h => h.hostname + ' (' + h.id + ')').join(', ')}</p>
      {!valid && <p role="alert">The selected hosts or cluster changed. Go back and check the selection.</p>}
    </div> : <fieldset disabled={saving} className="min-w-0 space-y-3">
      <label className="block">Datastore name<input className={field} value={name} onChange={e => setName(e.target.value)} required /></label>
      <label className="block">Cluster<select className={field} value={cluster?.id || ''} onChange={e => {
        const next = new URLSearchParams(params)
        if (e.target.value) next.set('cluster', e.target.value)
        else next.delete('cluster')
        setParams(next, { replace: true })
        setClusterId(e.target.value); setVolumes([]); setVolumeState('loading'); setSelected([]); setVolumeId(''); setError('')
      }} required>
        <option value="">Select a cluster</option>
        {clusters.map(c => <option key={c.id} value={c.id}>{c.name} · {c.id}</option>)}
      </select></label>
      {clusterId && !cluster && <p role="alert">Cluster {clusterId} is unavailable. Select another cluster explicitly.</p>}
      {!clusters.length && <p>No clusters available. Check access or create a cluster first.</p>}
      <label className="block">CoreSAN volume<select className={field} disabled={!cluster || volumeState !== 'ready'} required value={volumeId} onChange={e => setVolumeId(e.target.value)}>
        <option value="">Select an existing volume</option>
        {volumes.map(v => <option key={v.id} value={v.id} disabled={v.status !== 'online'}>{v.name} · {v.status || 'unknown'} · {v.id}</option>)}
      </select></label>
      {!cluster && <p>Choose a cluster to load its CoreSAN volumes.</p>}
      {cluster && volumeState === 'loading' && <p role="status">Loading CoreSAN volumes…</p>}
      {cluster && volumeState === 'error' && <div role="alert">Cannot verify CoreSAN volumes in this cluster.
        <Button type="button" onClick={() => { setVolumeState('loading'); setVolumeAttempt(n => n + 1) }}>Retry</Button>
      </div>}
      {cluster && volumeState === 'ready' && !volumes.length && <p>No CoreSAN volumes available.</p>}
      {!!volumes.length && !volumes.some(v => v.status === 'online') && <p role="status">No online volumes. Check CoreSAN health before registering.</p>}
      <p>To create a volume first, open CoreSAN and choose New Volume. Return here to register it.</p>
      <Link to={clusterId ? '/storage/coresan?' + new URLSearchParams({ cluster_id: clusterId }) : '/storage/coresan'} className="inline-block text-vmm-accent">Open CoreSAN to manage volumes</Link>
      {cluster && <fieldset className="min-w-0"><legend>Select at least one online CoreSAN host</legend>
        {!eligible.length && <p role="status">No registered CoreSAN hosts in this cluster.</p>}
        {eligible.map(h => <label key={h.id} className="flex items-center gap-2 min-h-11">
          <input type="checkbox" checked={selected.includes(h.id)} disabled={(h.status !== 'online' || !h.san_node_id?.trim()) && !selected.includes(h.id)}
            onChange={e => setSelected(e.target.checked ? [...selected, h.id] : selected.filter(id => id !== h.id))} />
          {h.hostname} · {h.status}{!h.san_node_id?.trim() && ' · Missing CoreSAN node ID'}
        </label>)}
        {!distinct && <p role="alert">Choose hosts with distinct CoreSAN node IDs.</p>}
      </fieldset>}
    </fieldset>)}
    {cluster && volume && <div className="space-y-1 bg-vmm-bg p-3 rounded-lg"><p>Volume · {volume.name}</p><p>UUID · {volume.id}</p><p>Inventory path · {path}</p></div>}
    <p className="text-vmm-text-muted">Inventory and mount paths cannot prove disk identity. Migration requires verified CoreSAN identity for every disk slot and exclusive write access.</p>
    {error && <p role="alert" className="text-vmm-danger">{error}</p>}
    <div className="flex flex-wrap gap-2">
      <Button type="button" variant="ghost" disabled={saving} onClick={onCancel}>Cancel</Button>
      {review && <Button type="button" variant="outline" disabled={saving} onClick={() => { setReview(false); setError('') }}>Back</Button>}
      <Button type="submit" disabled={!valid || saving}>{saving ? 'Checking hosts…' : guided && !review ? 'Review registration' : 'Register datastore'}</Button>
    </div>
  </form>
}

export default function StorageWizard() {
  const navigate = useNavigate()
  const { admin } = useAccess()
  const [params] = useSearchParams()
  return <div className="max-w-2xl mx-auto space-y-3">
    <h1 className="text-2xl font-bold">CoreSAN storage wizard</h1>
    {admin ? <>
      <Link className="text-vmm-accent" to={'/cluster/datastores?new=1&cluster=' + encodeURIComponent(params.get('cluster') || '')}>Use direct registration</Link>
      <CoreSanRegistration guided onCancel={() => navigate('/storage/overview')}
        onRegistered={() => navigate('/cluster/datastores', { replace: true })} />
    </> : <p role="status">Administrator access is required for guided registration.</p>}
  </div>
}
