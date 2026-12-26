import api from './client'
import { matchRegisteredVolumes } from './coreSan'
import type { CoreSanVolume, Datastore } from './types'

/** Intersect live CoreSAN identity with the cluster inventory. A path alone is insufficient. */
export async function registeredVolumes(clusterId: string, hostId?: string, signal?: AbortSignal) {
  if (!clusterId) return []
  const [{ data: volumes }, { data: stores }] = await Promise.all([
    api.get<CoreSanVolume[]>('/api/san/volumes', { params: { cluster_id: clusterId }, signal, timeout: 15000 }),
    api.get<Datastore[]>('/api/storage/datastores', { signal, timeout: 15000 }),
  ])
  signal?.throwIfAborted()
  return matchRegisteredVolumes(volumes, stores, clusterId, hostId)
}
