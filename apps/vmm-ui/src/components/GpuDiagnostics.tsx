import GpuAllocation from './GpuAllocation'
import VgpuPlanner from './VgpuPlanner'
import axios from 'axios'
import { useCallback, useId, useLayoutEffect, useState } from 'react'
import api from '../api/client'
import useInventoryRefresh from '../hooks/useInventoryRefresh'
import Button from './Button'
import Card from './Card'

const GiB = 1024 ** 3
interface Device {
  bdf: string
  vendor: string
  device: string
  model: string | null
  driver: string | null
  iommu_group: number | null
  group_members: string[]
  vram_bytes: number | null
  profiles: { id: string, name: string | null, available_instances: number | null }[] | null
  exclusive_blockers: string[]
}

const reasons: Record<string, string> = {
  UnsupportedHost: 'GPU diagnostics are unavailable on this host.',
  InventoryUnreadable: 'The host could not read its GPU inventory.',
  InvalidBdf: 'The PCI address is invalid.',
  DeviceNotFound: 'The host no longer reports this device. Refresh the inventory.',
  BootDisplay: 'The host uses this GPU as its boot display.',
  BootDisplayUnknown: 'The host could not identify the boot display.',
  DriverNotVfioPci: 'The device is not bound to the vfio-pci driver.',
  IommuGroupMissing: 'No IOMMU isolation group was reported.',
  GroupNotExclusive: 'The IOMMU group does not isolate this GPU alone.',
  VfioControlMissing: 'The host cannot access the VFIO control device.',
  VfioGroupMissing: 'The VFIO device for this isolation group is unavailable.',
  UnsafeNoIommu: 'VFIO allows operation without IOMMU isolation.',
  NoIommuPolicyUnknown: 'The host could not verify the VFIO isolation policy.',
  ActiveVirtualFunctions: 'Virtual functions are active on this device.',
  VirtualFunctionStateUnknown: 'The host could not verify whether virtual functions are active.',
  InvalidComputePercent: 'Compute share must be between 1 and 100 percent.',
  InvalidVram: 'The requested video memory size is invalid.',
  InsufficientVram: 'The request exceeds the reported video memory.',
  ProfilesUnreadable: 'The host could not read manufacturer profiles.',
  NoProfiles: 'No manufacturer profile is available for this check.',
  ProfileRequired: 'Choose a manufacturer profile.',
  ProfileNotFound: 'The selected manufacturer profile is no longer listed.',
  ProfileExhausted: 'No free instance of this profile was reported.',
  ProfileCapacityUnknown: 'The number of free profile instances is unknown.',
  ProfileApiUnsupported: 'CoreVM cannot use this manufacturer profile interface.',
  ComputeGuaranteeMissing: 'A compute share cannot be guaranteed.',
  VramGuaranteeMissing: 'A video memory reservation cannot be guaranteed.',
  GuestAssignmentUnavailable: 'Guest assignment is unavailable.',
}

function diagnosticError(error: unknown) {
  if (!axios.isAxiosError(error)) return 'The host returned an invalid diagnostic response.'
  const code = error.response?.data?.error
  if (typeof code === 'string' && Object.hasOwn(reasons, code)) return reasons[code]
  if (error.response?.status === 403) return 'Administrator access is required.'
  if (error.response?.status === 404) return 'The host or the diagnostics endpoint was not found.'
  return 'Check host connectivity and permissions, then try again.'
}

function Blockers({ codes }: { codes: string[] }) {
  if (!codes.length) return <p>No blockers reported. Availability is unconfirmed.</p>
  return <ul className="list-disc pl-5 text-vmm-text-dim">
    {codes.map(code => <li key={code}>{Object.hasOwn(reasons, code) ? reasons[code] : code}</li>)}
  </ul>
}

function isCodes(value: unknown): value is string[] {
  return Array.isArray(value) && value.every(item => typeof item === 'string')
}

