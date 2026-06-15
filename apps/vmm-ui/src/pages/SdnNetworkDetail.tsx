import { useEffect, useState } from 'react'
import { useParams, useNavigate } from 'react-router-dom'
import { Network, ArrowLeft, Wifi, Globe, Server, Plus, Trash2, Disc } from 'lucide-react'
import api from '../api/client'
import Card from '../components/Card'
import Button from '../components/Button'
import TextInput from '../components/TextInput'
import Select from '../components/Select'
import FormField from '../components/FormField'
import Dialog from '../components/Dialog'
import ConfirmDialog from '../components/ConfirmDialog'
import Badge from '../components/Badge'
import Loading from '../components/Loading'
import SectionLabel from '../components/SectionLabel'
import TabBar from '../components/TabBar'
import Toggle from '../components/Toggle'
import { toast } from '../stores/toastStore'
import { errorMessage } from '../utils/errors'
import { formatBytes } from '../utils/format'

interface VirtualNetwork {
  id: number; cluster_id: string; name: string; vlan_id: number | null
  subnet: string; gateway: string
  dhcp_enabled: boolean; dhcp_range_start: string; dhcp_range_end: string; dhcp_lease_secs: number
  dns_enabled: boolean; dns_domain: string; dns_upstream: string
  pxe_enabled: boolean; pxe_boot_file: string; pxe_tftp_root: string; pxe_next_server: string
  auto_register_dns: boolean
}

interface DhcpLease {
  id: number; mac_address: string; ip_address: string; hostname: string | null; vm_id: string | null
  lease_start: string; lease_end: string | null
}

interface DnsRecord {
  id: number; record_type: string; name: string; value: string; ttl: number; auto_registered: boolean
}

interface PxeEntry {
  id: number; name: string; iso_id: string | null; iso_path: string; boot_args: string; sort_order: number; enabled: boolean
}

interface Iso {
  id: string; name: string; path: string; size_bytes: number
}

const tabs = [
  { id: 'overview', label: 'Overview' },
  { id: 'settings', label: 'Settings' },
  { id: 'dhcp', label: 'DHCP' },
  { id: 'dns', label: 'DNS' },
  { id: 'pxe', label: 'PXE Boot' },
]

