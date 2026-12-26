export const closeCode = 'verify_coresan_flush_and_close'

// The migration source can differ from today's VM placement. Never infer it from that placement.
export function closeHold(...lists: unknown[]) {
  const gaps = lists.flatMap(list => Array.isArray(list) ? list.filter(g => g?.code === closeCode) : [])
  if (!gaps.length) return
  const id = gaps[0].host_id
  const unique = typeof id === 'string' && id.trim() === id && !!id &&
    gaps.every(g => g.role === 'source' && g.host_id === id && g.slot === undefined)
  return { source: unique ? id as string : null }
}

export interface StopCheckpoint {
  checkpoint_id: string
  stop_seq: number
  target_prepared: boolean
  source_closed: boolean
  target_verified: boolean
}

// Only a validated v1 journal can anchor these acknowledgements. The final ACK
// and stop_accepted are recorded together by the controller.
export function readCheckpoint(value: unknown, entries?: { seq: number, step: string }[]) {
  if (value == null) return undefined
  const cp = value as StopCheckpoint
  const stop = entries?.find(entry => entry.step === 'stop_intent')
  if (!stop || cp.stop_seq !== stop.seq || typeof cp.checkpoint_id !== 'string' || !cp.checkpoint_id.trim() ||
    ![cp.target_prepared, cp.source_closed, cp.target_verified].every(flag => typeof flag === 'boolean') ||
    (cp.source_closed && !cp.target_prepared) || (cp.target_verified && !cp.source_closed) ||
    cp.target_verified !== entries?.some(entry => entry.step === 'stop_accepted')) return null
  return cp
}

export interface HaHolds {
  close: boolean
  review: boolean
}

// Missing fields preserve prior warnings. Only a fresh HA policy read can
// explicitly clear them, independently of migration and task progress.
export function updateHolds(previous: HaHolds | undefined, changes: Partial<HaHolds>): HaHolds {
  return {
    close: changes.close ?? previous?.close ?? false,
    review: changes.review ?? previous?.review ?? false,
  }
}

export const historyCode = 'inspect_coresan_close_history'

export function drsCloseConflict(vm: string, status: number | undefined, data: unknown) {
  const body = data as { vm_id?: unknown, code?: unknown } | null
  return status === 409 && !!vm && vm.trim() === vm && body?.vm_id === vm && body.code === historyCode
}

// An older journal can block an otherwise completed migration. The controller
// cannot attribute this history to either host of the latest migration.
export function closeHistory(recovery?: {
  close_blocker?: string | null, cluster_start_blocked: boolean, next_checks: unknown
}) {
  const checks = Array.isArray(recovery?.next_checks)
    ? recovery.next_checks.filter(check => check?.code === historyCode) : []
  if (recovery?.close_blocker == null && !checks.length) return false
  if (typeof recovery?.close_blocker !== 'string' || !recovery.close_blocker.trim() ||
    recovery.cluster_start_blocked !== true || checks.length !== 1 || checks[0].host_id !== null ||
    checks[0].slot !== undefined || checks[0].role !== undefined) return null
  return true
}
