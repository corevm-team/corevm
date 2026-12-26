import { firmwareCode } from './firmwareEvidence'
import { closeCode } from './stopEvidence'
import { volumeRoot, volumeUuid } from './coreSan'
import type { Datastore, VmDetail } from './types'

export interface Gap {
  code: string
  role: 'source' | 'target' | 'cluster'
  host_id?: string | null
  slot?: number
}

const scopes: Record<string, Gap['role']> = {
  [firmwareCode]: 'target', [closeCode]: 'source', quorum: 'cluster', host_fence: 'source', atomic_activation: 'target', consistent_checkpoint: 'source',
  disk_inventory: 'source', exclusive_writer: 'target', coresan_identity: 'source',
  remote_generation: 'target', receipt_verify: 'target',
}
const diskCodes = ['exclusive_writer', 'coresan_identity', 'remote_generation', 'receipt_verify']

export function evidence(list: unknown): list is Gap[] {
  return Array.isArray(list) && list.every(gap => {
    if (typeof gap?.code !== 'string' || !gap.code.trim() || !['source', 'target', 'cluster'].includes(gap.role)) return false
    if (gap.host_id != null && (gap.role === 'cluster' || typeof gap.host_id !== 'string' || !gap.host_id.trim())) return false
    if (gap.slot !== undefined && (!Number.isSafeInteger(gap.slot) || gap.slot < 0)) return false
    if (!Object.hasOwn(scopes, gap.code)) return true
    if (scopes[gap.code] !== gap.role) return false
    return gap.code === 'disk_inventory' || diskCodes.includes(gap.code) === (gap.slot !== undefined)
  })
}

export function matchesVm(gaps: Gap[], vm: Pick<VmDetail, 'host_id'>) {
  const sources = new Set(gaps.filter(g => g.code !== closeCode && g.role === 'source' && g.host_id).map(g => g.host_id))
  const targets = new Set(gaps.filter(g => g.role === 'target' && g.host_id).map(g => g.host_id))
  return sources.size <= 1 && targets.size <= 1 && (!sources.size || sources.has(vm.host_id)) && !targets.has(vm.host_id)
}

// A path match identifies an inventory entry, never a mounted or writable disk.
export function datastoreForSlot(vm: VmDetail, slot: number, stores: Datastore[]) {
  const images = vm.config.disk_images
  const path = Array.isArray(images) ? images[slot] : undefined
  const root = volumeRoot(path)
  if (!vm.cluster_id || !root) return
  const matches = stores.filter(store => store.cluster_id === vm.cluster_id && store.mount_path === root)
  const [store] = matches
  if (matches.length === 1 && store.store_type === 'coresan' && store.mount_source?.startsWith('coresan://') &&
    volumeUuid(store.mount_source.slice('coresan://'.length))) return store
}

export function selectionEvidence(raw?: string | null): Gap[] | undefined {
  if (!raw) return
  try {
    const { source_host, target_host, missing_evidence_at_selection: gaps } = JSON.parse(raw)
    if (![source_host, target_host].every(id => typeof id === 'string' && id.trim()) ||
      source_host === target_host || !evidence(gaps)) return
    if (gaps.some(gap => gap.role === 'cluster' ? gap.host_id != null :
      !(gap.code === firmwareCode && gap.host_id === null) && gap.host_id !== (gap.role === 'source' ? source_host : target_host))) return
    return gaps
  } catch {
    return
  }
}
