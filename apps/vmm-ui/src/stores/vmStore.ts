import { UnconfirmedStart } from '../api/startFailure'
import { create } from 'zustand'
import api from '../api/client'
import { inventory } from '../api/inventory'
import type { ClusterVmSummary } from '../api/types'

interface VmState {
  vms: ClusterVmSummary[]
  loading: boolean
  fetchVms: () => Promise<void>
  startVm: (id: string, managed?: boolean) => Promise<void>
  stopVm: (id: string) => Promise<void>
  forceStopVm: (id: string) => Promise<void>
  deleteVm: (id: string) => Promise<void>
}

export const useVmStore = create<VmState>((set, get) => ({
  vms: [],
  loading: false,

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
    const { data } = await api.post(`/api/vms/${id}/start`)
    if (managed && (data?.ok !== true || data.state !== 'starting' || data.error)) {
      throw new UnconfirmedStart(typeof data?.error === 'string' ? data.error : '')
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
