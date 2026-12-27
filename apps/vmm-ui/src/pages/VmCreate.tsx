import { registeredVolumes, StorageHostLost } from '../api/registeredVolumes'
import { volumeRoot } from '../api/coreSan'
import { type ReactNode, useCallback, useEffect, useState } from 'react'
import { Link, useNavigate, useParams } from 'react-router-dom'
import { Info, Monitor, SlidersHorizontal, HardDrive, Cpu, MemoryStick, Search, Plus, Workflow, Boxes } from 'lucide-react'
import api from '../api/client'
import type { VmConfig, VmDetail, Cluster, Host } from '../api/types'
import { useClusterStore } from '../stores/clusterStore'
import TabBar from '../components/TabBar'
import SectionCard from '../components/SectionCard'
import FormField from '../components/FormField'
import TextInput from '../components/TextInput'
import Select from '../components/Select'
import Toggle from '../components/Toggle'
import Button from '../components/Button'
import { StepHeading, Review } from '../components/Guide'
import useAccess from '../hooks/useAccess'
import { useVmStore } from '../stores/vmStore'
import { guestOsLabel, formatRam } from '../utils/format'
import axios from 'axios'
import PoolBrowser from '../components/PoolBrowser'
import CreateDiskDialog from '../components/CreateDiskDialog'
import CoreSanFilePicker from '../components/CoreSanFilePicker'

const tabs = [
  { id: 'general', label: 'General' },
  { id: 'hardware', label: 'Hardware' },
  { id: 'network', label: 'Network' },
  { id: 'storage', label: 'Storage' },
]

const guestOsOptions = [
  { value: 'other', label: 'Other' },
  { value: 'win11', label: 'Windows 11' }, { value: 'win10', label: 'Windows 10' },
  { value: 'win8', label: 'Windows 8' }, { value: 'win7', label: 'Windows 7' },
  { value: 'winserver2022', label: 'Windows Server 2022' },
  { value: 'winserver2019', label: 'Windows Server 2019' },
  { value: 'ubuntu', label: 'Ubuntu' }, { value: 'debian', label: 'Debian' },
  { value: 'fedora', label: 'Fedora' }, { value: 'arch', label: 'Arch Linux' },
  { value: 'linux', label: 'Linux (Other)' }, { value: 'anyos', label: 'AnyOS' },
  { value: 'freebsd', label: 'FreeBSD' },
  { value: 'dos', label: 'DOS / FreeDOS' },
]

const biosOptions = [
  { value: 'seabios', label: 'SeaBIOS (Legacy BIOS)' },
  { value: 'uefi', label: 'UEFI' },
  { value: 'corevm', label: 'CoreVM BIOS' },
]

const bootOptions = [
  { value: 'diskfirst', label: 'Disk (SATA 0)' },
  { value: 'cdfirst', label: 'CD-ROM' },
  { value: 'floppyfirst', label: 'Floppy' },
]

const gpuOptions = [
  { value: 'stdvga', label: 'Standard VGA (Bochs VBE)' },
  { value: 'virtiogpu', label: 'VirtIO GPU' },
  { value: 'intelhd', label: 'Intel HD Graphics (native driver)' },
]

const nicOptions = [
  { value: 'e1000', label: 'Intel E1000' },
  { value: 'virtionet', label: 'VirtIO Net' },
]

const netModeOptions = [
  { value: 'usermode', label: 'User Mode (NAT/SLIRP)' },
  { value: 'bridge', label: 'Bridged' },
  { value: 'disconnected', label: 'Disconnected' },
]

const cacheOptions = [
  { value: 'none', label: 'None' },
  { value: 'writeback', label: 'Write Back' },
  { value: 'writethrough', label: 'Write Through' },
]

function SettingsDetails({ compact, title, description, reveal, children }: {
  compact: boolean
  title: string
  description: string
  reveal?: boolean
  children: ReactNode
}) {
  if (!compact) return children
  return (
    <details open={reveal} className="mt-4 rounded-xl border border-vmm-border bg-vmm-surface">
      <summary className="cursor-pointer rounded-xl p-4 text-sm font-medium">
        {title}
        <span className="block mt-1 text-vmm-text-dim font-normal wrap-anywhere">{description}</span>
      </summary>
      <div className="space-y-3 px-3 pb-3">{children}</div>
    </details>
  )
}

