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
