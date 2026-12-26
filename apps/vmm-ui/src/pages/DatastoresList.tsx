import type { Datastore } from '../api/types'
import { pathPart, volumeUuid } from '../api/coreSan'
import useAccess from '../hooks/useAccess'
import { useRef, useState } from 'react'
import { HardDrive, Plus } from 'lucide-react'
import { useClusterStore } from '../stores/clusterStore'
import { CoreSanRegistration } from './StorageWizard'
import Card from '../components/Card'
import { formatBytes } from '../utils/format'

import InventoryTable, { StateLabel } from '../components/InventoryTable'
import useInventoryRefresh from '../hooks/useInventoryRefresh'
import { useSearchParams } from 'react-router-dom'

function VolumeStatus({ store }: { store: Datastore }) {
  const name = store.mount_path?.slice('/vmm/san/'.length)
  const valid = store.mount_path?.startsWith('/vmm/san/') && pathPart(name) &&
    store.mount_source?.startsWith('coresan://') && volumeUuid(store.mount_source.slice('coresan://'.length))
  const hosts = Array.isArray(store.host_mounts) ? store.host_mounts : []
  const confirmed = hosts.filter(h => h?.mounted === true && h.host_id).length
  return <div className="space-y-1">
    <strong>{valid ? 'Volume · ' + name : 'Volume identity unclear'}</strong>
    <p>{store.mount_source}</p>
    <p>{store.mount_path}</p>
    <p aria-live="polite">{!hosts.length ? 'No host records. Check registration.'
      : store.status === 'offline' ? 'Offline. Restore CoreSAN connectivity and recheck each host.'
      : store.status === 'degraded' ? 'Degraded. Check the unconfirmed hosts before attaching disks.'
      : store.status === 'online' && confirmed === hosts.length && valid ? 'All registered hosts confirmed the volume.'
      : 'Host reports incomplete. Refresh the inventory.'}</p>
  </div>
}

export default function DatastoresList() {
  const { operator } = useAccess()
  const { datastores, fetchDatastores } = useClusterStore()
  const opener = useRef<HTMLButtonElement>(null)
  const [params, setParams] = useSearchParams()
  const [showCreate, setShowCreate] = useState(params.get('new') === '1')
  const [notice, setNotice] = useState('')
  const [refresh, setRefresh] = useState(0)
  const state = useInventoryRefresh(fetchDatastores, 15000, refresh)
  const id = params.get('id')
  function closeForm() {
    setShowCreate(false)
    if (params.has('new')) setParams({}, { replace: true })
    opener.current?.focus()
  }

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap gap-3 items-center justify-between">
        <div>
          <h1 className="text-2xl font-bold text-vmm-text">Datastores</h1>

        </div>
        {operator && <button ref={opener} aria-expanded={showCreate} onClick={() => {
          if (showCreate) closeForm()
          else { setNotice(''); setShowCreate(true) }
        }}
          className="flex items-center gap-2 px-4 py-2 bg-vmm-accent hover:bg-vmm-accent-hover text-white rounded-lg text-sm font-medium">
          <Plus size={16} /> New Datastore
        </button>}
      </div>

      {notice && <p role="status">{notice}</p>}
      {operator && showCreate && <Card>
        <CoreSanRegistration onCancel={closeForm} onRegistered={() => {
          closeForm()
          setParams({}, { replace: true })
          setNotice('CoreSAN datastore registered. Check storage access separately.')
          fetchDatastores().catch(() => setNotice('Registered, but inventory refresh failed. Reload to check the entry.'))
        }} />
      </Card>}
      <p className="text-sm text-vmm-text-muted">New registrations use CoreSAN only. Other storage is listed for reference. A mount does not prove migration readiness. Online status does not grant exclusive write access. If writer ownership is unclear, keep both copies stopped and check the migration diagnosis.</p>

      <button className="text-sm text-vmm-accent mr-3" onClick={() => setRefresh(n => n + 1)}>Refresh datastores</button>
      {id && <button className="text-vmm-accent text-sm" onClick={() => setParams({})}>Show all datastores</button>}
      {state === 'ready' ? <InventoryTable key={id} label="datastores"
        empty={id ? 'Datastore not found. Check the link or show all datastores.' : 'No datastores to display.'} items={id ? datastores.filter(d => d.id === id) : datastores}
        status={d => d.status} search={d => [d.name, d.mount_path, d.mount_source, d.store_type, d.id].join(' ')}
        columns={[
          ['Datastore', d => <span className="flex items-center gap-2"><HardDrive size={16} />{d.name}</span>],
          ['Status', d => <StateLabel value={d.status} />],
          ['Type', d => d.store_type === 'coresan' ? 'CoreSAN' : d.store_type.toUpperCase() + ' · Inventory only'],
          ['Source and path', d => d.store_type === 'coresan' ? <VolumeStatus store={d} /> : <div>{d.mount_source}<div className="text-vmm-text-muted">{d.mount_path}</div></div>],
          ['Capacity used', d => d.total_bytes > 0 && Number.isFinite(d.free_bytes) && d.free_bytes >= 0 && d.free_bytes <= d.total_bytes ? <div>
            {formatBytes(d.total_bytes - d.free_bytes)} / {formatBytes(d.total_bytes)}
            <progress className="block w-full h-2 accent-vmm-accent" value={d.total_bytes - d.free_bytes} max={d.total_bytes} />
          </div> : '—'],
          ['Host records', d => Array.isArray(d.host_mounts) && d.host_mounts.length
            ? d.host_mounts.map((m, i) => <div key={i}>
              {m?.hostname || m?.host_id || 'Unknown host'}
              {d.store_type === 'coresan' && (m?.mounted === true && m.host_id ? ' · Confirmed' : ' · Unconfirmed')}
            </div>) : 'No host records'],
        ]} /> : <p role="status">{state === 'error' ? 'Cannot load datastores. Retrying…' : 'Loading datastores…'}</p>}
    </div>
  )
}
