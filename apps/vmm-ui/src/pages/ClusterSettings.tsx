import { useState } from 'react'
import { Link } from 'react-router-dom'
import { Plus, Trash2, Shield, Activity } from 'lucide-react'
import { useClusterStore } from '../stores/clusterStore'
import useInventoryRefresh from '../hooks/useInventoryRefresh'
import useAccess from '../hooks/useAccess'
import Card from '../components/Card'

export default function ClusterSettings() {
  const { clusters, fetchClusters, createCluster, deleteCluster } = useClusterStore()
  const [showCreate, setShowCreate] = useState(false)
  const [name, setName] = useState('')
  const [description, setDescription] = useState('')
  const { admin } = useAccess()
  const [error, setError] = useState('')
  const status = useInventoryRefresh(fetchClusters, 15000)

  const handleCreate = async (e: React.FormEvent) => {
    e.preventDefault()
    if (!name.trim()) return setError('Enter a cluster name.')
    setError('')
    try { await createCluster(name.trim(), description) }
    catch { setError('Could not create cluster. Check its name and your permissions.'); return }
    setName(''); setDescription(''); setShowCreate(false)
  }

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap gap-3 items-center justify-between">
        <div>
          <h1 className="text-2xl font-bold text-vmm-text">Clusters</h1>
          <p className="text-sm text-vmm-text-muted mt-1">Group hosts and check restart HA and DRS settings.</p>
        </div>
        {admin && <div className="flex gap-3 items-center">
        <Link className="text-sm text-vmm-accent" to="/cluster/setup">Guided setup</Link>
        <button onClick={() => setShowCreate(true)}
          className="flex items-center gap-2 px-4 py-2 bg-vmm-accent hover:bg-vmm-accent-hover text-white rounded-lg text-sm font-medium">
          <Plus size={16} /> New Cluster
        </button></div>}
      </div>

      {status === 'loading' && <p role="status">Loading clusters…</p>}
      {status === 'error' && <p role="alert">Cannot load clusters. Retrying…</p>}
      {status === 'ready' && !clusters.length && <p>No clusters yet. {admin ? 'Create a cluster before registering hosts.' : 'Contact a cluster administrator.'}</p>}
      {error && <p role="alert" className="text-vmm-danger">{error}</p>}
      {admin && showCreate && (
        <Card>
          <form onSubmit={handleCreate} className="p-4 space-y-3">
            <input type="text" value={name} onChange={e => setName(e.target.value)} placeholder="Cluster name"
              className="w-full px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm" required />
            <input type="text" value={description} onChange={e => setDescription(e.target.value)} placeholder="Description (optional)"
              className="w-full px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm" />
            <div className="flex gap-2 justify-end">
              <button type="button" onClick={() => setShowCreate(false)}
                className="px-4 py-2 text-sm text-vmm-text-muted hover:text-vmm-text">Cancel</button>
              <button type="submit" className="px-4 py-2 bg-vmm-accent text-white rounded-lg text-sm font-medium">Create</button>
            </div>
          </form>
        </Card>
      )}

      <div className="space-y-3">
        {clusters.map(cluster => (
          <Card key={cluster.id}>
            <div>
              <div className="flex items-center justify-between mb-2">
                <h3 className="font-semibold text-vmm-text"><Link to={`/cluster/detail/${cluster.id}`}>{cluster.name}</Link></h3>
                {admin && <button title="Delete cluster" onClick={() => { if (confirm(`Delete cluster "${cluster.name}"?`)) deleteCluster(cluster.id).catch(() => setError('Could not delete cluster. Check its hosts and permissions.')) }}
                  className="text-vmm-text-muted hover:text-vmm-danger"><Trash2 size={14} /></button>}
              </div>
              {cluster.description && <p className="text-sm text-vmm-text-muted mb-3">{cluster.description}</p>}
              <div className="flex flex-wrap items-center gap-4 text-xs text-vmm-text-dim">
                <span>{cluster.host_count} hosts</span>
                <span>{cluster.vm_count} VMs</span>
                <span className="flex items-center gap-1">
                  <Shield size={11} className={cluster.ha_enabled ? 'text-vmm-success' : 'text-vmm-text-muted'} />
                  Restart HA {cluster.ha_enabled ? 'On' : 'Off'}
                </span>
                <span className="flex items-center gap-1">
                  <Activity size={11} className={cluster.drs_enabled ? 'text-vmm-accent' : 'text-vmm-text-muted'} />
                  DRS {cluster.drs_enabled ? 'On' : 'Off'}
                </span>
              </div>
            </div>
          </Card>
        ))}
      </div>
    </div>
  )
}
