import { useEffect, useState } from 'react'
import { useNavigate } from 'react-router-dom'
import { Plus, Trash2, Shield, Activity } from 'lucide-react'
import { useClusterStore } from '../stores/clusterStore'
import Card from '../components/Card'
import Button from '../components/Button'
import TextInput from '../components/TextInput'
import ConfirmDialog from '../components/ConfirmDialog'
import { toast } from '../stores/toastStore'
import { errorMessage } from '../utils/errors'

export default function ClusterSettings() {
  const { clusters, fetchClusters, createCluster, deleteCluster } = useClusterStore()
  const [showCreate, setShowCreate] = useState(false)
  const [name, setName] = useState('')
  const [description, setDescription] = useState('')
  const [confirmDelete, setConfirmDelete] = useState<null | { id: string; name: string }>(null)
  const navigate = useNavigate()

  useEffect(() => { fetchClusters() }, [])

  const handleCreate = async (e: React.FormEvent) => {
    e.preventDefault()
    try {
      await createCluster(name, description)
      setName(''); setDescription(''); setShowCreate(false)
    } catch (e) {
      toast.error(errorMessage(e))
    }
  }

  const handleDelete = async () => {
    if (!confirmDelete) return
    try {
      await deleteCluster(confirmDelete.id)
    } catch (e) {
      toast.error(errorMessage(e))
    } finally {
      setConfirmDelete(null)
    }
  }

  return (
    <div className="space-y-5">
      <div className="flex items-start justify-between">
        <div>
          <h1 className="text-2xl font-bold text-vmm-text">Clusters</h1>
          <p className="text-sm text-vmm-text-muted mt-1">Manage logical clusters and their HA/DRS settings</p>
        </div>
        <Button onClick={() => setShowCreate(true)} icon={<Plus size={16} />}>New Cluster</Button>
      </div>

      {showCreate && (
        <Card>
          <form onSubmit={handleCreate} className="p-4 space-y-3">
            <TextInput type="text" value={name} onChange={e => setName(e.target.value)} placeholder="Cluster name" required />
            <TextInput type="text" value={description} onChange={e => setDescription(e.target.value)} placeholder="Description (optional)" />
            <div className="flex gap-2 justify-end">
              <Button type="button" variant="ghost" onClick={() => setShowCreate(false)}>Cancel</Button>
              <Button type="submit">Create</Button>
            </div>
          </form>
        </Card>
      )}

      <div className="space-y-3">
        {clusters.map(cluster => (
          <Card key={cluster.id}>
            <div className="p-4 cursor-pointer hover:bg-vmm-surface-hover rounded-lg transition-colors"
              onClick={() => navigate(`/cluster/detail/${cluster.id}`)}>
              <div className="flex items-center justify-between mb-2">
                <h3 className="font-semibold text-vmm-text">{cluster.name}</h3>
                <button onClick={(e) => { e.stopPropagation(); setConfirmDelete({ id: cluster.id, name: cluster.name }) }}
                  className="text-vmm-text-muted hover:text-vmm-danger"><Trash2 size={14} /></button>
              </div>
              {cluster.description && <p className="text-sm text-vmm-text-muted mb-3">{cluster.description}</p>}
              <div className="flex items-center gap-4 text-xs text-vmm-text-dim">
                <span>{cluster.host_count} hosts</span>
                <span>{cluster.vm_count} VMs</span>
                <span className="flex items-center gap-1">
                  <Shield size={11} className={cluster.ha_enabled ? 'text-vmm-success' : 'text-vmm-text-muted'} />
                  HA {cluster.ha_enabled ? 'On' : 'Off'}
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

      <ConfirmDialog
        open={confirmDelete !== null}
        title="Delete Cluster"
        message={confirmDelete ? `Delete cluster "${confirmDelete.name}"? This cannot be undone.` : ''}
        confirmLabel="Delete"
        danger
        onConfirm={handleDelete}
        onCancel={() => setConfirmDelete(null)}
      />
    </div>
  )
}
