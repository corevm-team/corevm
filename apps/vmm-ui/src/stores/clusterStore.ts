import { migrationConflictMismatch, migrationRefusal, migrationTaskId } from '../api/migrationReceipt'
import { placementKey } from '../api/haPlacement'
import { create } from 'zustand'
import axios from 'axios'
import api from '../api/client'
import { inventory } from '../api/inventory'
import type {
  BackendMode, SystemInfoExtended, Host, Cluster, Datastore,
  ClusterStats, ClusterEvent, DrsRecommendation, Alarm,
} from '../api/types'

export interface MigrationHold { source: string, target: string, identityMismatch?: boolean, requestedBy?: string }

export function drsIdentity(rec: DrsRecommendation) {
  return JSON.stringify([rec.id, rec.cluster_id, rec.vm_id, rec.source_host_id, rec.target_host_id])
}

interface DrsDecision {
  proofFor?: string
  reason?: string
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
  migrationHolds: ReadonlyMap<string, MigrationHold>
  resolveMigration: (vm: string, hold: MigrationHold) => void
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
  migrateVm: (vmId: string, source: string, target: string) => Promise<{ task?: string, rejection?: string, missingProof?: boolean, identityMismatch?: boolean, blocked?: boolean }>
  decideDrs: (rec: DrsRecommendation, apply: boolean, check: () => Promise<boolean>) => Promise<void>
  acknowledgeAlarm: (id: number) => Promise<void>
}

let hostRequest = 0
let publishedHosts = 0
let datastoreRequest = 0
let drsRequest = 0
let manualRequests = new Set<string>()

export function resetMigrationSession() {
  // A late response from the previous account must not populate the new session.
  manualRequests = new Set()
  ++drsRequest
  useClusterStore.setState({
    migrationHolds: new Map(), drsDecisions: new Map(), drsRecommendations: [], drsRefreshFailedFor: null,
  })
}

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
  migrationHolds: new Map(),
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

  // Recommendation IDs can change or disappear without settling a handover.
  resolveMigration: (vm, hold) => {
    if (get().migrationHolds.get(vm) !== hold) return
    const migrationHolds = new Map(get().migrationHolds)
    migrationHolds.delete(vm)
    set({ migrationHolds })
  },

  migrateVm: async (vm, source, target) => {
    if (manualRequests.has(vm) || get().migrationHolds.has(vm) || ['submitting', 'checking'].includes(get().drsDecisions.get(vm)?.phase ?? '')) {
      return { blocked: true }
    }
    const session = manualRequests
    session.add(vm)
    let identityMismatch = false
    try {
      const { data } = await api.post(`/api/vms/${encodeURIComponent(vm)}/migrate`, { target_host_id: target }, { timeout: 30000 })
      const task = migrationTaskId(data, 'manual', vm, target)
      if (task) return { task }
    } catch (error) {
      const response = axios.isAxiosError(error) ? error.response : undefined
      const refusal = migrationRefusal(response?.status, response?.data, vm, target)
      if (refusal) return refusal
      identityMismatch = migrationConflictMismatch(response, vm, target)
    } finally {
      session.delete(vm)
    }
    if (session !== manualRequests) return {}
    set({ migrationHolds: new Map(get().migrationHolds).set(vm, { source, target, identityMismatch }) })
    return { identityMismatch }
  },

  decideDrs: async (rec, apply, check) => {
    const vm = rec.vm_id
    const session = manualRequests
    const current = () => session === manualRequests && !session.has(vm) && !get().migrationHolds.has(vm) && rec.status === 'pending' && get().drsRecommendations.includes(rec)
    if (!current() || get().drsDecisions.has(vm)) return
    const ids = get().drsRecommendations.filter(r => r.vm_id === vm && r.status === 'pending').map(r => r.id)
    let identityMismatch = false
    function mark(phase?: DrsDecision['phase'], task?: string, refusal?: ReturnType<typeof migrationRefusal>) {
      if (session !== manualRequests) return
      const drsDecisions = new Map(get().drsDecisions)
      if (apply && phase === 'unknown') {
        drsDecisions.delete(vm)
        const migrationHolds = new Map(get().migrationHolds).set(vm, {
          source: rec.source_host_id, target: rec.target_host_id, requestedBy: drsIdentity(rec), identityMismatch,
        })
        set({ drsDecisions, migrationHolds })
        return
      }
      if (phase) drsDecisions.set(vm, { ids: phase === 'dismissed' ? [rec.id] : ids, target: rec.target_host_id, phase, task,
        reason: refusal?.rejection, proofFor: apply && refusal?.missingProof ? drsIdentity(rec) : undefined })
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
        if (apply) {
          const task = migrationTaskId(data, 'drs', vm, rec.target_host_id)
          if (task) mark('requested', task)
          else mark('unknown')
        } else mark(data?.ok === true ? 'dismissed' : 'unknown')
      } catch (error) {
        if (session !== manualRequests) return
        const response = axios.isAxiosError(error) ? error.response : undefined
        const reason = migrationRefusal(response?.status, response?.data, vm, rec.target_host_id)
        identityMismatch = migrationConflictMismatch(response, vm, rec.target_host_id)
        mark(reason ? 'rejected' : 'unknown', undefined, reason)
        throw error
      } finally {
        if (session === manualRequests) {
          const reload = get().fetchDrsRecommendations()
          const request = drsRequest
          void reload.catch(() => {
            // A delayed failure must not invalidate a newer plan.
            if (request === drsRequest) set({ drsRefreshFailedFor: vm })
          })
        }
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