export default function SdnNetworkDetail() {
  const { id } = useParams<{ id: string }>()
  const navigate = useNavigate()
  const [tab, setTab] = useState('overview')
  const [net, setNet] = useState<VirtualNetwork | null>(null)
  const [leases, setLeases] = useState<DhcpLease[]>([])
  const [dnsRecords, setDnsRecords] = useState<DnsRecord[]>([])
  const [pxeEntries, setPxeEntries] = useState<PxeEntry[]>([])
  const [isos, setIsos] = useState<Iso[]>([])
  const [showAddPxe, setShowAddPxe] = useState(false)
  const [pxeForm, setPxeForm] = useState({ name: '', iso_path: '', boot_args: '' })
  const [showAddReservation, setShowAddReservation] = useState(false)
  const [reservationForm, setReservationForm] = useState({ mac_address: '', ip_address: '', hostname: '' })
  const [showAddDns, setShowAddDns] = useState(false)
  const [dnsForm, setDnsForm] = useState({ name: '', value: '', record_type: 'A' })
  const [confirm, setConfirm] = useState<null | { title: string; message: string; run: () => Promise<void> }>(null)

  const fetchData = () => {
    if (!id) return
    api.get(`/api/networks/${id}`).then(({ data }) => {
      setNet(data.network)
      setLeases(data.leases || [])
      setDnsRecords(data.dns_records || [])
      setPxeEntries(data.pxe_entries || [])
    }).catch(() => {})
    api.get<Iso[]>('/api/storage/isos').then(({ data }) => setIsos(data)).catch(() => {})
  }

  useEffect(() => { fetchData() }, [id])

  const updateField = async (updates: Record<string, any>) => {
    try {
      await api.put(`/api/networks/${id}`, updates)
      fetchData()
    } catch (e) {
      toast.error(errorMessage(e))
    }
  }

  const handleAddReservation = async () => {
    try {
      await api.post(`/api/networks/${id}/reservations`, {
        mac_address: reservationForm.mac_address,
        ip_address: reservationForm.ip_address,
        hostname: reservationForm.hostname || undefined,
      })
      setShowAddReservation(false)
      setReservationForm({ mac_address: '', ip_address: '', hostname: '' })
      fetchData()
    } catch (e) {
      toast.error(errorMessage(e))
    }
  }

  const handleAddDnsRecord = async () => {
    try {
      await api.post(`/api/networks/${id}/dns-records`, {
        record_type: dnsForm.record_type,
        name: dnsForm.name,
        value: dnsForm.value,
        ttl: 3600,
      })
      setShowAddDns(false)
      setDnsForm({ name: '', value: '', record_type: 'A' })
      fetchData()
    } catch (e) {
      toast.error(errorMessage(e))
    }
  }

  const runConfirmed = async () => {
    if (!confirm) return
    const action = confirm.run
    setConfirm(null)
    try {
      await action()
      fetchData()
    } catch (e) {
      toast.error(errorMessage(e))
    }
  }

  if (!net) return <Loading />

  const sourceBadge = (auto: boolean) => (
    <Badge tone={auto ? 'accent' : 'neutral'} size="sm">{auto ? 'Auto' : 'Manual'}</Badge>
  )

  return (
    <div className="space-y-5">
      <div className="flex items-center gap-3">
        <button onClick={() => navigate('/cluster/networks')} className="text-vmm-text-muted hover:text-vmm-text">
          <ArrowLeft size={20} />
        </button>
        <div className="flex-1">
          <h1 className="text-2xl font-bold text-vmm-text">{net.name}</h1>
          <p className="text-sm text-vmm-text-muted">{net.subnet} &bull; Gateway: {net.gateway} {net.vlan_id ? `• VLAN ${net.vlan_id}` : ''}</p>
        </div>
      </div>

      <TabBar tabs={tabs} active={tab} onChange={setTab} />

      {/* ── Overview ──────────────────────────────────────────────── */}
      {tab === 'overview' && (
        <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-4">
          <Card>
            <div className="p-4 text-center">
              <Network size={24} className="mx-auto mb-2 text-vmm-accent" />
              <div className="text-lg font-bold text-vmm-text">{net.subnet}</div>
              <div className="text-xs text-vmm-text-muted">Subnet</div>
            </div>
          </Card>
          <Card>
            <div className="p-4 text-center">
              <Wifi size={24} className={`mx-auto mb-2 ${net.dhcp_enabled ? 'text-vmm-success' : 'text-vmm-text-muted'}`} />
              <div className="text-lg font-bold text-vmm-text">{net.dhcp_enabled ? 'Active' : 'Off'}</div>
              <div className="text-xs text-vmm-text-muted">DHCP ({leases.length} leases)</div>
            </div>
          </Card>
          <Card>
            <div className="p-4 text-center">
              <Globe size={24} className={`mx-auto mb-2 ${net.dns_enabled ? 'text-vmm-success' : 'text-vmm-text-muted'}`} />
              <div className="text-lg font-bold text-vmm-text">{net.dns_enabled ? 'Active' : 'Off'}</div>
              <div className="text-xs text-vmm-text-muted">DNS ({dnsRecords.length} records)</div>
            </div>
          </Card>
          <Card>
            <div className="p-4 text-center">
              <Server size={24} className={`mx-auto mb-2 ${net.pxe_enabled ? 'text-vmm-success' : 'text-vmm-text-muted'}`} />
              <div className="text-lg font-bold text-vmm-text">{net.pxe_enabled ? 'Active' : 'Off'}</div>
              <div className="text-xs text-vmm-text-muted">PXE Boot</div>
            </div>
          </Card>

          {/* Topology diagram */}
          <div className="col-span-full">
            <Card>
              <div className="p-4">
                <SectionLabel>Network Topology</SectionLabel>
                <div className="mt-4 flex items-center justify-center gap-4 text-xs">
                  <div className="border border-vmm-accent/50 bg-vmm-accent/5 rounded-lg px-4 py-3 text-center">
                    <div className="text-vmm-accent font-semibold">Gateway</div>
                    <div className="text-vmm-text font-mono mt-1">{net.gateway}</div>
                  </div>
                  <div className="w-16 border-t border-dashed border-vmm-border" />
                  <div className="border border-vmm-border rounded-lg px-4 py-3 text-center">
                    <div className="text-vmm-text-muted font-semibold">{net.name}</div>
                    <div className="text-vmm-text font-mono mt-1">{net.subnet}</div>
                  </div>
                  <div className="w-16 border-t border-dashed border-vmm-border" />
                  <div className="space-y-1">
                    {net.dhcp_enabled && <div className="border border-vmm-border rounded px-3 py-1.5 flex items-center gap-2"><Wifi size={11} className="text-vmm-success" /> DHCP {net.dhcp_range_start}–{net.dhcp_range_end}</div>}
                    {net.dns_enabled && <div className="border border-vmm-border rounded px-3 py-1.5 flex items-center gap-2"><Globe size={11} className="text-vmm-success" /> DNS {net.dns_domain || '(no domain)'}</div>}
                    {net.pxe_enabled && <div className="border border-vmm-border rounded px-3 py-1.5 flex items-center gap-2"><Server size={11} className="text-vmm-success" /> PXE {net.pxe_boot_file}</div>}
                  </div>
                </div>
              </div>
            </Card>
          </div>
        </div>
      )}

      {/* ── Settings ─────────────────────────────────────────────── */}
      {tab === 'settings' && (
        <Card>
          <div className="p-5 space-y-5">
            <h3 className="text-sm font-semibold text-vmm-text">Network Configuration</h3>
            <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
              <FormField label="Network Name">
                <TextInput type="text" value={net.name}
                  onChange={e => setNet({ ...net, name: e.target.value })}
                  onBlur={e => updateField({ name: e.target.value })} />
              </FormField>
              <FormField label="Subnet (CIDR)">
                <TextInput type="text" value={net.subnet}
                  onChange={e => setNet({ ...net, subnet: e.target.value })}
                  onBlur={e => updateField({ subnet: e.target.value })} />
              </FormField>
              <FormField label="Gateway">
                <TextInput type="text" value={net.gateway}
                  onChange={e => setNet({ ...net, gateway: e.target.value })}
                  onBlur={e => updateField({ gateway: e.target.value })} />
              </FormField>
              <FormField label="VLAN ID (optional)">
                <TextInput type="number" value={net.vlan_id ?? ''}
                  onChange={e => setNet({ ...net, vlan_id: e.target.value ? parseInt(e.target.value) : null })}
                  onBlur={e => updateField({ vlan_id: e.target.value ? parseInt(e.target.value) : null })}
                  placeholder="None" />
              </FormField>
            </div>
            <p className="text-xs text-vmm-text-muted">
              Changes are saved automatically when you leave a field.
            </p>
          </div>
        </Card>
      )}

      {/* ── DHCP ──────────────────────────────────────────────────── */}
      {tab === 'dhcp' && (
        <div className="space-y-4">
          <Card>
            <div className="p-4 space-y-3">
              <Toggle label="DHCP Server" description="Automatically assign IP addresses to VMs on this network"
                enabled={net.dhcp_enabled} onChange={v => updateField({ dhcp_enabled: v })} />
              {net.dhcp_enabled && (
                <div className="grid grid-cols-2 sm:grid-cols-4 gap-3 mt-3">
                  <FormField label="Range Start">
                    <TextInput type="text" value={net.dhcp_range_start}
                      onBlur={e => updateField({ dhcp_range_start: e.target.value })}
                      onChange={e => setNet({ ...net, dhcp_range_start: e.target.value })} />
                  </FormField>
                  <FormField label="Range End">
                    <TextInput type="text" value={net.dhcp_range_end}
                      onBlur={e => updateField({ dhcp_range_end: e.target.value })}
                      onChange={e => setNet({ ...net, dhcp_range_end: e.target.value })} />
                  </FormField>
                  <FormField label="Lease Time (sec)">
                    <TextInput type="number" value={net.dhcp_lease_secs}
                      onBlur={e => updateField({ dhcp_lease_secs: parseInt(e.target.value) || 3600 })}
                      onChange={e => setNet({ ...net, dhcp_lease_secs: parseInt(e.target.value) || 3600 })} />
                  </FormField>
                  <FormField label="Gateway">
                    <TextInput type="text" value={net.gateway} disabled />
                  </FormField>
                </div>
              )}
            </div>
          </Card>

          {net.dhcp_enabled && (
            <>
              {/* Static Reservations */}
              <div>
                <div className="flex items-center justify-between mb-2">
                  <SectionLabel>Static Reservations (MAC → IP)</SectionLabel>
                  <Button size="sm" icon={<Plus size={12} />} onClick={() => setShowAddReservation(true)}>Add Reservation</Button>
                </div>
                {leases.filter(l => l.lease_end === '9999-12-31 23:59:59').length > 0 && (
                  <Card padding={false}>
                    <table className="w-full text-sm">
                      <thead>
                        <tr className="border-b border-vmm-border text-xs text-vmm-text-muted uppercase tracking-wider">
                          <th className="text-left px-4 py-2">MAC Address</th>
                          <th className="text-left px-4 py-2">IP Address</th>
                          <th className="text-left px-4 py-2">Hostname</th>
                          <th className="text-right px-4 py-2"></th>
                        </tr>
                      </thead>
                      <tbody>
                        {leases.filter(l => l.lease_end === '9999-12-31 23:59:59').map(l => (
                          <tr key={l.id} className="border-b border-vmm-border last:border-b-0">
                            <td className="px-4 py-2 font-mono text-vmm-text">{l.mac_address}</td>
                            <td className="px-4 py-2 font-mono text-vmm-accent">{l.ip_address}</td>
                            <td className="px-4 py-2 text-vmm-text">{l.hostname || '—'}</td>
                            <td className="px-4 py-2 text-right">
                              <button onClick={() => setConfirm({
                                title: 'Delete Reservation',
                                message: `Delete the static reservation for ${l.mac_address} (${l.ip_address})?`,
                                run: () => api.delete(`/api/networks/${id}/${l.id}/reservation`),
                              })}
                                className="text-vmm-text-muted hover:text-vmm-danger"><Trash2 size={13} /></button>
                            </td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </Card>
                )}
              </div>

              {/* Dynamic Leases */}
              <div>
                <SectionLabel>{`Active Leases (${leases.filter(l => l.lease_end !== '9999-12-31 23:59:59').length})`}</SectionLabel>
                <Card padding={false}>
                  <table className="w-full text-sm">
                    <thead>
                      <tr className="border-b border-vmm-border text-xs text-vmm-text-muted uppercase tracking-wider">
                        <th className="text-left px-4 py-2">IP Address</th>
                        <th className="text-left px-4 py-2">MAC Address</th>
                        <th className="text-left px-4 py-2">Hostname</th>
                        <th className="text-left px-4 py-2">Lease Start</th>
                        <th className="text-left px-4 py-2">Expires</th>
                      </tr>
                    </thead>
                    <tbody>
                      {leases.filter(l => l.lease_end !== '9999-12-31 23:59:59').map(l => (
                        <tr key={l.id} className="border-b border-vmm-border last:border-b-0">
                          <td className="px-4 py-2 font-mono text-vmm-text">{l.ip_address}</td>
                          <td className="px-4 py-2 font-mono text-vmm-text-dim">{l.mac_address}</td>
                          <td className="px-4 py-2 text-vmm-text">{l.hostname || '—'}</td>
                          <td className="px-4 py-2 text-vmm-text-muted">{l.lease_start}</td>
                          <td className="px-4 py-2 text-vmm-text-muted">{l.lease_end || '—'}</td>
                        </tr>
                      ))}
                      {leases.filter(l => l.lease_end !== '9999-12-31 23:59:59').length === 0 && (
                        <tr><td colSpan={5} className="px-4 py-6 text-center text-vmm-text-muted">No active DHCP leases</td></tr>
                      )}
                    </tbody>
                  </table>
                </Card>
              </div>
            </>
          )}
        </div>
      )}

      {/* ── DNS ───────────────────────────────────────────────────── */}
      {tab === 'dns' && (
        <div className="space-y-4">
          <Card>
            <div className="p-4 space-y-3">
              <Toggle label="DNS Server" description="Resolve hostnames for VMs on this network"
                enabled={net.dns_enabled} onChange={v => updateField({ dns_enabled: v })} />
              {net.dns_enabled && (
                <div className="grid grid-cols-2 gap-3 mt-3">
                  <FormField label="Domain">
                    <TextInput type="text" value={net.dns_domain} placeholder="vm.local"
                      onBlur={e => updateField({ dns_domain: e.target.value })}
                      onChange={e => setNet({ ...net, dns_domain: e.target.value })} />
                  </FormField>
                  <FormField label="Upstream DNS">
                    <TextInput type="text" value={net.dns_upstream} placeholder="8.8.8.8,8.8.4.4"
                      onBlur={e => updateField({ dns_upstream: e.target.value })}
                      onChange={e => setNet({ ...net, dns_upstream: e.target.value })} />
                  </FormField>
                </div>
              )}
              {net.dns_enabled && (
                <Toggle label="Auto-register VM names" description="Automatically create DNS A records when VMs start"
                  enabled={net.auto_register_dns} onChange={v => updateField({ auto_register_dns: v })} />
              )}
            </div>
          </Card>

          {net.dns_enabled && (
            <div>
              <div className="flex items-center justify-between mb-2">
                <SectionLabel>{`DNS Records (${dnsRecords.length})`}</SectionLabel>
                <Button size="sm" icon={<Plus size={12} />} onClick={() => setShowAddDns(true)}>Add Record</Button>
              </div>
              <Card padding={false}>
                <table className="w-full text-sm">
                  <thead>
                    <tr className="border-b border-vmm-border text-xs text-vmm-text-muted uppercase tracking-wider">
                      <th className="text-left px-4 py-2">Type</th>
                      <th className="text-left px-4 py-2">Name</th>
                      <th className="text-left px-4 py-2">Value</th>
                      <th className="text-left px-4 py-2">TTL</th>
                      <th className="text-left px-4 py-2">Source</th>
                      <th className="text-right px-4 py-2"></th>
                    </tr>
                  </thead>
                  <tbody>
                    {dnsRecords.map(r => (
                      <tr key={r.id} className="border-b border-vmm-border last:border-b-0">
                        <td className="px-4 py-2 font-mono text-vmm-accent">{r.record_type}</td>
                        <td className="px-4 py-2 font-mono text-vmm-text">{r.name}</td>
                        <td className="px-4 py-2 font-mono text-vmm-text-dim">{r.value}</td>
                        <td className="px-4 py-2 text-vmm-text-muted">{r.ttl}s</td>
                        <td className="px-4 py-2">
                          {sourceBadge(r.auto_registered)}
                        </td>
                        <td className="px-4 py-2 text-right">
                          {!r.auto_registered && (
                            <button onClick={() => setConfirm({
                              title: 'Delete DNS Record',
                              message: `Delete the ${r.record_type} record "${r.name}"?`,
                              run: () => api.delete(`/api/networks/${id}/${r.id}/dns-record`),
                            })}
                              className="text-vmm-text-muted hover:text-vmm-danger"><Trash2 size={13} /></button>
                          )}
                        </td>
                      </tr>
                    ))}
                    {dnsRecords.length === 0 && (
                      <tr><td colSpan={5} className="px-4 py-6 text-center text-vmm-text-muted">No DNS records</td></tr>
                    )}
                  </tbody>
                </table>
              </Card>
            </div>
          )}
        </div>
      )}

      {/* ── PXE Boot ──────────────────────────────────────────────── */}
      {tab === 'pxe' && (
        <div className="space-y-4">
          <Card>
            <div className="p-4 space-y-3">
              <Toggle label="PXE Boot Server" description="Network boot — install OS without ISO media"
                enabled={net.pxe_enabled} onChange={v => updateField({ pxe_enabled: v })} />
              {net.pxe_enabled && (
                <div className="grid grid-cols-3 gap-3 mt-3">
                  <FormField label="Boot File">
                    <TextInput type="text" value={net.pxe_boot_file} placeholder="ipxe.efi"
                      onBlur={e => updateField({ pxe_boot_file: e.target.value })}
                      onChange={e => setNet({ ...net, pxe_boot_file: e.target.value })} />
                  </FormField>
                  <FormField label="TFTP Server IP">
                    <TextInput type="text" value={net.pxe_next_server} placeholder="Cluster IP"
                      onBlur={e => updateField({ pxe_next_server: e.target.value })}
                      onChange={e => setNet({ ...net, pxe_next_server: e.target.value })} />
                  </FormField>
                  <FormField label="TFTP Root">
                    <TextInput type="text" value={net.pxe_tftp_root} placeholder="/vmm/tftp"
                      onBlur={e => updateField({ pxe_tftp_root: e.target.value })}
                      onChange={e => setNet({ ...net, pxe_tftp_root: e.target.value })} />
                  </FormField>
                </div>
              )}
            </div>
          </Card>

          {net.pxe_enabled && (
            <div>
              <div className="flex items-center justify-between mb-3">
                <SectionLabel>Boot Menu Entries (ISOs)</SectionLabel>
                <Button size="sm" icon={<Plus size={12} />} onClick={() => setShowAddPxe(true)}>Add ISO Entry</Button>
              </div>

              {showAddPxe && (
                <Card>
                  <div className="p-4 space-y-3">
                    <div className="grid grid-cols-3 gap-3">
                      <TextInput type="text" value={pxeForm.name} onChange={e => setPxeForm({ ...pxeForm, name: e.target.value })}
                        placeholder="Menu label (e.g. Ubuntu 24.04)" />
                      <Select value={pxeForm.iso_path} onChange={e => setPxeForm({ ...pxeForm, iso_path: e.target.value })}
                        options={[
                          { value: '', label: 'Select ISO...' },
                          ...isos.map(iso => ({ value: iso.path, label: `${iso.name} (${formatBytes(iso.size_bytes)})` })),
                        ]} />
                      <TextInput type="text" value={pxeForm.boot_args} onChange={e => setPxeForm({ ...pxeForm, boot_args: e.target.value })}
                        placeholder="Boot args (optional)" />
                    </div>
                    <div className="flex gap-2 justify-end">
                      <Button type="button" size="sm" variant="ghost" onClick={() => setShowAddPxe(false)}>Cancel</Button>
                      <Button size="sm" onClick={async () => {
                        if (!pxeForm.name || !pxeForm.iso_path) { toast.error('Name and ISO are required'); return }
                        try {
                          await api.post(`/api/networks/${id}/pxe-entries`, pxeForm)
                          setShowAddPxe(false)
                          setPxeForm({ name: '', iso_path: '', boot_args: '' })
                          fetchData()
                        } catch (e) {
                          toast.error(errorMessage(e))
                        }
                      }}>Add Entry</Button>
                    </div>
                  </div>
                </Card>
              )}

              {pxeEntries.length > 0 ? (
                <Card padding={false}>
                  <table className="w-full text-sm">
                    <thead>
                      <tr className="border-b border-vmm-border text-xs text-vmm-text-muted uppercase tracking-wider">
                        <th className="text-left px-4 py-2">Menu Label</th>
                        <th className="text-left px-4 py-2">ISO</th>
                        <th className="text-left px-4 py-2">Boot Args</th>
                        <th className="text-right px-4 py-2"></th>
                      </tr>
                    </thead>
                    <tbody>
                      {pxeEntries.map(e => (
                        <tr key={e.id} className="border-b border-vmm-border last:border-b-0">
                          <td className="px-4 py-2 text-vmm-text font-medium">{e.name}</td>
                          <td className="px-4 py-2 text-vmm-text-dim font-mono text-xs">{e.iso_path}</td>
                          <td className="px-4 py-2 text-vmm-text-muted text-xs">{e.boot_args || '—'}</td>
                          <td className="px-4 py-2 text-right">
                            <button onClick={() => setConfirm({
                              title: 'Delete Boot Entry',
                              message: `Delete the PXE boot entry "${e.name}"?`,
                              run: () => api.delete(`/api/networks/${id}/${e.id}/pxe-entry`),
                            })}
                              className="text-vmm-text-muted hover:text-vmm-danger"><Trash2 size={13} /></button>
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </Card>
              ) : (
                <Card>
                  <div className="p-4 text-center text-vmm-text-muted text-sm py-8">
                    <Disc size={28} className="mx-auto mb-2 opacity-30" />
                    <p>No PXE boot entries yet.</p>
                    <p className="text-xs mt-1">Link ISOs from your datastores to offer them via network boot to VMs.</p>
                  </div>
                </Card>
              )}
            </div>
          )}
        </div>
      )}

      {/* Add Static Reservation dialog */}
      <Dialog open={showAddReservation} onClose={() => setShowAddReservation(false)} title="Add Static Reservation">
        <div className="space-y-4">
          <FormField label="MAC Address">
            <TextInput type="text" value={reservationForm.mac_address}
              onChange={e => setReservationForm({ ...reservationForm, mac_address: e.target.value })}
              placeholder="XX:XX:XX:XX:XX:XX" />
          </FormField>
          <FormField label="IP Address">
            <TextInput type="text" value={reservationForm.ip_address}
              onChange={e => setReservationForm({ ...reservationForm, ip_address: e.target.value })}
              placeholder="10.0.0.50" />
          </FormField>
          <FormField label="Hostname (optional)">
            <TextInput type="text" value={reservationForm.hostname}
              onChange={e => setReservationForm({ ...reservationForm, hostname: e.target.value })}
              placeholder="myserver" />
          </FormField>
          <div className="flex gap-2 justify-end pt-2">
            <Button variant="ghost" onClick={() => setShowAddReservation(false)}>Cancel</Button>
            <Button onClick={handleAddReservation} disabled={!reservationForm.mac_address || !reservationForm.ip_address}>Add Reservation</Button>
          </div>
        </div>
      </Dialog>

      {/* Add DNS Record dialog */}
      <Dialog open={showAddDns} onClose={() => setShowAddDns(false)} title="Add DNS Record">
        <div className="space-y-4">
          <FormField label="Record Type">
            <Select value={dnsForm.record_type}
              onChange={e => setDnsForm({ ...dnsForm, record_type: e.target.value })}
              options={[
                { value: 'A', label: 'A' },
                { value: 'AAAA', label: 'AAAA' },
                { value: 'CNAME', label: 'CNAME' },
                { value: 'PTR', label: 'PTR' },
              ]} />
          </FormField>
          <FormField label="Record Name">
            <TextInput type="text" value={dnsForm.name}
              onChange={e => setDnsForm({ ...dnsForm, name: e.target.value })}
              placeholder="myserver.vm.local" />
          </FormField>
          <FormField label="Value">
            <TextInput type="text" value={dnsForm.value}
              onChange={e => setDnsForm({ ...dnsForm, value: e.target.value })}
              placeholder="10.0.0.50" />
          </FormField>
          <div className="flex gap-2 justify-end pt-2">
            <Button variant="ghost" onClick={() => setShowAddDns(false)}>Cancel</Button>
            <Button onClick={handleAddDnsRecord} disabled={!dnsForm.name || !dnsForm.value}>Add Record</Button>
          </div>
        </div>
      </Dialog>

      <ConfirmDialog
        open={!!confirm}
        title={confirm?.title || ''}
        message={confirm?.message || ''}
        confirmLabel="Delete"
        danger
        onConfirm={runConfirmed}
        onCancel={() => setConfirm(null)}
      />
    </div>
  )
}
