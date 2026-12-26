import { updateHolds, type HaHolds } from '../api/stopEvidence'
import { writerWarning } from '../api/writerEvidence'
import { startFailure, UnconfirmedStart } from '../api/startFailure'
import { create } from 'zustand'
import api from '../api/client'
import { inventory } from '../api/inventory'
import type { ClusterVmSummary } from '../api/types'

interface VmState {
  vms: ClusterVmSummary[]
  loading: boolean
  writerHolds: ReadonlySet<string>
  setWriterHold: (id: string, held: boolean) => void
  haHolds: ReadonlyMap<string, HaHolds>
  updateHaHolds: (id: string, changes: Partial<HaHolds>) => void
  fetchVms: () => Promise<void>
  startVm: (id: string, managed?: boolean) => Promise<void>
  stopVm: (id: string) => Promise<void>
  forceStopVm: (id: string) => Promise<void>
  deleteVm: (id: string) => Promise<void>
}

export const useVmStore = create<VmState>((set, get) => ({
  vms: [],
  loading: false,
  writerHolds: new Set(),
  setWriterHold: (id, held) => set(state => {
    if (state.writerHolds.has(id) === held) return state
    const writerHolds = new Set(state.writerHolds)
    if (held) writerHolds.add(id)
    else writerHolds.delete(id)
    return { writerHolds }
  }),
  haHolds: new Map(),
  updateHaHolds: (id, changes) => set(state => {
    const previous = state.haHolds.get(id)
    const next = updateHolds(previous, changes)
    if (previous?.close === next.close && previous.review === next.review) return state
    if (!previous && !next.close && !next.review) return state
    const haHolds = new Map(state.haHolds)
    if (next.close || next.review) haHolds.set(id, next)
    else haHolds.delete(id)
    return { haHolds }
  }),

  fetchVms: async () => {
    set({ loading: true })
    try {
      const { data } = await api.get<ClusterVmSummary[]>('/api/vms')
      set({ vms: inventory(data, 'name', 'state') })
    } finally {
      set({ loading: false })
    }
  },

  startVm: async (id, managed) => {
    if (managed && get().haHolds.has(id)) throw new UnconfirmedStart('Recovery unresolved. Refresh HA and review migration diagnosis.')
    if (managed && get().writerHolds.has(id)) throw new UnconfirmedStart(writerWarning)
    try {
      const { data } = await api.post(`/api/vms/${id}/start`)
      if (data?.ok !== true || data.state !== (managed ? 'starting' : 'running') || data.error) {
        throw new UnconfirmedStart(typeof data?.error === 'string' ? data.error : '')
      }
    } catch (error) {
      if (managed && startFailure(error) === writerWarning) get().setWriterHold(id, true)
      throw error
    }
    await get().fetchVms()
  },

  stopVm: async (id) => {
    await api.post(`/api/vms/${id}/stop`)
    await get().fetchVms()
  },

  forceStopVm: async (id) => {
    await api.post(`/api/vms/${id}/force-stop`)
    await get().fetchVms()
  },

  deleteVm: async (id) => {
    await api.delete(`/api/vms/${id}`)
    await get().fetchVms()
  },
}))
