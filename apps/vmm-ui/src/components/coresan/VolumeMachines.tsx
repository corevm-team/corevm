import { useEffect, useRef, useState } from 'react'
import { Link } from 'react-router-dom'
import api from '../../api/client'
import { indexedMachines, volumeReferences, volumeRoot, type ClusterImageRef } from '../../api/coreSan'
import type { ClusterVmSummary, CoreSanVolume, Datastore } from '../../api/types'

type Context = { clusterId: string, volume: CoreSanVolume, live: CoreSanVolume[] }
type Result = { machines: Map<string, string>, incomplete: boolean }

export default function VolumeMachines({ volume, clusterId, live }: Context) {
  const matches = (context?: Context) => context?.live === live && context.volume === volume && context.clusterId === clusterId
  const [snapshot, setSnapshot] = useState<Context & { result: Result | null }>()
  const result = matches(snapshot) ? snapshot?.result : undefined
  const [progress, setProgress] = useState('')
  const [checking, setChecking] = useState(false)
  const request = useRef<AbortController | null>(null)
  const [scan, setScan] = useState<Context>()
  const check = matches(scan)
  useEffect(() => {
    const controller = new AbortController()
    request.current = controller
    const { signal } = controller
    setChecking(!!check)
    setProgress(check ? 'Reading the VM inventory…' : '')
    async function read() {
      const { data: stores } = await api.get<Datastore[]>('/api/storage/datastores', { signal })
      const refs = volumeReferences(volume, clusterId, stores, live)
      const candidates = new Map<string, string>()
      const machines = new Map<string, string>()
      let incomplete = refs.incomplete
      if (refs.pools.size) {
        const { data: vms } = await api.get<ClusterVmSummary[]>('/api/vms', { signal })
        const seen = new Set<string>()
        for (const vm of vms) {
          if (seen.has(vm.id)) {
            candidates.delete(vm.id)
            incomplete = true
          } else if (vm.cluster_id === clusterId && vm.id?.trim()) {
            candidates.set(vm.id, vm.name || vm.id)
          }
          seen.add(vm.id)
        }
        try {
          const { data } = await api.get<ClusterImageRef[]>('/api/storage/images', { signal })
          const indexed = indexedMachines(refs.pools, data, candidates)
          incomplete ||= indexed.incomplete
          indexed.machines.forEach((name, id) => machines.set(id, name))
        } catch { incomplete = true }
      }
      // A VM configuration can reference an image missing from the index.
      if (signal.aborted) return
      if (check) {
        let processed = 0
        setProgress('Checking VM configurations · 0 of ' + candidates.size)
        for (const [id, name] of candidates) {
          if (signal.aborted) return
          try {
            const { data: { vm, config } } = await api.get('/api/vms/' + encodeURIComponent(id), { signal, timeout: 10000 })
            if (vm?.id !== id || vm.cluster_id !== clusterId || !Array.isArray(config?.disk_images)) throw Error()
            if (config.disk_images.some((path: unknown) => refs.roots.has(volumeRoot(path) ?? ''))) machines.set(id, name)
          } catch { incomplete = true }
          if (signal.aborted) return
          processed++
          setProgress('Checking VM configurations · ' + processed + ' of ' + candidates.size)
        }
        setProgress('VM configurations processed · ' + processed + ' of ' + candidates.size)
      }
      setSnapshot({ live, volume, clusterId, result: { machines, incomplete } })
      setChecking(false)
    }
    read().catch(() => {
      if (signal.aborted) return
      setSnapshot({ live, volume, clusterId, result: null })
      setProgress('')
      setChecking(false)
    })
    return () => controller.abort()
  }, [clusterId, volume, live, check, scan])
  function toggleCheck() {
    if (checking) {
      request.current?.abort()
      setChecking(false)
      setProgress('Check cancelled. Previously listed references have not been refreshed.')
    } else {
      setChecking(true)
      setScan({ live, volume, clusterId })
    }
  }
  return <section className="text-sm space-y-2 mb-4">
    <h3 className="font-semibold">{check ? 'VMs in the disk inventory or with matching disk paths' : 'VMs in the disk inventory'}</h3>
    <p>This includes earlier and offline registrations of this volume. These references do not establish which VM has the disk open or can write to it.</p>
    {check && progress && <p role="status">{progress}</p>}
    {result === undefined ? <p role="status">Reading VM references…</p>
      : result === null ? <p>The VM inventory is incomplete. Check cluster access and volume registrations.</p>
      : !result.machines.size && !result.incomplete && !checking ? <p>No linked VM records. This does not confirm the volume is unused.</p>
      : [...result.machines].map(([id, name]) => <Link key={id} className="block text-vmm-accent wrap-anywhere"
        to={'/vms/' + encodeURIComponent(id) + '?' + new URLSearchParams({ cluster_id: clusterId, volume: volume.id, name: volume.name })}>
        {name} · {id}
      </Link>)}
    {result?.incomplete && <p role="alert">VM inventory is incomplete. Check missing or conflicting CoreSAN registrations and VM records in this cluster.</p>}
    <button type="button" className="text-vmm-accent" disabled={result === undefined && !checking} onClick={toggleCheck}>
      {checking ? 'Cancel configuration check' : 'Check VM configurations'}
    </button>
  </section>
}
