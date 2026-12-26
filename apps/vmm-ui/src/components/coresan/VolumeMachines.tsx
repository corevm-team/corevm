import { useEffect, useState } from 'react'
import { Link } from 'react-router-dom'
import api from '../../api/client'
import { volumeRoot } from '../../api/coreSan'
import type { ClusterVmSummary, CoreSanVolume, Datastore } from '../../api/types'

type Attachment = { pool_id: string | null, vm_id: string | null, vm_name: string | null, path: string }
type Result = { machines: Map<string, string>, incomplete: boolean }

export default function VolumeMachines({ volume, clusterId }: { volume: CoreSanVolume, clusterId: string }) {
  const [result, setResult] = useState<Result | null>()
  const [check, setCheck] = useState(0)
  useEffect(() => {
    const controller = new AbortController()
    const { signal } = controller
    async function read() {
      const root = '/vmm/san/' + volume.name
      const { data: stores } = await api.get<Datastore[]>('/api/storage/datastores', { signal })
      const matches = stores.filter(s => s.cluster_id === clusterId && s.store_type === 'coresan' &&
        s.mount_source === 'coresan://' + volume.id && s.mount_path === root)
      if (matches.length !== 1 || !matches[0].cluster_id) throw Error()
      const [store] = matches
      const machines = new Map<string, string>()
      let incomplete = false
      if (!check) {
        const { data } = await api.get<Attachment[]>('/api/storage/images', { signal })
        for (const f of data) {
          if (f.pool_id === store.id && volumeRoot(f.path) === root && f.vm_id && f.vm_name) machines.set(f.vm_id, f.vm_name)
        }
      } else {
        // VM configurations can exist without a disk_images index row. Read details only on request.
        const { data } = await api.get<ClusterVmSummary[]>('/api/vms', { signal })
        const candidates = data.filter(vm => vm.cluster_id === store.cluster_id)
        for (const item of candidates) {
          if (signal.aborted) return
          try {
            const { data: { vm, config } } = await api.get('/api/vms/' + encodeURIComponent(item.id), { signal, timeout: 10000 })
            if (vm?.id !== item.id || vm.cluster_id !== store.cluster_id || !Array.isArray(config?.disk_images)) throw Error()
            if (config.disk_images.some((path: unknown) => volumeRoot(path) === root)) machines.set(item.id, item.name)
          } catch { incomplete = true }
        }
      }
      if (!signal.aborted) setResult({ machines, incomplete })
    }
    read().catch(() => { if (!signal.aborted) setResult(null) })
    return () => controller.abort()
  }, [clusterId, volume.id, volume.name, check])
  return <section className="text-sm space-y-2 mb-4">
    <h3 className="font-semibold">{check ? 'VMs with matching disk paths' : 'VMs in the disk inventory'}</h3>
    <p>These references do not establish which VM has the disk open or can write to it.</p>
    {result === undefined ? <p role="status">Reading VM references…</p>
      : result === null ? <p>Cannot confirm an unambiguous registration and image list.</p>
      : !result.machines.size ? <p>No linked VM records. This does not confirm the volume is unused.</p>
      : [...result.machines].map(([id, name]) => <Link key={id} className="block text-vmm-accent"
        to={'/vms/' + encodeURIComponent(id) + '?' + new URLSearchParams({ cluster_id: clusterId, volume: volume.id, name: volume.name })}>
        {name} · {id}
      </Link>)}
    {result?.incomplete && <p role="alert">Some VM configurations were unavailable. Results are incomplete.</p>}
    <button className="text-vmm-accent" disabled={result === undefined}
      onClick={() => { setResult(undefined); setCheck(n => n + 1) }}>Check VM configurations</button>
    {check > 0 && result === undefined && <button className="ml-2" onClick={() => setCheck(0)}>Cancel</button>}
  </section>
}