export default function VmCreate() {
  const { id } = useParams<{ id: string }>()
  const isEdit = !!id
  const navigate = useNavigate()
  const { backendMode } = useClusterStore()
  const isCluster = backendMode === 'cluster'
  const [activeTab, setActiveTab] = useState('general')
  const { operator } = useAccess()
  const [guided, setGuided] = useState(!isEdit)
  const [placement, setPlacement] = useState<'loading' | 'ready' | 'error'>('loading')
  const [configFailed, setConfigFailed] = useState(false)
  const steps = [...tabs, { id: 'review', label: 'Review configuration' }]
  const step = steps.findIndex(tab => tab.id === activeTab)
  const [saving, setSaving] = useState(false)
  const [loading, setLoading] = useState(isEdit)
  const [error, setError] = useState('')
  const [isoBrowserOpen, setIsoBrowserOpen] = useState(false)
  const [diskBrowserOpen, setDiskBrowserOpen] = useState(false)
  const [createDiskOpen, setCreateDiskOpen] = useState(false)
  // sanIsoBrowserOpen removed — PoolBrowser now includes SAN volumes
  const [sanDiskBrowserOpen, setSanDiskBrowserOpen] = useState(false)

  // Cluster-mode: cluster and host selection
  const [clusters, setClusters] = useState<Cluster[]>([])
  const [hosts, setHosts] = useState<Host[]>([])
  const [selectedClusterId, setSelectedClusterId] = useState('')
  const [selectedHostId, setSelectedHostId] = useState('')  // '' = auto-placement

  const [original, setOriginal] = useState<string[]>([])
  const [bindings, setBindings] = useState<Record<string, string>>({})
  const storageKey = JSON.stringify([selectedClusterId, selectedHostId])
  function resetMedia(reason: string) {
    setBindings({})
    if (form.disk_images.length || form.iso_image) {
      setForm(current => ({ ...current, disk_images: [], iso_image: '' }))
      setError(reason + ' changed. Select disks and installation media again. No files were deleted.')
    }
  }

  function attach(path: string, volumeId?: string, iso = false) {
    if (isCluster && volumeId) setBindings(b => ({ ...b, [path]: volumeId }))
    if (iso) set('iso_image', path)
    else set('disk_images', [...form.disk_images, path])
  }

  // SDN network selection (cluster mode)
  interface SdnNetwork { id: number; cluster_id: string; name: string; subnet: string; gateway: string }
  const [sdnNetworks, setSdnNetworks] = useState<SdnNetwork[]>([])
  const [selectedNetworkId, setSelectedNetworkId] = useState<number | null>(null)

  // viSwitch selection (cluster mode)
  interface ViSwitchOption { id: number; cluster_id: string; name: string; uplink_policy: string; max_ports: number; port_count: number }
  const [viSwitches, setViSwitches] = useState<ViSwitchOption[]>([])
  const [selectedViSwitchId, setSelectedViSwitchId] = useState<number | null>(null)
  const [netConnectionType, setNetConnectionType] = useState<'network' | 'viswitch'>('network')

  const [form, setForm] = useState<VmConfig>({
    uuid: '', name: '', guest_os: 'other', guest_arch: 'x64',
    ram_mb: 2048, cpu_cores: 2, disk_images: [], iso_image: '',
    boot_order: 'cdfirst', bios_type: 'seabios', gpu_model: 'stdvga',
    vram_mb: 16, nic_model: 'e1000', net_enabled: true, net_mode: 'usermode',
    net_host_nic: '', mac_mode: 'dynamic', mac_address: '',
    audio_enabled: true, usb_tablet: true, ram_alloc: 'ondemand',
    diagnostics: false, disk_cache_mb: 0, disk_cache_mode: 'none',
  })

  const hostLost = useCallback((current: Host[]) => {
    setHosts(current)
    // Only the unsaved creation draft is bound to the selected host.
    // Never detach existing VM media in response to an inventory read.
    if (!isEdit) {
      setBindings({})
      setForm(previous => ({ ...previous, disk_images: [], iso_image: '' }))
      setError('Selected host removed. Choose a new host in General and reselect media. No files were deleted.')
    }
  }, [isEdit])

  // Load existing VM config for edit mode
  useEffect(() => {
    if (isEdit) {
      api.get<VmDetail & { vm?: { cluster_id?: string; host_id?: string } }>(`/api/vms/${id}`).then(({ data }) => {
        if (isCluster) setSelectedClusterId(data.vm?.cluster_id || data.cluster_id || '')
        if (isCluster) setSelectedHostId(data.vm?.host_id || data.host_id || '')
        if (!data.config) throw new Error('Missing configuration')
        setOriginal([...(data.config.disk_images ?? []), data.config.iso_image || ''])
        setForm(current => ({ ...current, ...data.config, disk_images: data.config.disk_images ?? [] }))
        setLoading(false)
      }).catch(() => {
        setConfigFailed(true)
        setLoading(false)
      })
    }
  }, [id, isEdit, isCluster])

  // Load clusters and hosts in cluster mode
  useEffect(() => {
    if (!isCluster) return
    Promise.all([api.get<Cluster[]>('/api/clusters'), api.get<Host[]>('/api/hosts')])
      .then(([groups, nodes]) => {
        setClusters(groups.data)
        if (!isEdit && groups.data.length === 1) setSelectedClusterId(current => current || groups.data[0].id)
        setHosts(nodes.data)
        setPlacement('ready')
      }).catch(() => setPlacement('error'))
    api.get<SdnNetwork[]>('/api/networks').then(({ data }) => setSdnNetworks(data)).catch(() => {})
    api.get('/api/viswitches').then(({ data }) => setViSwitches(data)).catch(() => {})
  }, [isCluster, isEdit])

  // Filter hosts by selected cluster
  const clusterHosts = hosts.filter(h => h.cluster_id === selectedClusterId && h.status === 'online' && !h.maintenance_mode)

  const set = <K extends keyof VmConfig>(key: K, val: VmConfig[K]) =>
    setForm((f) => ({ ...f, [key]: val }))

  const selectedHost = clusterHosts.find(h => h.id === selectedHostId)
  const network = selectedNetworkId ? sdnNetworks.find(n => n.id === selectedNetworkId)?.name
    : selectedViSwitchId ? viSwitches.find(v => v.id === selectedViSwitchId)?.name
    : netModeOptions.find(n => n.value === form.net_mode)?.label

  function validate(tab: string) {
    if (tab === 'general') {
      if (!form.name.trim()) return 'Enter a machine name.'
      if (isCluster && !isEdit && placement === 'loading') return 'Wait for placement options to load.'
      if (isCluster && !isEdit && (!selectedClusterId || !clusterHosts.length)) return 'Select a cluster with an online host.'
      if (isCluster && !isEdit && selectedHostId && !selectedHost) return 'Choose an available host.'
    }
    if (tab === 'hardware') {
      if (!Number.isInteger(form.cpu_cores) || form.cpu_cores < 1 || form.cpu_cores > 32) return 'Choose 1 to 32 CPU cores.'
      if (!Number.isInteger(form.ram_mb) || form.ram_mb < 64) return 'Enter at least 64 MB of memory.'
      if (!Number.isInteger(form.vram_mb) || form.vram_mb < 8 || form.vram_mb > 256) return 'Choose 8 to 256 MB of video memory.'
      if (selectedHost && (selectedHost.free_ram_mb < form.ram_mb || selectedHost.cpu_cores < form.cpu_cores)) return 'The selected host has insufficient CPU or free memory. Reduce the allocation or change hosts.'
    }
    if (tab === 'network' && form.net_enabled) {
      if (isCluster && netConnectionType === 'viswitch' && !selectedViSwitchId) return 'Choose a viSwitch or change the connection type.'
      if (form.mac_mode === 'static' && !/^([0-9a-f]{2}:){5}[0-9a-f]{2}$/i.test(form.mac_address)) return 'Enter six hexadecimal pairs for the MAC address.'
    }
    if (tab === 'storage') {
      if (!Number.isInteger(form.disk_cache_mb) || form.disk_cache_mb < 0) return 'Disk cache must be zero or a positive whole number.'
      if (new Set(form.disk_images).size !== form.disk_images.length) return 'Remove duplicate disk attachments.'
    }
    return ''
  }

  function go(tab: string) {
    setError('')
    setActiveTab(tab)
  }

  function advance() {
    const problem = validate(activeTab)
    if (problem) return setError(problem)
    go(steps[step + 1].id)
  }

  const handleSave = async () => {
    if (saving || !operator || (guided && activeTab !== 'review')) return
    for (const tab of tabs) {
      const problem = validate(tab.id)
      if (problem) {
        setActiveTab(tab.id)
        setError(problem)
        return
      }
    }
    setSaving(true)
    setError('')
    try {
      const images = [...form.disk_images, form.iso_image || '']
      if (isCluster && images.some(Boolean) && (!isEdit || JSON.stringify(images) !== JSON.stringify(original))) {
        const paths = images.filter(Boolean)
        if (!selectedClusterId || paths.some(path => !volumeRoot(path))) {
          setActiveTab('storage')
          setError('Mixed or local images cannot be attached. Choose registered CoreSAN disks and an optional CoreSAN ISO.')
          return
        }
        const volumes = await registeredVolumes(selectedClusterId, selectedHostId)
        if (paths.some(path => !volumes.some(v => '/vmm/san/' + v.name === volumeRoot(path) &&
          (bindings[path] ? bindings[path] === v.id : original.includes(path))))) {
          setActiveTab('storage')
          setError('Storage changed or is unavailable. Recheck the host and select images from registered online CoreSAN volumes.')
          return
        }
      }
      if (isEdit) {
        await api.put(`/api/vms/${id}`, form)
        navigate(`/vms/${id}`)
      } else if (isCluster) {
        // Cluster mode: send cluster_id, host_id, and config separately
        const { data } = await api.post('/api/vms', {
          name: form.name,
          description: '',
          cluster_id: selectedClusterId,
          host_id: selectedHostId || undefined,
          config: { ...form, uuid: '' },
          network_id: form.net_enabled && netConnectionType === 'network' ? (selectedNetworkId || undefined) : undefined,
          viswitch_id: form.net_enabled && netConnectionType === 'viswitch' ? (selectedViSwitchId || undefined) : undefined,
        })
        if (!data?.id || data.error || data.ok === false || data.state !== 'stopped') {
          setError('VM creation unconfirmed. Check the VM inventory and host assignment before retrying.')
          return
        }
        navigate(`/vms/${encodeURIComponent(data.id)}`)
      } else {
        const { data } = await api.post('/api/vms', { ...form, uuid: '' })
        navigate(`/vms/${data.id}`)
      }
      useVmStore.getState().fetchVms().catch(() => {})
    } catch (e) {
      if (e instanceof StorageHostLost) {
        hostLost(e.hosts)
        if (isEdit) setError('The assigned host was removed. Reload the VM configuration before changing storage.')
      } else setError(axios.isAxiosError(e) ? e.response?.data?.error || e.message : 'Failed to save VM')
    } finally {
      setSaving(false)
    }
  }

  if (!operator) return <p>VM configuration requires an operator or administrator.</p>
  if (configFailed) return <p role="alert">Cannot load this configuration. <Link className="text-vmm-accent" to="/machines/list">Return to machines</Link></p>
  if (loading) return <div className="text-vmm-text-muted py-12 text-center">Loading configuration...</div>

  return (
    <div className={isEdit ? 'max-w-3xl mx-auto space-y-5' : 'space-y-5'}>
      <div className="flex items-center justify-between flex-wrap gap-3">
        <h1 className="text-2xl">{isEdit ? 'VM Settings' : 'Create VM'}</h1>
        {isEdit && <span className="wrap-anywhere text-vmm-text-dim">{form.name}</span>}
        {!isEdit && <Button variant="outline" size="sm" disabled={saving} onClick={() => {
          if (activeTab === 'review') go('general')
          setGuided(!guided)
        }}>{guided ? 'Expert mode' : 'Guided setup'}</Button>}
      </div>
      {guided ? <StepHeading steps={steps.map(tab => tab.label)} index={step}>
        {[
          'Name the machine, choose its operating system and select installation media if needed.',
          'Allocate CPU and memory. Leave enough capacity for the host and other machines.',
          'Use NAT for outbound access or choose the network your guest should join.',
          'Attach existing disks or create one. New disks are allocated immediately and remain if you cancel.',
          'Check placement, resources and boot media. The VM is created only when you confirm.',
        ][step]}
      </StepHeading> : isEdit ? (
        <div className="grid grid-cols-2 sm:grid-cols-4 gap-1 bg-vmm-border/60 rounded-xl p-1">
          {tabs.map(tab => (
            <button type="button" key={tab.id} aria-pressed={tab.id === activeTab} onClick={() => go(tab.id)}
              className={`cursor-pointer py-2 rounded-lg text-sm font-medium ${tab.id === activeTab
                ? 'bg-vmm-surface text-vmm-text shadow-sm' : 'text-vmm-text-dim hover:text-vmm-text'}`}>
              {tab.label}
            </button>
          ))}
        </div>
      ) : <TabBar tabs={tabs} active={activeTab} onChange={go} />}
      {isCluster && !isEdit && placement === 'loading' && <p role="status">Loading placement options…</p>}
      {isCluster && !isEdit && placement === 'error' && <p role="alert">Cannot load placement options. Check the cluster connection and reload.</p>}
      {isCluster && !isEdit && placement === 'ready' && !clusters.length && <p>No clusters available. <Link className="text-vmm-accent" to="/">Open cluster overview</Link></p>}

      {/* ── General ───────────────────────────────────────────────── */}
      {activeTab === 'general' && (
        <div className="space-y-5">
          {/* Cluster/Host placement — only in cluster mode */}
          {isCluster && !isEdit && (
            <SectionCard icon={<Workflow size={18} />} title="Placement">
              <div className="grid grid-cols-1 sm:grid-cols-2 gap-6">
                <FormField label="Cluster">
                  <Select disabled={saving} aria-label="Cluster"
                    options={[{ value: '', label: 'Choose a cluster' }, ...clusters.map(c => ({ value: c.id, label: `${c.name} · ${c.id} (${c.host_count} hosts, ${c.vm_count} VMs)` }))]}
                    value={selectedClusterId}
                    onChange={(e) => { setSelectedClusterId(e.target.value); setSelectedHostId('')
                      resetMedia('Cluster')
                      if (selectedNetworkId || selectedViSwitchId) set('net_mode', 'usermode')
                      setSelectedNetworkId(null); setSelectedViSwitchId(null) }}
                  />
                </FormField>
                <FormField label="Target Host">
                  <Select disabled={saving} aria-label="Target Host"
                    options={[
                      { value: '', label: 'Auto (Best Fit)' },
                      ...(selectedHostId && !selectedHost ? [{ value: selectedHostId, label: 'Unavailable · ' + selectedHostId }] : []),
                      ...clusterHosts.map(h => ({
                        value: h.id,
                        label: `${h.hostname} (${h.free_ram_mb} MB free)`
                      }))
                    ]}
                    value={selectedHostId}
                    onChange={(e) => {
                      setSelectedHostId(e.target.value)
                      resetMedia('Host')
                    }}
                  />
                  <p className="text-xs text-vmm-text-muted mt-1">
                    {selectedHostId ? selectedHost ? 'VM will be placed on the selected host' : 'Choose another host before continuing.' : 'The scheduler selects an eligible host.'}
                  </p>
                </FormField>
              </div>
              {selectedClusterId && clusterHosts.length === 0 && (
                <div className="mt-3 bg-yellow-500/10 border border-yellow-500/30 text-yellow-400 rounded-lg p-3 text-xs">
                  No online hosts in this cluster. <Link className="underline" to="/cluster/hosts">Check hosts</Link> before creating VMs.
                </div>
              )}
            </SectionCard>
          )}

          <div className={isEdit ? 'space-y-4' : 'grid grid-cols-1 lg:grid-cols-[1fr_340px] gap-5'}>
            <SectionCard icon={<Info size={18} />} title="Basic Information">
              <div className="space-y-5">
                <FormField label="Machine Name">
                  <TextInput aria-label="Machine Name" value={form.name} onChange={(e) => set('name', e.target.value)} placeholder="ubuntu-prod-01" />
                </FormField>
                <FormField label="Guest OS">
                  <Select aria-label="Guest OS" options={guestOsOptions} value={form.guest_os} onChange={(e) => set('guest_os', e.target.value)} />
                </FormField>
                <FormField label="Architecture">
                  <Select aria-label="Architecture" options={[{ value: 'x64', label: '64-bit (x86_64)' }, { value: 'x86', label: '32-bit (x86)' }]}
                    value={form.guest_arch} onChange={(e) => set('guest_arch', e.target.value)} />
                </FormField>
              </div>
            </SectionCard>
            <SettingsDetails compact={isEdit} title="Firmware"
              description={biosOptions.find(option => option.value === form.bios_type)?.label || form.bios_type}>
              <SectionCard icon={<Monitor size={18} />} title="Firmware">
                <FormField label="BIOS Type">
                  <Select aria-label="BIOS Type" options={biosOptions} value={form.bios_type} onChange={(e) => set('bios_type', e.target.value)} />
                </FormField>
                <p className="text-xs text-vmm-text-muted mt-3 leading-relaxed">
                  {form.bios_type === 'uefi'
                    ? 'Modern 64-bit firmware. Supports large disks and secure boot. Recommended for Windows 11.'
                    : form.bios_type === 'seabios'
                    ? 'Traditional BIOS. Compatible with all guest operating systems.'
                    : 'CoreVM minimal BIOS. Fast boot, limited compatibility.'}
                </p>
              </SectionCard>
            </SettingsDetails>
          </div>
          <SettingsDetails compact={isEdit} title="Boot options and ISO"
            description={[bootOptions.find(option => option.value === form.boot_order)?.label, form.iso_image].filter(Boolean).join(' · ')}>
            <SectionCard icon={<SlidersHorizontal size={18} />} title="Boot Options">
              <div className="grid grid-cols-1 sm:grid-cols-2 gap-8">
                <FormField label="Boot Order">
                  <div className="space-y-2">
                    {bootOptions.map((opt) => (
                      <button type="button" aria-pressed={form.boot_order === opt.value} key={opt.value} onClick={() => set('boot_order', opt.value)}
                        className={`flex w-full items-center gap-3 px-4 py-3 rounded-lg border cursor-pointer transition-colors
                          ${form.boot_order === opt.value ? 'border-vmm-accent/50 bg-vmm-accent/5' : 'border-vmm-border bg-vmm-bg-alt hover:border-vmm-border-light'}`}>
                        <HardDrive size={14} className="text-vmm-text-muted" />
                        <span className="text-sm text-vmm-text">{opt.label}</span>
                        {form.boot_order === opt.value && (
                          <span className="ml-auto px-2 py-0.5 bg-vmm-accent/20 text-vmm-accent text-[10px] font-bold rounded">1ST</span>
                        )}
                      </button>
                    ))}
                  </div>
                </FormField>
                <FormField label="ISO Image">
                  <div className="flex flex-wrap gap-2">
                    <TextInput aria-label="ISO Image" readOnly={isCluster} value={form.iso_image} onChange={(e) => set('iso_image', e.target.value)}
                      placeholder={isCluster ? 'Browse CoreSAN' : '/path/to/image.iso'} className="min-w-0 flex-1" />
                    <Button variant="outline" size="md" icon={<Search size={14} />}
                      disabled={isCluster && !selectedClusterId} onClick={() => setIsoBrowserOpen(true)}>Browse</Button>
                    {isCluster && form.iso_image && <Button variant="ghost" onClick={() => set('iso_image', '')}>Detach ISO</Button>}
                  </div>
                </FormField>
              </div>
            </SectionCard>
          </SettingsDetails>
        </div>
      )}

      {/* ── Hardware ──────────────────────────────────────────────── */}
      {activeTab === 'hardware' && (
        <div className="space-y-5">
          <SectionCard icon={<Cpu size={18} />} title="Compute Resources">
            <div className="grid grid-cols-1 sm:grid-cols-2 gap-6">
              <FormField label="CPU Cores">
                <TextInput aria-label="CPU Cores" type="number" min={1} max={32} value={form.cpu_cores} onChange={(e) => set('cpu_cores', Number(e.target.value))} />
              </FormField>
              <FormField label="Memory (MB)">
                <TextInput aria-label="Memory (MB)" type="number" min={64} step={1} value={form.ram_mb} onChange={(e) => set('ram_mb', Number(e.target.value))} />
              </FormField>
            </div>
          </SectionCard>
          <SettingsDetails compact={isEdit} title="Display and peripherals" reveal={!!error}
            description={[gpuOptions.find(option => option.value === form.gpu_model)?.label, form.vram_mb + ' MB'].join(' · ')}>
            <SectionCard icon={<Monitor size={18} />} title="Display">
              <div className="grid grid-cols-1 sm:grid-cols-2 gap-6">
                <FormField label="GPU Model">
                  <Select aria-label="GPU Model" options={gpuOptions} value={form.gpu_model} onChange={(e) => set('gpu_model', e.target.value)} />
                </FormField>
                <FormField label="Video RAM (MB)">
                  <TextInput aria-label="Video RAM (MB)" type="number" min={8} max={256} value={form.vram_mb} onChange={(e) => set('vram_mb', Number(e.target.value))} />
                </FormField>
              </div>
            </SectionCard>
            <SectionCard icon={<MemoryStick size={18} />} title="Peripherals">
              <Toggle label="Audio (AC97)" description="Enable virtual sound card." enabled={form.audio_enabled} onChange={(v) => set('audio_enabled', v)} />
              <Toggle label="USB Tablet" description="Absolute mouse positioning (recommended for web console)." enabled={form.usb_tablet} onChange={(v) => set('usb_tablet', v)} />
              <Toggle label="Diagnostics" description="Enable detailed logging for troubleshooting." enabled={form.diagnostics} onChange={(v) => set('diagnostics', v)} />
            </SectionCard>
          </SettingsDetails>
        </div>
      )}

      {/* ── Network ──────────────────────────────────────────────── */}
      {activeTab === 'network' && (
        <div className="space-y-5">
          <SectionCard icon={<Monitor size={18} />} title="Network Adapter">
            <Toggle label="Enable Networking" description="Connect a virtual NIC to the VM." enabled={form.net_enabled} onChange={(v) => set('net_enabled', v)} />
            {form.net_enabled && (
              <div className="mt-4 space-y-4">
                {/* Network connection selector — cluster mode only */}
                {isCluster && (
                  <>
                    <FormField label="Connection Type">
                      <Select aria-label="Connection Type"
                        options={[
                          { value: 'network', label: 'Virtual Network (direct bridge)' },
                          { value: 'viswitch', label: 'viSwitch (managed switch with uplink teaming)' },
                        ]}
                        value={netConnectionType}
                        onChange={(e) => {
                          const t = e.target.value as 'network' | 'viswitch'
                          setNetConnectionType(t)
                          if (selectedNetworkId || selectedViSwitchId) set('net_mode', 'usermode')
                          if (t === 'viswitch') { setSelectedNetworkId(null) }
                          else { setSelectedViSwitchId(null) }
                        }}
                      />
                    </FormField>

                    {netConnectionType === 'network' && (
                      <FormField label="Virtual Network (SDN)">
                        <Select aria-label="Virtual Network (SDN)"
                          options={[
                            { value: '', label: 'Default (NAT/SLIRP — 10.0.2.0/24)' },
                            ...sdnNetworks
                              .filter(n => !selectedClusterId || n.cluster_id === selectedClusterId)
                              .map(n => ({ value: String(n.id), label: `${n.name} (${n.subnet})` }))
                          ]}
                          value={selectedNetworkId ? String(selectedNetworkId) : ''}
                          onChange={(e) => {
                            const id = e.target.value ? parseInt(e.target.value) : null
                            setSelectedNetworkId(id)
                            if (!id) set('net_mode', 'usermode')
                            if (id) {
                              set('net_mode', 'bridge')
                              set('net_enabled', true)
                            }
                          }}
                        />
                        {selectedNetworkId && (
                          <p className="text-xs text-vmm-text-muted mt-1">
                            The VM will be bridged into this network and receive its IP via DHCP. Cross-host communication is handled via VXLAN overlay.
                          </p>
                        )}
                      </FormField>
                    )}

                    {netConnectionType === 'viswitch' && (
                      <FormField label="viSwitch">
                        <Select aria-label="viSwitch"
                          options={[
                            { value: '', label: 'Select a viSwitch...' },
                            ...viSwitches
                              .filter(vs => !selectedClusterId || vs.cluster_id === selectedClusterId)
                              .map(vs => ({
                                value: String(vs.id),
                                label: `${vs.name} (${vs.uplink_policy === 'roundrobin' ? 'Round-Robin' : 'Failover'}, ${vs.port_count ?? 0}/${vs.max_ports} ports)`,
                              }))
                          ]}
                          value={selectedViSwitchId ? String(selectedViSwitchId) : ''}
                          onChange={(e) => {
                            const id = e.target.value ? parseInt(e.target.value) : null
                            setSelectedViSwitchId(id)
                            if (!id) set('net_mode', 'usermode')
                            if (id) {
                              set('net_mode', 'bridge')
                              set('net_enabled', true)
                            }
                          }}
                        />
                        {selectedViSwitchId && (
                          <p className="text-xs text-vmm-text-muted mt-1">
                            A port on this viSwitch will be automatically allocated. The VM connects via the switch's uplinks with teaming and traffic type control.
                          </p>
                        )}
                      </FormField>
                    )}
                  </>
                )}

                <div className="grid grid-cols-1 sm:grid-cols-2 gap-6">
                  <FormField label="NIC Model">
                    <Select aria-label="NIC Model" options={nicOptions} value={form.nic_model} onChange={(e) => set('nic_model', e.target.value)} />
                  </FormField>
                  {/* Hide network mode in cluster mode when SDN or viSwitch is selected */}
                  {(!isCluster || (!selectedNetworkId && !selectedViSwitchId)) && (
                    <FormField label="Network Mode">
                      <Select aria-label="Network Mode" options={netModeOptions} value={form.net_mode} onChange={(e) => set('net_mode', e.target.value)} />
                    </FormField>
                  )}
                </div>
                {form.net_mode === 'bridge' && !selectedNetworkId && !selectedViSwitchId && (
                  <FormField label="Host Bridge Interface">
                    <TextInput aria-label="Host Bridge Interface" value={form.net_host_nic} onChange={(e) => set('net_host_nic', e.target.value)} placeholder="br0" />
                  </FormField>
                )}
                <SettingsDetails compact={isEdit} title="MAC address" reveal={!!error}
                  description={form.mac_mode === 'static' ? form.mac_address : 'Automatic'}>
                  <FormField label="MAC Address">
                    <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                      <Select aria-label="MAC mode" options={[{ value: 'dynamic', label: 'Dynamic (auto)' }, { value: 'static', label: 'Static' }]}
                        value={form.mac_mode} onChange={(e) => set('mac_mode', e.target.value)} />
                      {form.mac_mode === 'static' && (
                        <TextInput aria-label="MAC address" value={form.mac_address} onChange={(e) => set('mac_address', e.target.value)} placeholder="52:54:00:XX:XX:XX" />
                      )}
                    </div>
                  </FormField>
                </SettingsDetails>
              </div>
            )}
          </SectionCard>
        </div>
      )}

      {/* ── Storage ──────────────────────────────────────────────── */}
      {activeTab === 'storage' && (
        <SectionCard icon={<HardDrive size={18} />} title="Disk Images">
          {isCluster && <p className="mb-3 text-sm text-vmm-text-muted">New images require a registered, online CoreSAN volume. Changing storage rechecks all disks and the attached ISO.</p>}
          <div className="space-y-3">
            {form.disk_images.length === 0 ? (
              <div className="text-sm text-vmm-text-muted py-4 text-center border border-dashed border-vmm-border rounded-lg">
                No disks attached. Create a new disk or browse an existing one.
              </div>
            ) : form.disk_images.map((disk, i) => (
              <div key={i} className="flex items-center gap-2 bg-vmm-bg-alt border border-vmm-border rounded-lg px-4 py-3">
                <HardDrive size={14} className="text-vmm-text-muted flex-shrink-0" />
                <span className="text-sm text-vmm-text font-mono flex-1 truncate">{disk}</span>
                <Button variant="danger" size="sm" onClick={() => {
                  set('disk_images', form.disk_images.filter((_, j) => j !== i))
                }}>Detach</Button>
              </div>
            ))}
            <div className="flex flex-wrap gap-2">
              <Button variant="primary" size="sm" icon={<Plus size={14} />}
                disabled={isCluster && !selectedClusterId} onClick={() => setCreateDiskOpen(true)}>
                {isCluster ? 'Create SAN Disk' : 'Create New Disk'}
              </Button>
              <Button variant="outline" size="sm" icon={<Search size={14} />}
                disabled={isCluster && !selectedClusterId} onClick={() => setDiskBrowserOpen(true)}>
                {isCluster ? 'Browse CoreSAN' : 'Browse local'}
              </Button>
              {!isCluster && <Button variant="outline" size="sm" icon={<Boxes size={14} />}
                onClick={() => setSanDiskBrowserOpen(true)}>
                Browse SAN
              </Button>}
            </div>
          </div>
          <SettingsDetails compact={isEdit} title="Disk cache" reveal={!!error}
            description={cacheOptions.find(option => option.value === form.disk_cache_mode)?.label || form.disk_cache_mode}>
            <div className="grid grid-cols-1 sm:grid-cols-2 gap-6 mt-5 pt-5 border-t border-vmm-border">
              <FormField label="Disk Cache (MB)">
                <TextInput aria-label="Disk Cache (MB)" type="number" min={0} value={form.disk_cache_mb} onChange={(e) => set('disk_cache_mb', parseInt(e.target.value) || 0)} />
              </FormField>
              <FormField label="Cache Mode">
                <Select aria-label="Cache Mode" options={cacheOptions} value={form.disk_cache_mode} onChange={(e) => set('disk_cache_mode', e.target.value)} />
              </FormField>
            </div>
          </SettingsDetails>
        </SectionCard>
      )}

      {guided && activeTab === 'review' && <>
        <Review rows={[
          ['Name', form.name],
          ['Placement', isCluster ? `${clusters.find(c => c.id === selectedClusterId)?.name} · ${selectedClusterId} · ${selectedHost?.hostname || (selectedHostId ? 'Unavailable' : 'Automatic')}` : 'Local server'],
          ['Guest', `${guestOsLabel(form.guest_os)} · ${form.guest_arch} · ${form.bios_type}`],
          ['Resources', `${form.cpu_cores} vCPU · ${formatRam(form.ram_mb)}`],
          ['Network', form.net_enabled ? network : 'Disabled'],
          ['Boot first', bootOptions.find(item => item.value === form.boot_order)?.label],
          ['ISO', form.iso_image || 'None'],
          ['Disks', form.disk_images.join(', ') || 'None'],
        ]} />
        {!form.disk_images.length && <p className="text-vmm-warning text-sm">No disk attached. The guest has no persistent system disk.</p>}
      </>}

      {error && <p role="alert" className="text-sm text-vmm-danger wrap-anywhere">{error}</p>}
      <div className="flex flex-wrap items-center justify-end gap-3 border-t border-vmm-border py-4">
        <Button variant="ghost" disabled={saving} onClick={() => navigate(isEdit ? `/vms/${id}` : '/machines/list')}>Cancel</Button>
        {guided && step > 0 && <Button variant="outline" disabled={saving} onClick={() => go(steps[step - 1].id)}>Back</Button>}
        {guided && activeTab !== 'review' ? <Button onClick={advance}>Next</Button>
          : <Button onClick={handleSave} disabled={saving}>{saving ? 'Saving…' : isEdit ? 'Save Configuration' : 'Create machine'}</Button>}
      </div>

      {/* ── Dialogs ───────────────────────────────────────────────── */}
      {isoBrowserOpen && <PoolBrowser key={'iso-' + storageKey} open={isoBrowserOpen} onClose={() => setIsoBrowserOpen(false)}
        filterExt=".iso" title="Select ISO Image"
        clusterId={isCluster ? selectedClusterId : undefined} hostId={selectedHostId} onHostLost={hostLost}
        onSelect={(path, volume) => attach(path, volume, true)} />}

      {diskBrowserOpen && <PoolBrowser key={'disk-' + storageKey} open={diskBrowserOpen} onClose={() => setDiskBrowserOpen(false)}
        filterExt=".raw" title="Select Disk Image"
        clusterId={isCluster ? selectedClusterId : undefined} hostId={selectedHostId} onHostLost={hostLost}
        onSelect={attach} />}

      {createDiskOpen && <CreateDiskDialog key={storageKey} open={createDiskOpen} onClose={() => setCreateDiskOpen(false)}
        vmName={form.name || 'new-vm'} vmId={form.uuid}
        clusterId={isCluster ? selectedClusterId : undefined} hostId={selectedHostId} onHostLost={hostLost}
        onCreated={attach} />}

      {/* CoreSAN Disk Picker */}
      <CoreSanFilePicker open={sanDiskBrowserOpen} onClose={() => setSanDiskBrowserOpen(false)}
        title="Select Disk from CoreSAN" filterExt=".raw"
        onSelect={attach} />
    </div>
  )
}
