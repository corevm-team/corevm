import { migrationSelection, stoppedSource } from './coldSource'
import type { VmDetail } from './types'
import axios from 'axios'
import api from './client'
import { migrationRisk } from './migrationReceipt'

// Read immediately before a new request. An unavailable route is not an empty history.
export async function checkMigration(vm: string, source: string, signal: AbortSignal) {
  try {
    const { data } = await api.get('/api/vms/' + encodeURIComponent(vm) + '/migration/status', {
      signal, timeout: 10000, headers: { 'Cache-Control': 'no-cache' },
    })
    return migrationRisk(200, data, vm, source)
  } catch (error) {
    const response = axios.isAxiosError(error) ? error.response : undefined
    return migrationRisk(response?.status, response?.data, vm, source)
  }
}

// A current inventory read can veto a request. Only the controller can check
// the actual source runtime, fencing and CoreSAN ownership on the agents.
export async function checkStoppedSource(
  expected: { vm: string, source: string, cluster: string, target: string, selection?: string },
  signal: AbortSignal,
) {
  const { vm, target, source, cluster, selection } = expected
  try {
    const { data } = await api.get<{ vm: VmDetail, config: VmDetail['config'] }>('/api/vms/' + encodeURIComponent(vm), {
      signal, timeout: 10000, headers: { 'Cache-Control': 'no-cache' },
    })
    if (!data?.vm || !data.config) return 'Cannot verify the stopped source. Refresh VM inventory.'
    const current = { ...data.vm, config: data.config }
    if (!stoppedSource(current) || current.id !== vm || current.host_id !== source || current.cluster_id !== cluster) {
      return 'Cannot confirm a stopped VM on the expected source host. Check the VM state and assignment.'
    }
    if (selection !== undefined && migrationSelection(current, target) !== selection) {
      return 'The source or its configuration changed. Verify the stopped VM and reopen the dialog.'
    }
  } catch {
    return 'Cannot verify the stopped source. Check host connectivity and refresh VM inventory.'
  }
}
