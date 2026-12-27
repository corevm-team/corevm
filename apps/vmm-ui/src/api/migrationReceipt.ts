export function migrationIdentityMismatch(response: unknown, vm: string, target: string) {
  if (!response || typeof response !== 'object' || Array.isArray(response)) return false
  return ('vm_id' in response && response.vm_id !== vm) ||
    ('target_host_id' in response && response.target_host_id !== target)
}

export function migrationConflictMismatch(response: { status: number, data: unknown } | undefined, vm: string, target: string) {
  return response?.status === 409 && migrationIdentityMismatch(response.data, vm, target)
}

// A receipt identifies the reserved task. It does not confirm the handover.
export function migrationTaskId(
  response: unknown, mode: 'manual' | 'drs', vmId: string, targetHostId: string,
): string | undefined {
  if (!response || typeof response !== 'object' || Array.isArray(response)) return
  const data = response as Record<string, unknown>
  if (Object.hasOwn(data, 'error') || !Object.hasOwn(data, 'task_id')) return
  const task = data.task_id
  // Task links must work as one URL path segment. Keep legacy non-UUID IDs.
  if (typeof task !== 'string' || !/^[A-Za-z0-9._~-]+$/.test(task) || task === '.' || task === '..') return
  if (Object.hasOwn(data, 'vm_id') && data.vm_id !== vmId) return
  if (Object.hasOwn(data, 'target_host_id') && data.target_host_id !== targetHostId) return

  // Only older manual responses can omit the success markers.
  const markers = { ok: true, action: 'migration_started', migration_type: 'cold' }
  for (const [key, expected] of Object.entries(markers)) {
    if (!Object.hasOwn(data, key)) {
      if (mode === 'drs') return
    } else if (data[key] !== expected) return
  }
  return task
}

// A conflict status alone does not prove that the controller refused the POST.
export function migrationRejection(
  status: number | undefined, response: unknown, vmId: string, targetHostId: string,
): string | undefined {
  if (!status || ![400, 403, 409, 422].includes(status) ||
      !response || typeof response !== 'object' || Array.isArray(response)) return
  const data = response as Record<string, unknown>
  if (typeof data.error !== 'string' || !data.error.trim() ||
      'task_id' in data || 'action' in data ||
      ('ok' in data && data.ok !== false) || ('success' in data && data.success !== false) ||
      ('migration_type' in data && data.migration_type !== 'cold') ||
      migrationIdentityMismatch(data, vmId, targetHostId)) return
  return data.error.trim()
}

const proofCode = 'coresan_slot_proof_required'
const proofError = 'CoreSAN UDS proof and verified target receipt are required for every slot'

export function migrationRefusal(status: number | undefined, response: unknown, vm: string, target: string) {
  const rejection = migrationRejection(status, response, vm, target)
  if (!rejection) return
  const body = response as Record<string, unknown>
  const coded = body.code === proofCode
  const legacy = !('code' in body) && body.error === proofError
  if (status !== 409 || (!coded && !legacy)) return { rejection, missingProof: false }
  // Old controllers omitted both IDs. A partial pair cannot identify this refusal.
  if (coded || 'vm_id' in body || 'target_host_id' in body) {
    if (!vm.trim() || !target.trim() || body.vm_id !== vm || body.target_host_id !== target) return
  }
  return { rejection, missingProof: true }
}

export function emptyMigrationHistory(status: number | undefined, data: unknown) {
  return status === 404 && !!data && typeof data === 'object' && 'error' in data &&
    data.error === 'No cold migration for VM' && Object.keys(data).length === 1
}

export function migrationRisk(status: number | undefined, data: unknown, vm: string, source: string): string | undefined {
  const unknown = 'Cannot verify the previous migration. Check controller access and refresh the diagnosis.'
  if (status === 409) return 'Migration records changed or are ambiguous. Refresh the diagnosis.'
  if (!data || typeof data !== 'object' || Array.isArray(data)) return unknown
  const record = data as Record<string, unknown>
  if (emptyMigrationHistory(status, data)) return
  if (status !== 200 || record.vm_id !== vm || record.migration_type !== 'cold' || 'error' in record) return unknown
  if (record.vm_operation_active === true) return 'A controller operation is still active for this VM.'
  if (record.migration_blocked === true || ['pending', 'in_progress', 'needs_review'].some(s => s === record.status))
    return 'An earlier migration or CoreSAN CLOSE still needs review.'
  if (record.vm_operation_active !== false || record.migration_blocked !== false ||
      (record.status !== 'completed' && record.status !== 'failed') || record.owner_host_id !== source) return unknown
  function observedHost(side: unknown) {
    const host = side as { host_id?: string, error?: unknown, observation?: { vm?: string, node?: string, writer_handoff_pending?: boolean } }
    if (typeof host?.host_id !== 'string' || !host.host_id.trim() || host.error !== null ||
        host.observation?.vm !== vm || host.observation.node !== host.host_id) return
    return { id: host.host_id, pending: host.observation.writer_handoff_pending }
  }
  const previous = observedHost(record.source)
  const destination = observedHost(record.target)
  if (!previous || !destination || previous.id === destination.id ||
      (record.status === 'completed' ? destination.id !== source : previous.id !== source)) return unknown
  if (previous.pending === true || destination.pending === true)
    return 'CoreSAN writer handoff is pending. Check write ownership on both hosts in the migration diagnosis.'
  if (previous.pending !== false || destination.pending !== false) {
    const where = previous.pending === false ? 'the destination' : destination.pending === false ? 'the source' : 'both hosts'
    return `CoreSAN writer evidence is missing or invalid on ${where}. Check the agent versions and refresh the migration diagnosis. Both hosts must report writer_handoff_pending = false.`
  }
  const recovery = record.recovery as Record<string, unknown> | null
  if (!recovery || !Array.isArray(recovery.next_checks)) return unknown
  if (recovery.cluster_start_blocked !== false || recovery.ha_blocked !== false || recovery.target_start != null ||
      recovery.close_blocker != null || recovery.storage_blocker != null || recovery.firmware_blocker != null ||
      // The controller lists UDS binding checks for every CoreSAN slot, even on settled records.
      recovery.next_checks.some(check => check?.code !== 'verify_coresan_uds_binding'))
    return 'Review recovery and CoreSAN write ownership before another migration.'
}
