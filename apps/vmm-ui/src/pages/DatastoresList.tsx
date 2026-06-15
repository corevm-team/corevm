import { useEffect, useState } from 'react'
import { HardDrive, Plus, Server } from 'lucide-react'
import { useClusterStore } from '../stores/clusterStore'
import Card from '../components/Card'
import Button from '../components/Button'
import TextInput from '../components/TextInput'
import Select from '../components/Select'
import Badge from '../components/Badge'
import { formatBytes } from '../utils/format'
import { toast } from '../stores/toastStore'
import { errorMessage } from '../utils/errors'

export default function DatastoresList() {
  const { datastores, fetchDatastores, clusters, fetchClusters, createDatastore } = useClusterStore()
  const [showCreate, setShowCreate] = useState(false)
  const [form, setForm] = useState({ name: '', store_type: 'nfs', mount_source: '', mount_opts: '', mount_path: '', cluster_id: '' })

  useEffect(() => { fetchDatastores(); fetchClusters() }, [])
  useEffect(() => {
    if (clusters.length > 0 && !form.cluster_id) setForm(f => ({ ...f, cluster_id: clusters[0].id }))
  }, [clusters])

  const handleCreate = async (e: React.FormEvent) => {
    e.preventDefault()
    try {
      await createDatastore(form)
      setShowCreate(false)
      setForm({ name: '', store_type: 'nfs', mount_source: '', mount_opts: '', mount_path: '', cluster_id: clusters[0]?.id || '' })
    } catch (e) {
      toast.error(errorMessage(e))
    }
  }

  return (
    <div className="space-y-5">
      <div className="flex items-start justify-between">
        <div>
          <h1 className="text-2xl font-bold text-vmm-text">Datastores</h1>
          <p className="text-sm text-vmm-text-muted mt-1">Cluster-wide shared storage</p>
        </div>
        <Button icon={<Plus size={16} />} onClick={() => setShowCreate(true)}>New Datastore</Button>
      </div>

      {showCreate && (
        <Card>
          <form onSubmit={handleCreate} className="p-4 space-y-3">
            <div className="grid grid-cols-2 gap-3">
              <TextInput type="text" value={form.name} onChange={e => setForm({ ...form, name: e.target.value })}
                placeholder="Datastore name" required />
              <Select value={form.store_type} onChange={e => setForm({ ...form, store_type: e.target.value })}
                options={[
                  { value: 'nfs', label: 'NFS' },
                  { value: 'cephfs', label: 'CephFS' },
                  { value: 'glusterfs', label: 'GlusterFS' },
                ]} />
              <TextInput type="text" value={form.mount_source} onChange={e => setForm({ ...form, mount_source: e.target.value })}
                placeholder="Mount source (e.g. server:/export)" required />
              <TextInput type="text" value={form.mount_path} onChange={e => setForm({ ...form, mount_path: e.target.value })}
                placeholder="Mount path (e.g. /vmm/datastores/ds1)" required />
              <TextInput type="text" value={form.mount_opts} onChange={e => setForm({ ...form, mount_opts: e.target.value })}
                placeholder="Mount options (optional)" />
              <Select value={form.cluster_id} onChange={e => setForm({ ...form, cluster_id: e.target.value })}
                options={clusters.map(c => ({ value: c.id, label: c.name }))} />
            </div>
            <div className="flex gap-2 justify-end">
              <Button type="button" variant="ghost" onClick={() => setShowCreate(false)}>Cancel</Button>
              <Button type="submit">Create</Button>
            </div>
          </form>
        </Card>
      )}

      <div className="space-y-3">
        {datastores.map(ds => {
          const usedPct = ds.total_bytes > 0 ? Math.round(((ds.total_bytes - ds.free_bytes) / ds.total_bytes) * 100) : 0
          const hostMounts = ds.host_mounts ?? []
          return (
            <Card key={ds.id}>
              <div className="p-4">
                <div className="flex items-center justify-between mb-2">
                  <div className="flex items-center gap-2">
                    <HardDrive size={16} className="text-vmm-text-muted" />
                    <span className="font-semibold text-vmm-text">{ds.name}</span>
                    <span className="text-xs px-2 py-0.5 bg-vmm-surface rounded-full text-vmm-text-muted uppercase">{ds.store_type}</span>
                  </div>
                  <Badge tone={ds.status === 'online' ? 'success' : 'danger'} size="sm" dot>{ds.status}</Badge>
                </div>
                <div className="text-xs text-vmm-text-muted mb-2">{ds.mount_source} &rarr; {ds.mount_path}</div>
                <div className="w-full bg-vmm-bg rounded-full h-1.5 mb-2">
                  <div className={`h-1.5 rounded-full ${usedPct > 90 ? 'bg-vmm-danger' : 'bg-vmm-accent'}`} style={{ width: `${usedPct}%` }} />
                </div>
                <div className="flex items-center justify-between text-xs text-vmm-text-muted">
                  <span>{formatBytes(ds.total_bytes - ds.free_bytes)} / {formatBytes(ds.total_bytes)}</span>
                  <span className="flex items-center gap-1">
                    <Server size={10} /> {hostMounts.filter(m => m.mounted).length}/{hostMounts.length} hosts mounted
                  </span>
                </div>
              </div>
            </Card>
          )
        })}
      </div>
    </div>
  )
}
