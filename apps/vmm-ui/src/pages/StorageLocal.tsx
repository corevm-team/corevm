/** Local Storage — manage locally attached storage pools. */
import { useEffect, useState } from 'react'
import { Plus, HardDrive } from 'lucide-react'
import api from '../api/client'
import type { StoragePool } from '../api/types'
import Card from '../components/Card'
import Button from '../components/Button'
import PageHeader from '../components/PageHeader'
import EmptyState from '../components/EmptyState'
import StoragePoolRow from '../components/StoragePoolRow'
import AddPoolDialog from '../components/AddPoolDialog'
import ConfirmDialog from '../components/ConfirmDialog'
import { toast } from '../stores/toastStore'
import { errorMessage } from '../utils/errors'

export default function StorageLocal() {
  const [pools, setPools] = useState<StoragePool[]>([])
  const [addOpen, setAddOpen] = useState(false)
  const [deletePool, setDeletePool] = useState<StoragePool | null>(null)

  const refresh = () => {
    api.get<StoragePool[]>('/api/storage/pools')
      .then(({ data }) => setPools(data.filter(p => !p.shared)))
      .catch(() => setPools([]))
  }
  useEffect(() => { refresh() }, [])

  const handleDelete = async () => {
    if (!deletePool) return
    try {
      await api.delete(`/api/storage/pools/${deletePool.id}`)
      setDeletePool(null)
      refresh()
    } catch (err) {
      toast.error(errorMessage(err))
    }
  }

  return (
    <div className="space-y-6">
      <PageHeader
        title="Local Storage"
        subtitle="Directly attached physical and logical storage pools on this node"
        actions={
          <Button variant="primary" icon={<Plus size={14} />} onClick={() => setAddOpen(true)}>
            Add Local Pool
          </Button>
        }
      />

      {pools.length === 0 ? (
        <Card>
          <EmptyState
            icon={HardDrive}
            title="No local storage pools configured"
            description="Add a pool to get started."
            action={
              <Button variant="primary" icon={<Plus size={14} />} onClick={() => setAddOpen(true)}>
                Add Local Pool
              </Button>
            }
          />
        </Card>
      ) : (
        <div className="space-y-3">
          {pools.map((pool) => (
            <StoragePoolRow
              key={pool.id}
              pool={pool}
              onEdit={() => {}}
              onDelete={() => setDeletePool(pool)}
            />
          ))}
        </div>
      )}

      <AddPoolDialog open={addOpen} onClose={() => setAddOpen(false)} onCreated={refresh} />
      <ConfirmDialog
        open={!!deletePool}
        title="Delete Local Pool"
        message={`Delete pool "${deletePool?.name}"? Files on disk will NOT be removed.`}
        confirmLabel="Delete Pool"
        danger
        onConfirm={handleDelete}
        onCancel={() => setDeletePool(null)}
      />
    </div>
  )
}
