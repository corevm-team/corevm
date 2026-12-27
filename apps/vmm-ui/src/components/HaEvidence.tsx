import { cvgCode, cvgHelp, unavailableCode } from '../api/haPlacement'
import { firmwareCode } from '../api/firmwareEvidence'
import { closeCode } from '../api/stopEvidence'
import { Link } from 'react-router-dom'
import { useClusterStore } from '../stores/clusterStore'
import type { VmDetail } from '../api/types'
import { datastoreForSlot, evidence, matchesVm, restartCode, type Gap } from '../api/haEvidence'

const reasons: Record<string, string> = {
  [restartCode]: 'A prior HA restart lacked confirmation at this check. Verify the current HA status before any action.',
  [cvgCode]: cvgHelp,
  [unavailableCode]: 'The selected destination is unavailable. Recheck maintenance, heartbeat, capacity and CoreSAN identity.',
  [firmwareCode]: 'Verify persistent firmware variables on the destination. A local UEFI variable store may be stale.',
  [closeCode]: 'Verify final CoreSAN FLUSH, CLOSE and source fencing for the entire migration.',
  quorum: 'CoreSAN quorum proof missing for this check. A host count cannot confirm a majority.',
  host_fence: 'Proof that the source host is isolated',
  atomic_activation: 'Proof that the destination can activate the VM only once',
  consistent_checkpoint: 'Consistent memory and disk checkpoint',
  disk_inventory: 'Complete disk inventory',
  exclusive_writer: 'Proof of exclusive disk write access',
  coresan_identity: 'Verified CoreSAN volume identity',
  remote_generation: 'Matching replica generation',
  receipt_verify: 'Verified receipt from the remote host',
}

function Location({ gap, vm }: { gap: Gap, vm?: VmDetail }) {
  const hosts = useClusterStore(state => state.hosts)
  const stores = useClusterStore(state => state.datastores)
  const host = vm?.cluster_id && hosts.find(h => h.cluster_id === vm.cluster_id && h.id === gap.host_id)
  const store = vm && gap.slot !== undefined && gap.code !== 'disk_inventory'
    ? datastoreForSlot(vm, gap.slot, stores) : undefined
  return <div className="text-xs text-vmm-text-dim">
    {gap.role === 'cluster' ? 'Cluster' : (gap.role === 'source' ? 'Source' : 'Destination') + ' · ' + (gap.host_id || 'Host unknown')}
    {gap.slot !== undefined && ' · Disk slot ' + gap.slot}
    {host && <> · <Link className="text-vmm-accent" to={'/cluster/hosts/' + encodeURIComponent(host.id)}>{host.hostname}</Link></>}
    {vm && gap.slot !== undefined && <div>{store
      ? <>Datastore by path · <Link className="text-vmm-accent" to={'/cluster/datastores?id=' + encodeURIComponent(store.id)}>{store.name}</Link></>
      : 'Datastore unknown'}</div>}
  </div>
}

export default function Evidence({ gaps, vm }: { gaps?: Gap[], vm?: VmDetail }) {
  if (!evidence(gaps)) return <p>Detailed evidence is unavailable from this controller.</p>
  if (vm && !matchesVm(gaps, vm)) return <p role="alert">Evidence does not match the current VM placement. Refresh HA.</p>
  if (!gaps.length) return <p>No evidence gaps reported. Recovery readiness is unconfirmed.</p>
  return <div className="space-y-1">
    <h3 className="font-semibold">Missing evidence</h3>
    <ul className="space-y-2 border-l-2 border-vmm-warning pl-3">
      {gaps.map((gap, i) => <li key={i}>
        <Location gap={gap} vm={vm} />
        {Object.hasOwn(reasons, gap.code) ? reasons[gap.code] : 'Unrecognized requirement · ' + gap.code}
      </li>)}
    </ul>
    {vm && gaps.some(g => g.slot !== undefined) && <p className="text-xs text-vmm-text-muted">Path matches use the VM inventory. Verify CoreSAN identity and exclusive write access for every disk slot separately.</p>}
  </div>
}
