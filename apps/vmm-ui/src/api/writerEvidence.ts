export const pendingWriter = 'verify_coresan_writer_handoff'
export const missingWriter = 'missing_writer_handoff_status'
export const writerWarning = 'CoreSAN writer handoff unverified. Keep both copies stopped. Review migration diagnosis before any further operation.'

export const changedSource = 'source_start_generation_changed'
export const missingSource = 'missing_source_start_generation'
export const invalidSource = 'invalid_source_start_generation'
const sourceChecks = [changedSource, missingSource, invalidSource, 'missing_source_fence_slots', 'verify_source_fence_slots']
export const changedGeneration = 'target_start_generation_changed'
export const missingGeneration = 'missing_target_start_generation'
const targetChecks = [changedGeneration, missingGeneration, 'verify_target_definition', 'verify_target_runtime', 'missing_target_install_slots', 'verify_target_install_slots', 'verify_target_checkpoint_binding']

export function writerScope(code: string, host: string | null, slot: unknown, source: string, target: string) {
  if (code === 'compare_checkpoint_slot_order') return host === null && slot === undefined
  if (sourceChecks.includes(code)) return host === source && slot === undefined
  if (targetChecks.includes(code)) return host === target && slot === undefined
  if (code === pendingWriter || code === missingWriter) return (host === source || host === target) && slot === undefined
  return true
}

export function writerState(pending: unknown, local: string | undefined, codes: string[]) {
  const reported = codes.includes(pendingWriter)
  const missing = codes.includes(missingWriter)
  if ((pending != null && typeof pending !== 'boolean') || (reported && (pending === false || missing)) ||
    (missing && pending != null) || (local === 'blocked' && pending === false) ||
    (local === 'possible' && (pending === true || reported))) return 'inconsistent'
  if (pending === true || reported) return 'pending'
  if (missing || local === 'blocked') return 'unknown'
  if (pending === false) return 'clear'
  return 'unreported'
}

// An absent process says nothing about either installation or dispatch.
// The controller owns this verdict. Local observations can only contradict it.
export function targetStartStatus(value: unknown, blocked: boolean, defined?: boolean, pending?: boolean, generationIssue = false) {
  if (value == null) return 'unknown'
  if (blocked && value === 'definition_missing' && defined === false) return value
  if (blocked && value === 'unconfirmed' && generationIssue && defined !== false) return 'generation_unconfirmed'
  if (blocked && value === 'unconfirmed' && defined === true && pending === true) return value
  return 'inconsistent'
}