function GpuCard({ gpu, endpoint, single, number }: { gpu: Device, endpoint: string, single: boolean, number?: number }) {
  const knownMemory = Number.isSafeInteger(gpu.vram_bytes) && (gpu.vram_bytes ?? 0) > 0
  const [profile, setProfile] = useState(gpu.profiles?.[0]?.id ?? '')
  const id = useId()
  const [compute, setCompute] = useState('')
  const [memory, setMemory] = useState('')
  const [unit, setUnit] = useState('GiB')
  const [result, setResult] = useState<string[] | 'loading' | { error: string } | null>(null)
  const percent = Number(compute)
  const scale = unit === 'GiB' ? GiB : 1024 ** 2
  const bytes = Math.round(Number(memory.replace(',', '.')) * scale)
  const computeError = /^\d+$/.test(compute) && percent >= 1 && percent <= 100
    ? '' : 'Enter a whole GPU percentage from 1 to 100.'
  const memoryError = !/^\d*([.,]\d+)?$/.test(memory) || !Number.isSafeInteger(bytes) || bytes < 1
    ? 'Enter a positive VRAM amount of at least one byte in the selected unit.'
    : knownMemory && bytes > (gpu.vram_bytes ?? 0)
      ? 'This exceeds the total VRAM reported by the host.' : ''
  const busy = result === 'loading'
  const invalid = !!computeError || !!memoryError

  async function check() {
    if (busy || invalid) return
    setResult('loading')
    try {
      const { data } = await api.post(endpoint + '/check', {
        mode: 'shared', bdf: gpu.bdf, profile, compute_percent: percent, vram_bytes: bytes,
      })
      if (!isCodes(data.blockers)) throw new Error('Invalid GPU check')
      setResult(data.blockers)
    } catch (error) {
      setResult({ error: diagnosticError(error) })
    }
  }

  return <article className="wrap-anywhere">
    <Card className="space-y-4">
      <div>
        {number && <p className="text-xs text-vmm-text-muted">GPU {number}</p>}
        <h3 className="text-base font-semibold">{gpu.model || 'GPU'} · {gpu.bdf}</h3>
        <p className="text-vmm-text-muted">PCI ID {gpu.vendor}:{gpu.device} · Driver {gpu.driver || 'unknown'} · VRAM {knownMemory ? ((gpu.vram_bytes ?? 0) / GiB).toLocaleString() + ' GiB' : 'unknown'}</p>
      </div>
      {single && <ExpertPlan endpoint={endpoint} devices={[gpu]} />}
      <div className="grid grid-cols-1 xl:grid-cols-2 gap-4 border-t border-vmm-border pt-4">
        <section className="space-y-2 min-w-0">
          <h4 className="font-semibold">Manufacturer profiles</h4>
          {gpu.profiles?.length ? <label className="grid gap-1">Hardware profile
            <select className="w-full rounded border border-vmm-border bg-vmm-bg p-2" value={profile} disabled={busy}
              onChange={event => { setProfile(event.target.value); setResult(null) }}>
              {gpu.profiles.map(p => <option key={p.id} value={p.id}>{p.name || p.id} · {p.available_instances ?? 'unknown'} free</option>)}
            </select>
          </label> : <p>{gpu.profiles === null ? 'Profile inventory unavailable.' : 'No manufacturer profiles reported.'}</p>}
          <p className="text-vmm-text-dim">This check applies only to manufacturer profiles. It does not configure the CoreVM vGPU scheduler. Free instances do not guarantee compute time or memory.</p>
          <form noValidate onSubmit={event => { event.preventDefault(); void check() }}>
            <fieldset disabled={busy} className="min-w-0 space-y-2">
              <legend className="font-medium">Requested budget per VM</legend>
              <label className="grid gap-1">GPU time (%)
                <input required inputMode="numeric" placeholder="1–100" value={compute}
                  aria-invalid={compute !== '' && !!computeError} aria-describedby={id + '-compute'}
                  className="w-full rounded border border-vmm-border bg-vmm-bg p-2"
                  onChange={event => { setCompute(event.target.value); setResult(null) }} />
              </label>
              <p id={id + '-compute'} className="text-xs text-vmm-warning" aria-live="polite">{compute && computeError}</p>
              <div className="flex items-end gap-2">
                <label className="grid gap-1 min-w-0 flex-1">VRAM
                  <input required inputMode="decimal" value={memory} aria-invalid={memory !== '' && !!memoryError}
                    aria-describedby={id + '-memory'} className="w-full rounded border border-vmm-border bg-vmm-bg p-2"
                    onChange={event => { setMemory(event.target.value); setResult(null) }} />
                </label>
                <select aria-label="VRAM unit" value={unit} className="rounded border border-vmm-border bg-vmm-bg p-2"
                  onChange={event => { setUnit(event.target.value); setResult(null) }}>
                  <option>GiB</option>
                  <option>MiB</option>
                </select>
              </div>
              <p id={id + '-memory'} className="text-xs text-vmm-warning" aria-live="polite">{memory && memoryError}</p>
              {(!memory || !compute) && <p className="text-xs text-vmm-text-dim">Enter both GPU time and VRAM to check this request.</p>}
              <Button type="submit" size="sm" variant="outline" disabled={busy || invalid}>Check profile budget</Button>
            </fieldset>
          </form>
          <div role="status">
            {result === 'loading' && 'Checking profile budget…'}
            {result && typeof result === 'object' && 'error' in result && <p>Check failed. {result.error}</p>}
            {Array.isArray(result) && <Blockers codes={result} />}
          </div>
        </section>
        <section className="space-y-2 min-w-0">
          <h4 className="font-semibold">Exclusive passthrough</h4>
          <p className="text-vmm-text-dim">A single guest would need the entire device. The IOMMU group identifies devices that share an isolation boundary.</p>
          <p>IOMMU group {gpu.iommu_group ?? 'unknown'} · Members {gpu.group_members.join(', ') || 'unknown'}</p>
          <Blockers codes={gpu.exclusive_blockers} />
        </section>
      </div>
    </Card>
  </article>
}

