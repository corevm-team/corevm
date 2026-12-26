export const firmwareCode = 'verify_persistent_firmware_state'

// Undefined means there is no firmware-specific evidence. Null means the
// controller reported a gap but did not identify one reliable destination.
export function firmwareTarget(source: string | null | undefined, ...lists: unknown[]): string | null | undefined {
  const gaps = lists.flatMap(list => Array.isArray(list) ? list.filter(g => g?.code === firmwareCode) : [])
  if (!gaps.length) return undefined
  const id: unknown = gaps[0].host_id
  if (typeof id !== 'string' || !id || id.trim() !== id || id === source) return null
  return gaps.every(g => g.role === 'target' && g.host_id === id && g.slot === undefined) ? id : null
}
