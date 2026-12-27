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
      ('vm_id' in data && data.vm_id !== vmId) ||
      ('target_host_id' in data && data.target_host_id !== targetHostId)) return
  return data.error.trim()
}