function ExpertPlan(props: Parameters<typeof VgpuPlanner>[0]) {
  return <div className="space-y-3 border-t border-vmm-border pt-4">
    <p className="text-xs font-semibold text-vmm-text-muted">{navigator.language.startsWith('de')
      ? 'Expertenplanung · Änderungen hier werden nicht gespeichert'
      : 'Expert planning · Changes here are never saved'}</p>
    <VgpuPlanner {...props} />
  </div>
}

export default function GpuDiagnostics({ hostId, disconnected, refreshHost }: {
  hostId?: string, disconnected?: boolean, refreshHost?: () => Promise<void>
}) {
  const endpoint = hostId ? `/api/hosts/${encodeURIComponent(hostId)}/gpus` : '/api/system/gpus'
  const [revision, setRevision] = useState(0)
  const [reconnecting, setReconnecting] = useState(false)
  const [retryFailed, setRetryFailed] = useState(false)
  const refreshId = useId()
  const [expanded, setExpanded] = useState(false)
  const de = navigator.language.startsWith('de')
  async function refresh() {
    if (reconnecting) return
    if (!disconnected || !refreshHost) return setRevision(n => n + 1)
    setReconnecting(true)
    setRetryFailed(false)
    try { await refreshHost() } catch { setRetryFailed(true) } finally { setReconnecting(false) }
  }
  return <section className="space-y-3 text-sm" aria-label="GPU diagnostics">
    <div className="flex flex-wrap items-center justify-between gap-2">
      <h2 className="font-semibold text-lg">CoreVM vGPU</h2>
      <Button id={refreshId} aria-describedby={disconnected ? undefined : refreshId + '-draft'} variant="outline" size="sm" aria-disabled={reconnecting} onClick={refresh} aria-label="Refresh GPUs">{de ? 'Aktualisieren' : 'Refresh GPUs'}</Button>
    </div>
    {!disconnected && <p id={refreshId + '-draft'} className="text-xs text-vmm-text-muted">{de
      ? 'Beim Aktualisieren gehen ungespeicherte Zuteilungen, Entwürfe und Prüfergebnisse verloren.'
      : 'Refreshing the inventory clears unsaved vGPU plans, allocation edits and check results.'}</p>}
    {disconnected ? <p role="alert">Host connection unavailable. Previous GPU results were cleared.
      {' '}{reconnecting ? 'Checking host connectivity…' : retryFailed ? 'Cannot refresh hosts. Check access and connectivity.' : 'Check the host agent, then use Refresh GPUs.'}</p>
      : <GpuList key={endpoint + revision} endpoint={endpoint} refreshId={refreshId} expanded={expanded} toggle={() => setExpanded(!expanded)} />}
  </section>
}

