import { cvgCode, unavailableCode } from './haPlacement'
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

// Older controllers report the activation reason in top-level blockers only.
export const restartBlocker = 'Restart reservation unresolved. Verify the activation and storage ownership before retrying.'

function blockerPhase(reason: unknown) {
  if (reason === 'RAM recovery stopped before resume. Verify writer ownership.') return 'before_resume'
  if (reason === 'RAM resume may have reached the target. Check the target before retrying.') return 'activation_sent'
}

export function activationReason(reason: unknown) {
  return reason === 'HA activation uncertain. Verify both hosts and storage ownership before retrying.' ||
    reason === 'HA writer transition or activation uncertain. Verify both hosts and storage ownership before retrying.' ||
    blockerPhase(reason) !== undefined
}

// A lone phase or blocker requires review, but cannot establish a journal phase.
export function activationPending(report?: MirrorReport | null) {
  return report?.activation_review === true ||
    report?.ram_review_phase === 'before_resume' || report?.ram_review_phase === 'activation_sent' ||
    (Array.isArray(report?.blockers) && report.blockers.some(activationReason))
}

export function ramReviewPhase(vm: string, report: (MirrorReport & { vm_id: string }) | null) {
  if (!vm || report?.vm_id !== vm || report.activation_review !== true ||
      (report.recovery_needs_review !== undefined && report.recovery_needs_review !== true)) return
  const phase = report.ram_review_phase
  if (phase !== 'before_resume' && phase !== 'activation_sent') return
  if (report.blockers !== undefined && (!Array.isArray(report.blockers) || report.blockers.some(reason => {
    const hint = blockerPhase(reason)
    return typeof reason !== 'string' || (hint !== undefined && hint !== phase)
  }))) return
  return phase
}

export function validActivation(report: MirrorReport) {
  return report.activation_review === undefined || typeof report.activation_review === 'boolean'
}

export const restartCode = 'unresolved_restart_reservation'

export function restartPending(...lists: unknown[]) {
  return lists.some(list => Array.isArray(list) && list.some(gap =>
    gap?.code === restartCode && gap.role === 'cluster' && gap.host_id == null && gap.slot === undefined))
}

const scopes: Record<string, Gap['role']> = {
  [restartCode]: 'cluster', [cvgCode]: 'source', [unavailableCode]: 'target',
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
    if (gap.code === unavailableCode && gap.host_id !== null) return false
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

export function taskSelection(raw?: string | null): { target: string, gaps: Gap[] } | undefined {
  if (!raw) return
  try {
    if (['source_host', 'target_host', 'missing_evidence_at_selection'].some(key =>
      raw.split('"' + key + '"').length !== 2)) return
    const { source_host, target_host, missing_evidence_at_selection: gaps } = JSON.parse(raw)
    if (![source_host, target_host].every(id => typeof id === 'string' && id && id.trim() === id) ||
      source_host === target_host || !evidence(gaps)) return
    if (gaps.some(gap => gap.role === 'cluster' ? gap.host_id != null :
      !(gap.code === firmwareCode && gap.host_id === null) && gap.host_id !== (gap.role === 'source' ? source_host : target_host))) return
    return { target: target_host, gaps }
  } catch {
    return
  }
}

export interface MirrorReport {
  activation_review?: boolean
  recovery_needs_review?: boolean
  ram_review_phase?: unknown
  blockers?: string[]
  mode?: string | null
  missing_evidence?: Gap[]
  ram_mirror?: { available?: boolean, blockers?: string[], missing_evidence?: Gap[] }
}

// This describes controller prerequisites only. There is no live replication
// or generation signal in GET /ha, including when available is true.
export function mirrorSummary(report: MirrorReport) {
  const ram = report.ram_mirror
  const lists = [report.missing_evidence, ram?.missing_evidence]
  const quorumMissing = lists.some(list => Array.isArray(list) && list.some(g =>
    g?.code === 'quorum' && g.role === 'cluster' && g.host_id == null && g.slot === undefined))
  const policy = report.mode === 'off' ? 'Disabled' : report.mode === 'restart' ? 'Restart only'
    : report.mode === 'ram_mirror' ? 'Configured' : 'Unknown'
  const availability = ram?.available === false ? 'Unavailable'
    : ram?.available !== true || !evidence(ram.missing_evidence) || !Array.isArray(ram.blockers) ? 'Unknown'
      : activationPending(report) || quorumMissing || ram.missing_evidence.length || ram.blockers.length ||
        (report.mode === 'ram_mirror' && (!evidence(report.missing_evidence) || report.missing_evidence.length))
        ? 'Conflicting reports' : 'Available according to controller'
  return { policy, availability, quorumMissing }
}

// A DRS proposal can outlive a recovery operation. Only the matching VM's
// live policy can describe these holds. Other HA prerequisites are advisory
// for cold migration and must not be inferred from translated blocker text.
export function drsStatus(vmId: string, data: unknown) {
  const unknown = { complete: false, review: false, close: false }
  if (!vmId || vmId.trim() !== vmId || !data || typeof data !== 'object') return unknown
  const p = data as MirrorReport & { vm_id?: unknown, recovery_needs_review?: unknown }
  if (p.vm_id !== vmId) return unknown
  const current = p.missing_evidence
  const ram = p.ram_mirror?.missing_evidence
  return {
    complete: typeof p.recovery_needs_review === 'boolean' && validActivation(p) && evidence(current) && evidence(ram),
    review: p.recovery_needs_review === true || activationPending(p) || restartPending(current, ram),
    close: [current, ram].some(list => Array.isArray(list) && list.some(g => g?.code === closeCode)),
  }
}

// A clean policy read can retire the CLOSE warning only. Other holds remain independent.
export function verifiedCloseClear(vm: string, data: unknown) {
  const check = drsStatus(vm, data)
  return check.complete && !check.review && !check.close &&
    !!data && typeof data === 'object' && !('error' in data)
}
