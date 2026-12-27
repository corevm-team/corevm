import { placementKey } from '../api/haPlacement'
import { create } from 'zustand'
import axios from 'axios'
import api from '../api/client'
import { inventory } from '../api/inventory'
import type {
  BackendMode, SystemInfoExtended, Host, Cluster, Datastore,
  ClusterStats, ClusterEvent, DrsRecommendation, Alarm,
} from '../api/types'

interface DrsDecision {
  ids: number[]
  target: string
  phase: 'checking' | 'submitting' | 'requested' | 'dismissed' | 'unknown' | 'rejected'
  task?: string
}

interface ClusterState {
  /** Backend mode detected from /api/system/info */
  backendMode: BackendMode
  /** URL of managing cluster (when mode === 'managed') */
  clusterUrl: string | null
  /** Cluster name (when mode === 'cluster') */
  clusterName: string | null

  placementRevision: number
  hosts: Host[]
  clusters: Cluster[]
  datastores: Datastore[]
  clusterStats: ClusterStats | null
  events: ClusterEvent[]
  drsRecommendations: DrsRecommendation[]
  drsRefreshFailedFor: string | null
  drsDecisions: ReadonlyMap<string, DrsDecision>
  alarms: Alarm[]

  /** Detect backend mode on app startup */
  detectBackend: () => Promise<void>

  /** Cluster-mode data fetchers */
  fetchHosts: () => Promise<void>
  fetchClusters: () => Promise<void>
  fetchDatastores: () => Promise<void>
  fetchClusterStats: () => Promise<void>
  fetchEvents: () => Promise<void>
  fetchDrsRecommendations: (refresh?: boolean) => Promise<void>
  fetchAlarms: () => Promise<void>

  /** Cluster-mode actions */
  registerHost: (address: string, clusterId: string, adminUser: string, adminPass: string) => Promise<void>
  deregisterHost: (hostId: string) => Promise<void>
  setMaintenance: (hostId: string, enabled: boolean) => Promise<void>
  createCluster: (name: string, description: string) => Promise<string>
  deleteCluster: (id: string) => Promise<void>
  migrateVm: (vmId: string, targetHostId: string) => Promise<string | undefined>
  decideDrs: (rec: DrsRecommendation, apply: boolean, check: () => Promise<boolean>) => Promise<void>
  acknowledgeAlarm: (id: number) => Promise<void>
}

let hostRequest = 0
let publishedHosts = 0
let datastoreRequest = 0
let drsRequest = 0

