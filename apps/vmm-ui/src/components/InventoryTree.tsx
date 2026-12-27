import { useCallback } from 'react'
import useInventoryRefresh from '../hooks/useInventoryRefresh'
import { useClusterStore } from '../stores/clusterStore'
import { useVmStore } from '../stores/vmStore'
import { useUiStore } from '../stores/uiStore'
import TreeNode from './TreeNode'
import { Monitor, HardDrive, Network, Server, Workflow, Boxes, Database, Disc } from 'lucide-react'
import type { Host, VmSummary } from '../api/types'

function hostStatus(h: Host): 'green' | 'yellow' | 'red' | 'gray' {
  if (h.maintenance_mode) return 'yellow'
  if (h.status === 'online') return 'green'
  if (h.status === 'maintenance') return 'yellow'
  if (h.status === 'offline' || h.status === 'error') return 'red'
  return 'gray'
}

function vmStatus(v: VmSummary): 'green' | 'yellow' | 'red' | 'gray' {
  if (v.state === 'running') return 'green'
  if (v.state === 'paused' || v.state === 'starting' || v.state === 'stopping') return 'yellow'
  return 'gray'
}

interface InventoryTreeProps {
  onNavigate?: () => void
}

export default function InventoryTree({ onNavigate }: InventoryTreeProps) {
  const { clusterTreeOpen, setClusterTreeOpen } = useUiStore()
  const { hosts, clusters, datastores, backendMode, clusterName, fetchHosts, fetchClusters, fetchDatastores } = useClusterStore()
  const { vms, fetchVms } = useVmStore()
  const isCluster = backendMode === 'cluster'

  const load = useCallback(async () => {
    const requests = [fetchVms()]
    if (isCluster) requests.push(fetchHosts(), fetchClusters(), fetchDatastores())
    await Promise.all(requests)
  }, [isCluster, fetchVms, fetchHosts, fetchClusters, fetchDatastores])
  const state = useInventoryRefresh(load, 30000)
  const notice = state === 'error'
    ? <p role="status" className="text-xs px-2 text-vmm-warning">Inventory incomplete. Retrying…</p>
    : state === 'loading' ? <p role="status" className="text-xs px-2 text-vmm-text-muted">Loading inventory…</p> : null

  const hostIds = new Set(hosts.map(host => host.id))
  const clusterIds = new Set(clusters.map(cluster => cluster.id))

  const names = new Set<string>()
  const duplicates = new Set<string>()
  for (const vm of vms) {
    if (names.has(vm.name)) duplicates.add(vm.name)
    names.add(vm.name)
  }
  const vmLabel = (vm: VmSummary) => duplicates.has(vm.name) ? `${vm.name} · ${vm.id}` : vm.name

  // Group VMs by host
  const vmsByHost = new Map<string, VmSummary[]>()
  const unassignedVms: VmSummary[] = []
  for (const vm of vms) {
    const hostId = vm.host_id
    if (hostId && hostIds.has(hostId)) {
      if (!vmsByHost.has(hostId)) vmsByHost.set(hostId, [])
      vmsByHost.get(hostId)!.push(vm)
    } else {
      unassignedVms.push(vm)
    }
  }

  // Group hosts by cluster
  const hostsByCluster = new Map<string, Host[]>()
  const unassignedHosts: Host[] = []
  for (const host of hosts) {
    if (host.cluster_id && clusterIds.has(host.cluster_id)) {
      if (!hostsByCluster.has(host.cluster_id)) hostsByCluster.set(host.cluster_id, [])
      hostsByCluster.get(host.cluster_id)!.push(host)
    } else {
      unassignedHosts.push(host)
    }
  }

  const sanHosts = hosts.filter(h => h.san_enabled)

  // ── Standalone mode ──
  if (!isCluster) {
    return (
      <div className="py-1 space-y-px">
      {notice}
        <TreeNode icon={Server} label="Local Server" defaultExpanded onNavigate={onNavigate} depth={0}>
          <TreeNode icon={Monitor} label="Virtual Machines" to="/machines/list" defaultExpanded onNavigate={onNavigate} depth={1} count={vms.length}>
            {vms.map(vm => (
              <TreeNode
                key={vm.id}
                icon={Monitor}
                label={vmLabel(vm)}
                to={`/vms/${vm.id}`}
                statusDot={vmStatus(vm)}
                onNavigate={onNavigate}
                depth={2}
              />
            ))}
          </TreeNode>
          <TreeNode icon={HardDrive} label="Storage" to="/storage/overview" onNavigate={onNavigate} depth={1} />
          <TreeNode icon={Network} label="Networks" to="/networks/overview" onNavigate={onNavigate} depth={1} />
        </TreeNode>
      </div>
    )
  }

  // ── Cluster mode ──
  return (
    <div className="py-1 space-y-px">
      {notice}
      <TreeNode icon={Workflow} label={clusterName || 'CoreVM Cluster'} defaultExpanded={clusterTreeOpen} onExpand={setClusterTreeOpen} onNavigate={onNavigate} depth={0}>

        {/* Clusters → Hosts → VMs */}
        {clusters.map(cluster => {
          const clusterHosts = hostsByCluster.get(cluster.id) || []
          return (
            <TreeNode
              key={cluster.id}
              icon={Boxes}
              label={clusters.some(c => c.id !== cluster.id && c.name === cluster.name) ? cluster.name + ' · ' + cluster.id : cluster.name}
              to={`/cluster/detail/${cluster.id}`}
              defaultExpanded
              onNavigate={onNavigate}
              depth={1}
              count={clusterHosts.length}
            >
              {clusterHosts.map(host => {
                const hostVms = vmsByHost.get(host.id) || []
                return (
                  <TreeNode
                    key={host.id}
                    icon={Server}
                    label={host.hostname}
                    to={`/cluster/hosts/${host.id}`}
                    statusDot={hostStatus(host)}
                    defaultExpanded
                    onNavigate={onNavigate}
                    depth={2}
                    count={hostVms.length}
                  >
                    {hostVms.map(vm => (
                      <TreeNode
                        key={vm.id}
                        icon={Monitor}
                        label={vmLabel(vm)}
                        to={`/vms/${vm.id}`}
                        statusDot={vmStatus(vm)}
                        onNavigate={onNavigate}
                        depth={3}
                      />
                    ))}
                  </TreeNode>
                )
              })}
            </TreeNode>
          )
        })}

        {/* Unassigned hosts */}
        {unassignedHosts.length > 0 && (
          <TreeNode icon={Server} label="Unassigned Hosts" onNavigate={onNavigate} depth={1} count={unassignedHosts.length}>
            {unassignedHosts.map(host => (
              <TreeNode
                key={host.id}
                icon={Server}
                label={host.hostname}
                to={`/cluster/hosts/${host.id}`}
                statusDot={hostStatus(host)}
                onNavigate={onNavigate}
                depth={2}
              >
                {(vmsByHost.get(host.id) || []).map(vm => (
                  <TreeNode
                    key={vm.id}
                    icon={Monitor}
                    label={vmLabel(vm)}
                    to={`/vms/${vm.id}`}
                    statusDot={vmStatus(vm)}
                    onNavigate={onNavigate}
                    depth={3}
                  />
                ))}
              </TreeNode>
            ))}
          </TreeNode>
        )}

        {/* Unassigned VMs */}
        {unassignedVms.length > 0 && (
          <TreeNode icon={Monitor} label="Unassigned VMs" onNavigate={onNavigate} depth={1} count={unassignedVms.length}>
            {unassignedVms.map(vm => (
              <TreeNode
                key={vm.id}
                icon={Monitor}
                label={vmLabel(vm)}
                to={`/vms/${vm.id}`}
                statusDot={vmStatus(vm)}
                onNavigate={onNavigate}
                depth={2}
              />
            ))}
          </TreeNode>
        )}

        {/* Datastores */}
        <TreeNode icon={HardDrive} label="Datastores" to="/cluster/datastores" onNavigate={onNavigate} depth={1} count={datastores.length}>
          {datastores.map(ds => (
            <TreeNode
              key={ds.id}
              icon={Database}
              label={ds.name}
              to={`/cluster/datastores?id=${encodeURIComponent(ds.id)}`}
              statusDot={ds.status === 'mounted' || ds.status === 'online' ? 'green' : ds.status === 'error' ? 'red' : 'yellow'}
              onNavigate={onNavigate}
              depth={2}
            />
          ))}
        </TreeNode>

        {/* CoreSAN */}
        {sanHosts.length > 0 && (
          <TreeNode icon={Boxes} label="CoreSAN" to="/storage/coresan" defaultExpanded onNavigate={onNavigate} depth={1} count={sanHosts.length}>
            {sanHosts.map(host => (
              <TreeNode
                key={host.id}
                icon={Server}
                label={host.hostname}
                to={host.cluster_id ? '/storage/coresan?' + new URLSearchParams({ cluster_id: host.cluster_id }) : '/storage/coresan'}
                statusDot={hostStatus(host)}
                onNavigate={onNavigate}
                depth={2}
              >
                {host.san_volumes > 0 && (
                  <TreeNode
                    icon={Disc}
                    label={`${host.san_volumes} Volume${host.san_volumes !== 1 ? 's' : ''}`}
                    to={host.cluster_id ? '/storage/coresan?' + new URLSearchParams({ cluster_id: host.cluster_id }) : '/storage/coresan'}
                    onNavigate={onNavigate}
                    depth={3}
                  />
                )}
              </TreeNode>
            ))}
          </TreeNode>
        )}

        {/* Networks */}
        <TreeNode icon={Network} label="Networks" to="/networks/overview" onNavigate={onNavigate} depth={1} />
      </TreeNode>
    </div>
  )
}
