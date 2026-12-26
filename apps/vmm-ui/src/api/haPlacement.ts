import type { Host } from './types'

export const cvgCode = 'verify_cvg1_quiescence'
export const cvgHelp = 'The source must prove that no CoreVM vGPU session or work remains and every completion is known. Even device absence needs a native check. A budget plan or local check cannot authorize RAM recovery.'
export const unavailableCode = 'target_unavailable'

function entries(lists: unknown[]) {
  return lists.flatMap(list => Array.isArray(list) ? list : [])
}

export function cvgSource(source: string | null | undefined, ...lists: unknown[]) {
  const all = entries(lists)
  const checks = all.filter(g => g?.code === cvgCode)
  if (!checks.length) return undefined
  if (!source || source.trim() !== source ||
    checks.some(g => g.role !== 'source' || g.host_id !== source || g.slot !== undefined) ||
    all.some(g => g?.role === 'source' && g.host_id != null && g.host_id !== source)) return null
  return source
}

// Never fill a current target from historical task data or a previous response.
export function currentTarget(hosts: Host[], ...lists: unknown[]): string | null | undefined {
  const all = entries(lists)
  const targets = all.filter(g => g?.role === 'target')
  if (all.some(g => g?.code === unavailableCode)) return null
  if (!targets.length) return undefined
  const id = targets[0].host_id
  if (typeof id !== 'string' || !id || id.trim() !== id ||
    all.some(g => (g?.role === 'target' && g.host_id !== id) || (g?.role === 'source' && g.host_id === id))) return null
  const matches = hosts.filter(h => h.id === id)
  if (matches.length !== 1 || matches.some(h => h.maintenance_mode || h.status !== 'online' || h.connection_state === 'disconnected')) return null
  return id
}

export function placementKey(hosts: Host[]) {
  return JSON.stringify(hosts.map(h => JSON.stringify([h.cluster_id, h.id, h.status, h.connection_state, !!h.maintenance_mode, h.san_enabled, h.san_node_id])).sort())
}