function GpuList({ endpoint, refreshId, expanded, toggle }: {
  endpoint: string, refreshId: string, expanded: boolean, toggle: () => void
}) {
  // Restore focus only if the disappearing card itself held it.
  useLayoutEffect(() => {
    const refresh = document.getElementById(refreshId)
    return () => {
      if (refresh?.closest('section')?.querySelector('article :focus')) refresh.focus()
    }
  }, [refreshId])
  const [devices, setDevices] = useState<Device[]>([])
  const [failure, setFailure] = useState('')
  const load = useCallback(async () => {
    const { data } = await api.get<{ devices: Device[] }>(endpoint, { timeout: 15000 }).catch(error => {
      setFailure(diagnosticError(error))
      throw error
    })
    if (!Array.isArray(data.devices) ||
      data.devices.some(d => typeof d?.bdf !== 'string' || !d.bdf.trim() || !isCodes(d.exclusive_blockers) ||
      !isCodes(d.group_members) || (d.profiles !== null && (!Array.isArray(d.profiles) || d.profiles.some(p => !p?.id))))) {
      throw new Error('Invalid GPU inventory')
    }
    setDevices(data.devices)
  }, [endpoint])
  const state = useInventoryRefresh(load)
  if (state === 'loading') return <p role="status">Loading GPUs…</p>
  if (state === 'error') return <p role="alert">Cannot read GPU inventory. {failure || 'Invalid host response.'}</p>
  if (!devices.length) return <p role="status">No GPU devices reported by this host. Check the host inventory, then use Refresh GPUs.</p>
  // Exclude every occurrence of a repeated address, regardless of inventory order.
  const counts = new Map<string, number>()
  for (const device of devices) {
    const address = device.bdf.trim().toLowerCase()
    counts.set(address, (counts.get(address) ?? 0) + 1)
  }
  const unique = devices.filter(device => counts.get(device.bdf.trim().toLowerCase()) === 1)
  const duplicates = [...counts].filter(([, count]) => count > 1).map(([address]) => address)
  const de = navigator.language.startsWith('de')
  return <>
    {unique.map((gpu, index) => <GpuAllocation key={gpu.bdf} endpoint={endpoint} bdf={gpu.bdf}
      title={unique.length > 1 ? `GPU ${index + 1} · ${gpu.model || gpu.bdf}` : gpu.model || 'GPU'}
      capacity={gpu.vram_bytes} />)}
    {!!duplicates.length && !expanded && <p role="alert" className="text-vmm-warning wrap-anywhere">
      {de ? 'Mehrdeutige GPUs sind ausgeschlossen. Prüfen Sie die PCI-Adressen unter Details.'
        : 'Ambiguous GPUs are excluded. Check PCI addresses under Details.'}
    </p>}
    <Button type="button" size="sm" variant="ghost" aria-expanded={expanded} onClick={toggle}>
      {de ? 'Details und Expertenplanung' : 'Details and expert planning'}
    </Button>
    {expanded && <div className="space-y-3">
      <p>{de ? 'CoreVM teilt GPU-Zeit und Videospeicher unabhängig von Herstellerprofilen. Eine feste Rechenleistung ist nicht garantiert.'
        : 'CoreVM shares GPU time and video memory independently of manufacturer profiles. Compute performance is not guaranteed.'}</p>
      {devices.length > 1 && <article className="wrap-anywhere"><Card className="space-y-3">
        <ExpertPlan endpoint={endpoint} devices={unique} duplicate={duplicates.join(', ') || undefined} />
      </Card></article>}
      {unique.map((gpu, index) => <GpuCard key={gpu.bdf} gpu={gpu} endpoint={endpoint} single={devices.length === 1}
        number={unique.length > 1 ? index + 1 : undefined} />)}
    </div>}
  </>
}
