import { useEffect, useState } from 'react'
import { useNavigate } from 'react-router-dom'
import { Cable, Network, Server, Monitor, HardDrive, Database, RefreshCw, Settings, AlertTriangle } from 'lucide-react'
import api from '../api/client'
import Card from '../components/Card'
import Dialog from '../components/Dialog'
import Button from '../components/Button'
import Badge from '../components/Badge'
import PageHeader from '../components/PageHeader'
import Loading from '../components/Loading'
import TextInput from '../components/TextInput'
import Select from '../components/Select'
import FormField from '../components/FormField'
import { toast } from '../stores/toastStore'
import { errorMessage } from '../utils/errors'
import type { ViSwitch, ViSwitchUplink, ViSwitchPort, HostNicInfo } from '../api/types'

interface VirtualNetwork {
  id: number; name: string; subnet: string
  dhcp_enabled: boolean; dns_enabled: boolean; pxe_enabled: boolean
}

interface SanNodeInfo {
  host_id: string; hostname: string; san_node_id: string
  san_address: string; san_enabled: boolean; volumes: number
  status: string
}

interface ViSwitchFull extends ViSwitch {
  uplinks: ViSwitchUplink[]
  ports: ViSwitchPort[]
}

export default function NetworkTopology() {
  const navigate = useNavigate()
  const [hostNics, setHostNics] = useState<HostNicInfo[]>([])
  const [switches, setSwitches] = useState<ViSwitchFull[]>([])
  const [networks, setNetworks] = useState<VirtualNetwork[]>([])
  const [sanNodes, setSanNodes] = useState<SanNodeInfo[]>([])
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState(false)

  // IP config dialog
  const [ipDialog, setIpDialog] = useState<{ hostId: string; hostname: string; nic: string; currentIp: string | null } | null>(null)
  const [ipForm, setIpForm] = useState({ mode: 'dhcp', ip_address: '', prefix_len: 24, gateway: '' })

  const fetchAll = async () => {
    setLoading(true)
    setError(false)
    try {
      const [nicsRes, switchesRes, netsRes, hostsRes] = await Promise.all([
        api.get('/api/viswitches/host-nics'),
        api.get('/api/viswitches'),
        api.get('/api/networks'),
        api.get('/api/hosts'),
      ])
      setHostNics(nicsRes.data || [])
      setNetworks(netsRes.data || [])

      // Fetch full details for each viSwitch
      const rawSwitches = switchesRes.data || []
      const fullSwitches: ViSwitchFull[] = await Promise.all(
        rawSwitches.map(async (vs: ViSwitch) => {
          try {
            const { data } = await api.get(`/api/viswitches/${vs.id}`)
            return { ...data.viswitch, uplinks: data.uplinks || [], ports: data.ports || [] }
          } catch { return { ...vs, uplinks: [], ports: [] } }
        })
      )
      setSwitches(fullSwitches)

      // Extract SAN nodes from hosts
      const hosts = hostsRes.data || []
      const sans: SanNodeInfo[] = hosts.filter((h: any) => h.san_enabled).map((h: any) => ({
        host_id: h.id, hostname: h.hostname || h.display_name,
        san_node_id: h.san_node_id, san_address: h.san_address,
        san_enabled: h.san_enabled, volumes: h.san_volumes || 0,
        status: h.status,
      }))
      setSanNodes(sans)
    } catch (e) {
      setError(true)
      toast.error(errorMessage(e))
    }
    setLoading(false)
  }

  useEffect(() => { fetchAll() }, [])

  // Determine which NICs are assigned to viSwitches
  const assignedNics = new Set<string>()
  switches.forEach(vs => vs.uplinks.forEach(u => {
    if (u.uplink_type === 'physical') assignedNics.add(u.physical_nic)
  }))

  // Get connected network IDs
  const connectedNetIds = new Set<number>()
  switches.forEach(vs => vs.uplinks.forEach(u => {
    if (u.uplink_type === 'virtual' && u.network_id) connectedNetIds.add(u.network_id)
  }))

  if (loading) return <Loading label="Loading topology…" />

  return (
    <div className="space-y-5">
      <PageHeader
        title="Network Topology"
        subtitle="Visual overview of physical NICs, virtual switches, networks, VMs, and CoreSAN"
        actions={<Button variant="ghost" icon={<RefreshCw size={14} />} onClick={fetchAll}>Refresh</Button>}
      />

      {error && (
        <div className="flex items-center gap-2.5 bg-vmm-danger/10 border border-vmm-danger/20 rounded-lg px-4 py-3">
          <AlertTriangle size={16} className="text-vmm-danger flex-shrink-0" />
          <div className="text-sm text-vmm-text">Failed to load network topology. Try refreshing.</div>
        </div>
      )}

      {/* Topology visualization */}
      <Card>
        <div className="p-5">
          <div className="flex items-start gap-6 overflow-x-auto pb-4 min-h-[300px]">

            {/* Column 1: Physical NICs (per host) */}
            <div className="flex-shrink-0 min-w-[200px]">
              <div className="text-[10px] uppercase tracking-wider text-vmm-text-muted font-semibold mb-3">Physical NICs</div>
              {hostNics.map(host => (
                <div key={host.host_id} className="mb-4">
                  <div className="flex items-center gap-2 mb-2">
                    <Server size={12} className="text-vmm-text-muted" />
                    <span className="text-xs font-medium text-vmm-text">{host.hostname}</span>
                  </div>
                  <div className="space-y-1 ml-5">
                    {(host.nics ?? [])
                      .filter(n => !['lo'].includes(n.name) && !n.name.startsWith('vs') && !n.name.startsWith('vx') && !n.name.startsWith('bond-') && !n.name.startsWith('sdn'))
                      .map(nic => {
                        const isAssigned = assignedNics.has(nic.name)
                        // Find traffic types for this NIC
                        const trafficTypes: string[] = []
                        switches.forEach(vs => vs.uplinks.forEach(u => {
                          if (u.physical_nic === nic.name) {
                            u.traffic_types.split(',').forEach(t => {
                              if (!trafficTypes.includes(t.trim())) trafficTypes.push(t.trim())
                            })
                          }
                        }))
                        return (
                          <div key={nic.name}
                            className={`border rounded px-2.5 py-1.5 text-[11px] ${
                              isAssigned ? 'border-vmm-accent/40 bg-vmm-accent/5' : 'border-vmm-border opacity-50'
                            }`}>
                            <div className="flex items-center gap-2">
                              <HardDrive size={10} className={isAssigned ? 'text-vmm-accent' : 'text-vmm-text-muted'} />
                              <span className={isAssigned ? 'text-vmm-text font-medium' : 'text-vmm-text-muted'}>{nic.name}</span>
                              <span className="text-vmm-text-muted text-[9px]">
                                {nic.speed_mbps ? (nic.speed_mbps >= 1000 ? `${nic.speed_mbps / 1000}G` : `${nic.speed_mbps}M`) : ''}
                              </span>
                              {trafficTypes.map(tt => (
                                <Badge key={tt} tone={tt === 'vm' ? 'info' : 'warning'} size="sm" className="px-1 py-0 text-[8px]">{tt.toUpperCase()}</Badge>
                              ))}
                              <Button
                                variant="ghost"
                                className="ml-auto p-0 bg-transparent hover:bg-transparent text-vmm-text-muted hover:text-vmm-accent"
                                title="Configure IP"
                                icon={<Settings size={9} />}
                                onClick={(e) => {
                                  e.stopPropagation()
                                  setIpDialog({ hostId: host.host_id, hostname: host.hostname, nic: nic.name, currentIp: nic.ipv4 })
                                  setIpForm({ mode: nic.ipv4 ? 'static' : 'dhcp', ip_address: nic.ipv4?.split('/')[0] || '', prefix_len: 24, gateway: '' })
                                }}
                              />
                            </div>
                            {nic.ipv4 && (
                              <div className="mt-0.5 text-[9px] font-mono text-vmm-accent/80 ml-4">{nic.ipv4}</div>
                            )}
                          </div>
                        )
                      })}
                  </div>
                </div>
              ))}
              {hostNics.length === 0 && <div className="text-xs text-vmm-text-muted italic">No hosts online</div>}
            </div>

            {/* Connector lines */}
            <div className="flex flex-col justify-center flex-shrink-0 pt-8">
              <div className="w-10 border-t-2 border-dashed border-vmm-border" />
            </div>

            {/* Column 2: viSwitches */}
            <div className="flex-shrink-0 min-w-[180px]">
              <div className="text-[10px] uppercase tracking-wider text-vmm-text-muted font-semibold mb-3">viSwitches</div>
              <div className="space-y-3">
                {switches.map(vs => (
                  <div key={vs.id}
                    className="border-2 border-vmm-accent/50 rounded-lg px-4 py-3 cursor-pointer hover:border-vmm-accent transition-colors"
                    onClick={() => navigate(`/networks/viswitches/${vs.id}`)}>
                    <div className="flex items-center gap-2 mb-1">
                      <Cable size={14} className="text-vmm-accent" />
                      <span className="text-xs font-semibold text-vmm-text">{vs.name}</span>
                    </div>
                    <div className="text-[10px] text-vmm-text-muted">
                      {vs.uplink_policy === 'roundrobin' ? 'Round-Robin' : vs.uplink_policy === 'failover' ? 'Failover' : vs.uplink_policy}
                    </div>
                    {/* Port utilization mini-bar */}
                    <div className="mt-2 w-full bg-vmm-surface rounded-full h-1">
                      <div className="bg-vmm-accent h-1 rounded-full" style={{ width: `${Math.min((vs.ports.length / vs.max_ports) * 100, 100)}%` }} />
                    </div>
                    <div className="text-[9px] text-vmm-text-muted mt-0.5">{vs.ports.length}/{vs.max_ports} ports</div>
                  </div>
                ))}
                {switches.length === 0 && <div className="text-xs text-vmm-text-muted italic">No viSwitches</div>}
              </div>
            </div>

            {/* Connector lines */}
            <div className="flex flex-col justify-center flex-shrink-0 pt-8">
              <div className="w-10 border-t-2 border-dashed border-vmm-border" />
            </div>

            {/* Column 3: Virtual Networks */}
            <div className="flex-shrink-0 min-w-[180px]">
              <div className="text-[10px] uppercase tracking-wider text-vmm-text-muted font-semibold mb-3">Virtual Networks</div>
              <div className="space-y-2">
                {networks.map(net => (
                  <div key={net.id}
                    className={`border rounded px-3 py-2 cursor-pointer hover:border-vmm-accent/50 transition-colors ${
                      connectedNetIds.has(net.id) ? 'border-vmm-accent/30 bg-vmm-accent/5' : 'border-vmm-border'
                    }`}
                    onClick={() => navigate(`/cluster/networks/${net.id}`)}>
                    <div className="flex items-center gap-2">
                      <Network size={12} className="text-vmm-accent" />
                      <span className="text-xs font-medium text-vmm-text">{net.name}</span>
                    </div>
                    <div className="text-[10px] text-vmm-text-muted mt-0.5">{net.subnet}</div>
                    <div className="flex gap-1 mt-1">
                      {net.dhcp_enabled && <span className="w-1.5 h-1.5 rounded-full bg-vmm-success" title="DHCP" />}
                      {net.dns_enabled && <span className="w-1.5 h-1.5 rounded-full bg-vmm-accent" title="DNS" />}
                      {net.pxe_enabled && <span className="w-1.5 h-1.5 rounded-full bg-vmm-warning" title="PXE" />}
                    </div>
                  </div>
                ))}
                {networks.length === 0 && <div className="text-xs text-vmm-text-muted italic">No networks</div>}
              </div>
            </div>

            {/* Connector lines */}
            <div className="flex flex-col justify-center flex-shrink-0 pt-8">
              <div className="w-10 border-t-2 border-dashed border-vmm-border" />
            </div>

            {/* Column 4: VMs & CoreSAN */}
            <div className="flex-shrink-0 min-w-[180px]">
              {/* VMs */}
              <div className="text-[10px] uppercase tracking-wider text-vmm-text-muted font-semibold mb-3">VMs</div>
              <div className="space-y-1 mb-6">
                {switches.flatMap(vs => vs.ports).length > 0 ? (
                  switches.flatMap(vs => vs.ports).slice(0, 12).map(p => (
                    <div key={p.id}
                      className="border border-vmm-border rounded px-2.5 py-1.5 text-[11px] flex items-center gap-2 cursor-pointer hover:border-vmm-accent/50"
                      onClick={() => p.vm_id && navigate(`/vms/${p.vm_id}`)}>
                      <Monitor size={10} className="text-vmm-text-muted" />
                      <span className="text-vmm-text">{p.vm_name || `VM ${p.vm_id?.substring(0, 8)}`}</span>
                    </div>
                  ))
                ) : (
                  <div className="text-xs text-vmm-text-muted italic">No VMs connected</div>
                )}
                {switches.flatMap(vs => vs.ports).length > 12 && (
                  <div className="text-[10px] text-vmm-text-muted">+{switches.flatMap(vs => vs.ports).length - 12} more</div>
                )}
              </div>

              {/* CoreSAN Nodes */}
              {sanNodes.length > 0 && (
                <>
                  <div className="text-[10px] uppercase tracking-wider text-vmm-warning font-semibold mb-3 flex items-center gap-1">
                    <Database size={10} /> CoreSAN
                  </div>
                  <div className="space-y-2">
                    {sanNodes.map(san => (
                      <div key={san.host_id}
                        className="border border-vmm-warning/30 rounded px-2.5 py-2 bg-vmm-warning/5 cursor-pointer hover:border-vmm-warning/50"
                        onClick={() => navigate('/storage/coresan')}>
                        <div className="flex items-center gap-2">
                          <Database size={10} className="text-vmm-warning" />
                          <span className="text-xs font-medium text-vmm-text">{san.hostname}</span>
                          <span className={`w-1.5 h-1.5 rounded-full ${san.status === 'online' ? 'bg-vmm-success' : 'bg-vmm-danger'}`} />
                        </div>
                        <div className="text-[10px] text-vmm-text-muted mt-0.5">{san.volumes} volumes</div>
                      </div>
                    ))}
                  </div>
                  {/* Peer connections */}
                  {sanNodes.length > 1 && (
                    <div className="mt-2 text-[9px] text-vmm-warning/60 italic">
                      {sanNodes.length} nodes — peer mesh active
                    </div>
                  )}
                </>
              )}
            </div>
          </div>
        </div>
      </Card>

      {/* Legend */}
      <div className="flex items-center gap-6 text-[10px] text-vmm-text-muted">
        <div className="flex items-center gap-1.5">
          <span className="w-3 h-2 rounded bg-vmm-accent/20 border border-vmm-accent/30" />
          VM Traffic
        </div>
        <div className="flex items-center gap-1.5">
          <span className="w-3 h-2 rounded bg-vmm-warning/20 border border-vmm-warning/30" />
          CoreSAN Storage
        </div>
        <div className="flex items-center gap-1.5">
          <span className="w-1.5 h-1.5 rounded-full bg-vmm-success" />
          DHCP
        </div>
        <div className="flex items-center gap-1.5">
          <span className="w-1.5 h-1.5 rounded-full bg-vmm-accent" />
          DNS
        </div>
        <div className="flex items-center gap-1.5">
          <span className="w-1.5 h-1.5 rounded-full bg-vmm-warning" />
          PXE
        </div>
      </div>

      {/* IP Configuration Dialog */}
      <Dialog open={!!ipDialog} onClose={() => setIpDialog(null)}
        title={`Configure IP — ${ipDialog?.nic} on ${ipDialog?.hostname}`}>
        <div className="space-y-4">
          {ipDialog?.currentIp && (
            <div className="text-xs text-vmm-text-muted">
              Current IP: <span className="font-mono text-vmm-text">{ipDialog.currentIp}</span>
            </div>
          )}

          <FormField label="Mode">
            <Select
              value={ipForm.mode}
              onChange={e => setIpForm({ ...ipForm, mode: e.target.value })}
              options={[
                { value: 'dhcp', label: 'DHCP (automatic)' },
                { value: 'static', label: 'Static IP' },
              ]}
            />
          </FormField>

          {ipForm.mode === 'static' && (
            <>
              <div className="grid grid-cols-2 gap-3">
                <FormField label="IP Address">
                  <TextInput
                    type="text"
                    value={ipForm.ip_address}
                    onChange={e => setIpForm({ ...ipForm, ip_address: e.target.value })}
                    placeholder="10.0.0.5"
                  />
                </FormField>
                <FormField label="Prefix Length">
                  <Select
                    value={String(ipForm.prefix_len)}
                    onChange={e => setIpForm({ ...ipForm, prefix_len: parseInt(e.target.value) })}
                    options={[
                      { value: '8', label: '/8 (255.0.0.0)' },
                      { value: '16', label: '/16 (255.255.0.0)' },
                      { value: '24', label: '/24 (255.255.255.0)' },
                      { value: '25', label: '/25 (255.255.255.128)' },
                      { value: '28', label: '/28 (255.255.255.240)' },
                    ]}
                  />
                </FormField>
              </div>
              <FormField label="Gateway (optional)">
                <TextInput
                  type="text"
                  value={ipForm.gateway}
                  onChange={e => setIpForm({ ...ipForm, gateway: e.target.value })}
                  placeholder="10.0.0.1"
                />
              </FormField>
            </>
          )}

          <div className="flex gap-2 justify-end pt-2">
            <Button variant="ghost" onClick={() => setIpDialog(null)}>Cancel</Button>
            <Button variant="primary" onClick={async () => {
              if (!ipDialog) return
              try {
                await api.post('/api/viswitches/configure-ip', {
                  host_id: ipDialog.hostId,
                  interface: ipDialog.nic,
                  mode: ipForm.mode,
                  ip_address: ipForm.mode === 'static' ? ipForm.ip_address : undefined,
                  prefix_len: ipForm.mode === 'static' ? ipForm.prefix_len : undefined,
                  gateway: ipForm.mode === 'static' && ipForm.gateway ? ipForm.gateway : undefined,
                })
                setIpDialog(null)
                fetchAll()
              } catch (e) {
                toast.error(errorMessage(e))
              }
            }}>
              Apply
            </Button>
          </div>
        </div>
      </Dialog>
    </div>
  )
}