export const useClusterStore = create<ClusterState>((set, get) => ({
  backendMode: 'standalone',
  clusterUrl: null,
  clusterName: null,
  placementRevision: 0,
  hosts: [],
  clusters: [],
  datastores: [],
  clusterStats: null,
  events: [],
  drsRecommendations: [],
  drsDecisions: new Map(),
  drsRefreshFailedFor: null,
  alarms: [],

  detectBackend: async () => {
    try {
      const { data } = await api.get<SystemInfoExtended>('/api/system/info')
      const mode = data.mode || 'standalone'
      set({
        backendMode: mode,
        clusterUrl: data.cluster_url || null,
        clusterName: data.cluster_name || null,
      })
    } catch {
      set({ backendMode: 'standalone' })
    }
  },

  fetchHosts: async () => {
    const request = ++hostRequest
    const { data } = await api.get<Host[]>('/api/hosts')
    const hosts = inventory(data, 'hostname', 'status')
    if (request < publishedHosts) return
    publishedHosts = request
    set(state => ({
      hosts,
      placementRevision: state.placementRevision + Number(placementKey(hosts) !== placementKey(state.hosts)),
    }))
  },

  fetchClusters: async () => {
    const { data } = await api.get<Cluster[]>('/api/clusters')
    set({ clusters: inventory(data, 'name') })
  },

  fetchDatastores: async () => {
    const request = ++datastoreRequest
    const { data } = await api.get<Datastore[]>('/api/storage/datastores')
    const datastores = inventory(data, 'name', 'status', 'store_type')
    if (request === datastoreRequest) set({ datastores })
  },

  fetchClusterStats: async () => {
    const { data } = await api.get<ClusterStats>('/api/system/stats')
    set({ clusterStats: data })
  },

  fetchEvents: async () => {
    const { data } = await api.get<ClusterEvent[]>('/api/events')
    set({ events: data })
  },

  fetchDrsRecommendations: async (refresh = false) => {
    const request = ++drsRequest
    const { data } = await api.get<DrsRecommendation[]>('/api/drs/recommendations', { timeout: 15000 })
    if (!Array.isArray(data)) throw Error('Invalid recommendations')
    if (request !== drsRequest) return
    const drsDecisions = new Map(get().drsDecisions)
    for (const [vm, decision] of drsDecisions) {
      if (decision.phase === 'checking' || decision.phase === 'submitting') continue
      if (refresh && decision.phase === 'rejected') drsDecisions.delete(vm)
      if (!data.some(r => r?.vm_id === vm && r.status === 'pending' && decision.ids.includes(r.id))) drsDecisions.delete(vm)
    }
    set({ drsRecommendations: data, drsDecisions, drsRefreshFailedFor: null })
  },

  fetchAlarms: async () => {
    const { data } = await api.get<Alarm[]>('/api/alarms')
    set({ alarms: data })
  },

  registerHost: async (address, clusterId, adminUser, adminPass) => {
    const { data } = await api.post('/api/hosts', { address, cluster_id: clusterId, admin_username: adminUser, admin_password: adminPass }, { timeout: 60000 })
    if (typeof data?.id !== 'string' || !data.id.trim()) throw new Error('Missing registration acknowledgement')
    // A failed inventory refresh must never turn an acknowledged POST into a retry.
    void get().fetchHosts().catch(() => {})
  },

  deregisterHost: async (hostId) => {
    await api.delete(`/api/hosts/${hostId}`)
    await get().fetchHosts()
  },

  setMaintenance: async (hostId, enabled) => {
    const endpoint = enabled ? 'maintenance' : 'activate'
    await api.post(`/api/hosts/${hostId}/${endpoint}`)
    await get().fetchHosts()
  },

  createCluster: async (name, description) => {
    const { data } = await api.post('/api/clusters', { name, description })
    await get().fetchClusters()
    return data.id
  },

  deleteCluster: async (id) => {
    await api.delete(`/api/clusters/${id}`)
    await get().fetchClusters()
  },

  migrateVm: async (vmId, targetHostId) => {
    const { data } = await api.post(`/api/vms/${encodeURIComponent(vmId)}/migrate`, { target_host_id: targetHostId }, { timeout: 30000 })
    // Older controllers may omit ok/action. A missing or contradictory receipt
    // cannot establish whether the reservation took effect.
    if (typeof data?.task_id !== 'string' || !data.task_id.trim() || data.error ||
      (data.ok !== undefined && data.ok !== true) ||
      (data.action !== undefined && data.action !== 'migration_started') ||
      (data.migration_type !== undefined && data.migration_type !== 'cold') ||
      (data.vm_id !== undefined && data.vm_id !== vmId)) return
    return data.task_id
  },

  decideDrs: async (rec, apply, check) => {
    const vm = rec.vm_id
    const current = () => rec.status === 'pending' && get().drsRecommendations.includes(rec)
    if (!current() || get().drsDecisions.has(vm)) return
    const ids = get().drsRecommendations.filter(r => r.vm_id === vm && r.status === 'pending').map(r => r.id)
    function mark(phase?: DrsDecision['phase'], task?: string) {
      const drsDecisions = new Map(get().drsDecisions)
      if (phase) drsDecisions.set(vm, { ids: phase === 'dismissed' ? [rec.id] : ids, target: rec.target_host_id, phase, task })
      else drsDecisions.delete(vm)
      set({ drsDecisions })
    }
    // Reserve all competing destinations synchronously, including during the HA read.
    mark('checking')
    try {
      if (!(await check()) || !current()) return
      mark('submitting')
      try {
        const { data } = await api.post('/api/drs/' + rec.id + (apply ? '/apply' : '/dismiss'), undefined, { timeout: 30000 })
        if (!apply && data?.ok === true) {
          mark('dismissed')
        } else if (apply && data?.ok === true && data.action === 'migration_started' && data.migration_type === 'cold' &&
          typeof data.task_id === 'string' && data.task_id.trim()) {
          mark('requested', data.task_id)
        } else mark('unknown')
      } catch (error) {
        mark(axios.isAxiosError(error) && error.response?.status === 409 ? 'rejected' : 'unknown')
        throw error
      } finally {
        const reload = get().fetchDrsRecommendations()
        const request = drsRequest
        void reload.catch(() => {
          // A delayed failure must not invalidate a newer plan.
          if (request === drsRequest) set({ drsRefreshFailedFor: vm })
        })
      }
    } finally {
      if (get().drsDecisions.get(vm)?.phase === 'checking') mark()
    }
  },

  acknowledgeAlarm: async (id) => {
    await api.post(`/api/alarms/${id}/acknowledge`)
    await get().fetchAlarms()
  },
}))
