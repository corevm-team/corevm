import { useEffect, useRef, useState } from 'react'
import { Link, useLocation, useNavigationType } from 'react-router-dom'
import axios from 'axios'
import api from '../../api/client'
import { configuredMedia, indexedMachines, volumeReferences, type ClusterImageRef } from '../../api/coreSan'
import type { ClusterVmSummary, CoreSanVolume, Datastore } from '../../api/types'

type Context = { clusterId: string, volume: CoreSanVolume, live: CoreSanVolume[] }
type Machine = { name: string, disk: boolean, iso: boolean, indexed: boolean }
type Result = { machines: Map<string, Machine>, incomplete: boolean, registration: string, stale?: boolean }

// A navigation hint only. Never restore links or select a volume from it.
let origin: { key: string, identity: string, vm: string } | undefined

export default function VolumeMachines({ volume, clusterId, live }: Context) {
  function matches(context?: Context) {
    return context?.live === live && context.volume === volume && context.clusterId === clusterId
  }
  const [snapshot, setSnapshot] = useState<Context & { result: Result | null }>()
  const result = matches(snapshot) ? snapshot?.result : undefined
  const location = useLocation()
  const navigation = useNavigationType()
  const identity = JSON.stringify([clusterId, volume.id, volume.name])
  const [returnVm, setReturnVm] = useState(() => {
    if (origin?.identity !== identity) return
    if (navigation === 'POP' ? origin.key === location.key : location.state?.fromVolumeVm === origin.vm) return origin.vm
  })
  const checkButton = useRef<HTMLButtonElement>(null)
  const originalLink = useRef<HTMLAnchorElement>(null)
  const [progress, setProgress] = useState('')
  const [checking, setChecking] = useState(false)
  const request = useRef<AbortController | null>(null)
  const [scan, setScan] = useState<Context>()
  const check = matches(scan)
  const guided = useRef(false)
  useEffect(() => {
    if (!returnVm || result === undefined || checking) return
    origin = undefined
    const active = document.activeElement
    if (originalLink.current && !result?.stale) {
      if (active === checkButton.current || active?.id === 'volume-heading') originalLink.current.focus()
      setReturnVm(undefined)
    } else if (!guided.current) {
      guided.current = true
      if (active === document.body || active?.id === 'volume-heading') checkButton.current?.focus()
    }
  }, [returnVm, result, checking])
  useEffect(() => {
    const controller = new AbortController()
    request.current = controller
    const { signal } = controller
    setChecking(!!check)
    setProgress(check ? 'Reading the VM inventory…' : '')
    const context = { live, volume, clusterId }
    async function read() {
      const { data: stores } = await api.get<Datastore[]>('/api/storage/datastores', { signal })
      const refs = volumeReferences(volume, clusterId, stores, live)
      if (signal.aborted) return
      const registration = JSON.stringify(stores.filter(s => refs.pools.has(s.id))
        .map(s => [s.id, s.mount_path]).sort(([a], [b]) => a.localeCompare(b)))
      // A new mapping invalidates old links even if the VM list fails next.
      setSnapshot(previous => previous?.result && previous.result.registration !== registration
        ? { ...context, result: null } : previous)
      const candidates = new Map<string, string>()
      const machines = new Map<string, Machine>()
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
        if (signal.aborted) return
        setSnapshot(previous => previous?.result && [...previous.result.machines.keys()].some(id => !candidates.has(id))
          ? { ...context, result: null } : previous)
        try {
          const { data } = await api.get<ClusterImageRef[]>('/api/storage/images', { signal })
          const indexed = indexedMachines(refs.pools, data, candidates)
          incomplete ||= indexed.incomplete
          indexed.machines.forEach((name, id) => machines.set(id, { name, disk: true, iso: false, indexed: true }))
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
            if (signal.aborted) return
            if (vm?.id !== id || vm.cluster_id !== clusterId) {
              machines.delete(id)
              incomplete = true
              // Cancellation must not restore a link contradicted by a detail response.
              setSnapshot(previous => {
                if (!previous?.result?.machines.has(id)) return previous
                const retained = new Map(previous.result.machines)
                retained.delete(id)
                return { ...previous, result: { ...previous.result, machines: retained, incomplete: true } }
              })
            } else {
              const media = configuredMedia(refs.roots, config, machines.has(id))
              incomplete ||= media.incomplete
              if (media.disk || media.iso) machines.set(id, { name, disk: media.disk, iso: media.iso, indexed: machines.has(id) })
            }
          } catch { incomplete = true }
          if (signal.aborted) return
          processed++
          setProgress('Checking VM configurations · ' + processed + ' of ' + candidates.size)
        }
        setProgress('VM configurations processed · ' + processed + ' of ' + candidates.size)
      }
      setSnapshot({ ...context, result: { machines, incomplete, registration } })
      setChecking(false)
    }
    read().catch(error => {
      if (signal.aborted) return
      const transient = axios.isAxiosError(error) && (!error.response || error.response.status >= 500)
      setSnapshot(previous => {
        const keep = transient && previous?.live === live && previous.volume === volume && previous.clusterId === clusterId
        return { ...context, result: keep && previous.result ? { ...previous.result, stale: true } : null }
      })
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
  return <section className="text-sm space-y-2 mb-4 wrap-anywhere">
    <h3 className="font-semibold">{check ? 'VMs in the disk inventory or with matching disk or ISO paths' : 'VMs in the disk inventory'}</h3>
    <p>This includes earlier and offline registrations of this volume. These references do not establish which VM has the disk open or can write to it.</p>
    {check && progress && <p role="status">{progress}</p>}
    {result?.stale && <p role="alert" className="text-vmm-warning">
      Inventory refresh failed. These VM references are out of date. Check VM configurations again to verify them.
    </p>}
    {result === undefined ? <p role="status">Reading VM references…</p>
      : result === null ? <p role="alert">The VM inventory is incomplete. Check cluster access and volume registrations.</p>
      : !result.machines.size && !result.incomplete && !checking && !result.stale ? <p>No linked VM records. This does not confirm the volume is unused.</p>
      : [...result.machines].map(([id, { name, disk, iso, indexed }]) => <Link key={id}
        ref={id === returnVm ? originalLink : undefined}
        onClick={event => {
          if (!event.ctrlKey && !event.metaKey && !event.shiftKey && !event.altKey && event.button === 0)
            origin = indexed ? undefined : { key: location.key, identity, vm: id }
        }} className="block text-vmm-accent wrap-anywhere"
        to={'/vms/' + encodeURIComponent(id) + '?' + new URLSearchParams({ cluster_id: clusterId, volume: volume.id, name: volume.name })}>
        {name} · {id}{iso && <span className="text-vmm-text-dim"> · {disk ? 'Disk and ISO' : 'ISO'}</span>}
      </Link>)}
    {result?.incomplete && <p role="alert">VM inventory is incomplete. Check the CoreSAN registrations, VM records and disk or ISO paths in this cluster.</p>}
    {returnVm && <p id="volume-check-help">The previous VM link came from a configuration check. Check again to find it in the current inventory.</p>}
    <button ref={checkButton} aria-describedby={returnVm ? 'volume-check-help' : undefined}
      type="button" className="text-vmm-accent" disabled={result === undefined && !checking} onClick={toggleCheck}>
      {checking ? 'Cancel configuration check' : 'Check VM configurations'}
    </button>
  </section>
}
