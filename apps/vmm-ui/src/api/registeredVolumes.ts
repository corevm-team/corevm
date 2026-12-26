import api from './client'
import { matchRegisteredVolumes } from './coreSan'
import type { CoreSanVolume, Datastore, Host } from './types'

export const hostLostMessage = 'Selected host is no longer in this cluster. Close the dialog and review placement before selecting storage.'

export class StorageHostLost extends Error {
  readonly hosts: Host[]
  constructor(hosts: Host[]) {
    super(hostLostMessage)
    this.hosts = hosts
  }
}

/** Intersect live CoreSAN identity with the cluster inventory. A path alone is insufficient. */
export async function registeredVolumes(clusterId: string, hostId?: string, signal?: AbortSignal) {
  if (!clusterId) return []
  if (hostId) {
    // Registration entries may survive host removal. An incomplete read
    // must block the picker without erasing any existing draft.
    const { data } = await api.get<Host[]>('/api/hosts', { signal, timeout: 10000 })
    signal?.throwIfAborted()
    if (!Array.isArray(data) || data.some(h => typeof h?.id !== 'string' || !h.id || (h.id === hostId && !h.cluster_id))) throw Error('Incomplete host inventory')
    const matches = data.filter(h => h.id === hostId)
    if (!matches.length || (matches.length === 1 && matches[0].cluster_id !== clusterId)) throw new StorageHostLost(data)
    const host = matches[0]
    if (matches.length !== 1 || host.connection_state === 'disconnected' || host.status !== 'online' ||
      host.maintenance_mode || host.san_enabled === false) throw Error('Storage host unavailable')
  }
  const [{ data: volumes }, { data: stores }] = await Promise.all([
    api.get<CoreSanVolume[]>('/api/san/volumes', { params: { cluster_id: clusterId }, signal, timeout: 15000 }),
    api.get<Datastore[]>('/api/storage/datastores', { signal, timeout: 15000 }),
  ])
  signal?.throwIfAborted()
  return matchRegisteredVolumes(volumes, stores, clusterId, hostId)
}
