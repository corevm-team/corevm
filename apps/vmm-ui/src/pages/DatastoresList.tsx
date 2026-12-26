import useAccess from '../hooks/useAccess'
import { useEffect, useRef, useState } from 'react'
import { HardDrive, Plus } from 'lucide-react'
import { useClusterStore } from '../stores/clusterStore'
import Card from '../components/Card'
import { formatBytes } from '../utils/format'

import InventoryTable, { StateLabel } from '../components/InventoryTable'
import useInventoryRefresh from '../hooks/useInventoryRefresh'
import { useSearchParams } from 'react-router-dom'

export default function DatastoresList() {
  const { operator } = useAccess()
  const { datastores, fetchDatastores, clusters, fetchClusters, createDatastore } = useClusterStore()
  const opener = useRef<HTMLButtonElement>(null)
  const [showCreate, setShowCreate] = useState(false)
  const [error, setError] = useState('')
  const [form, setForm] = useState({ name: '', store_type: 'nfs', mount_source: '', mount_opts: '', mount_path: '', cluster_id: '' })

  const state = useInventoryRefresh(fetchDatastores, 15000)
  const [params, setParams] = useSearchParams()
  const id = params.get('id')
  useEffect(() => { fetchClusters().catch(() => {}) }, [fetchClusters])

  function closeForm() {
    setShowCreate(false)
    setError('')
    opener.current?.focus()
  }

  const handleCreate = async (e: React.FormEvent) => {
    e.preventDefault()
    setError('')
    try {
      await createDatastore({ ...form, cluster_id: form.cluster_id || clusters[0]?.id })
    } catch {
      setError('Cannot create datastore. Check the mount settings and access rights.')
      return
    }
    closeForm()
    setForm({ name: '', store_type: 'nfs', mount_source: '', mount_opts: '', mount_path: '', cluster_id: clusters[0]?.id || '' })
  }

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap gap-3 items-center justify-between">
        <div>
          <h1 className="text-2xl font-bold text-vmm-text">Datastores</h1>

        </div>
        {operator && <button ref={opener} aria-expanded={showCreate} onClick={() => showCreate ? closeForm() : setShowCreate(true)}
          className="flex items-center gap-2 px-4 py-2 bg-vmm-accent hover:bg-vmm-accent-hover text-white rounded-lg text-sm font-medium">
          <Plus size={16} /> New Datastore
        </button>}
      </div>

      {operator && showCreate && (
        <Card>
          <form onKeyDown={event => { if (event.key === 'Escape') closeForm() }} onSubmit={handleCreate} className="p-4 space-y-3">
            {error && <p role="alert" className="text-sm text-vmm-danger">{error}</p>}
            <div className="grid grid-cols-1 sm:grid-cols-2 gap-3 text-sm [&_label]:grid [&_label]:gap-1 [&_label]:min-w-0">
              <label>Datastore name
                <input autoFocus type="text" value={form.name} onChange={e => setForm({ ...form, name: e.target.value })}
                  placeholder="Datastore name" className="px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm" required />
              </label>
              <label>Storage type
                <select value={form.store_type} onChange={e => setForm({ ...form, store_type: e.target.value })}
                  className="px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm">
                  <option value="nfs">NFS</option>
                  <option value="cephfs">CephFS</option>
                  <option value="glusterfs">GlusterFS</option>
                </select>
              </label>
              <label>Mount source
                <input type="text" value={form.mount_source} onChange={e => setForm({ ...form, mount_source: e.target.value })}
                  placeholder="Mount source (e.g. server:/export)" className="px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm" required />
              </label>
              <label>Mount path
                <input type="text" value={form.mount_path} onChange={e => setForm({ ...form, mount_path: e.target.value })}
                  placeholder="Mount path (e.g. /vmm/datastores/ds1)" className="px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm" required />
              </label>
              <label>Mount options
                <input type="text" value={form.mount_opts} onChange={e => setForm({ ...form, mount_opts: e.target.value })}
                  placeholder="Mount options (optional)" className="px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm" />
              </label>
              <label>Cluster
                <select value={form.cluster_id || clusters[0]?.id || ''} onChange={e => setForm({ ...form, cluster_id: e.target.value })}
                  className="px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm">
                  {clusters.map(c => <option key={c.id} value={c.id}>{c.name}</option>)}
                </select>
              </label>
            </div>
            {!clusters.length && <p role="status">A cluster is required. Check cluster availability and access.</p>}
            <div className="flex flex-wrap gap-2 justify-end">
              <button type="button" onClick={closeForm} className="px-4 py-2 text-sm text-vmm-text-muted">Cancel</button>
              <button disabled={!clusters.length} type="submit" className="px-4 py-2 bg-vmm-accent text-white rounded-lg text-sm font-medium">Create</button>
            </div>
          </form>
        </Card>
      )}

      {id && <button className="text-vmm-accent text-sm" onClick={() => setParams({})}>Show all datastores</button>}
      {state === 'ready' ? <InventoryTable key={id} label="datastores"
        empty={id ? 'Datastore not found. Check the link or show all datastores.' : 'No datastores to display.'} items={id ? datastores.filter(d => d.id === id) : datastores}
        status={d => d.status} search={d => [d.name, d.mount_path, d.mount_source, d.store_type, d.id].join(' ')}
        columns={[
          ['Datastore', d => <span className="flex items-center gap-2"><HardDrive size={16} />{d.name}</span>],
          ['Status', d => <StateLabel value={d.status} />],
          ['Type', d => d.store_type.toUpperCase()],
          ['Mount', d => <div>{d.mount_source}<div className="text-vmm-text-muted">{d.mount_path}</div></div>],
          ['Capacity used', d => d.total_bytes > 0 && Number.isFinite(d.free_bytes) && d.free_bytes >= 0 && d.free_bytes <= d.total_bytes ? <div>
            {formatBytes(d.total_bytes - d.free_bytes)} / {formatBytes(d.total_bytes)}
            <progress className="block w-full h-2 accent-vmm-accent" value={d.total_bytes - d.free_bytes} max={d.total_bytes} />
          </div> : '—'],
          ['Hosts mounted', d => Array.isArray(d.host_mounts) ? `${d.host_mounts.filter(m => m?.mounted).length} / ${d.host_mounts.length}` : '—'],
        ]} /> : <p role="status">{state === 'error' ? 'Cannot load datastores. Retrying…' : 'Loading datastores…'}</p>}
    </div>
  )
}
