import axios from 'axios'
import api from './client'

export function hostOrigin(input: string, allowHttp = false) {
  const value = input.trim()
  if (value.replace(/\/+$/, '').endsWith(':') || !/^https?:\/\/[^/\\?#\s@]+\/*$/i.test(value)) return ''
  try {
    const url = new URL(value)
    if (url.port !== '0' && (url.protocol === 'https:' || allowHttp)) return url.origin
  } catch { /* Invalid host or port */ }
  return ''
}

export async function createDestination(name: string) {
  const { data } = await api.post('/api/clusters', { name: name.trim(), description: '' }, { timeout: 30000 })
  if (typeof data?.id !== 'string' || !data.id.trim()) throw new Error('Missing cluster ID')
  return data.id as string
}

export function setupError(error: unknown, action: 'cluster' | 'host') {
  const response = axios.isAxiosError(error) ? error.response : undefined
  if (response?.status === 403) return 'Cluster administrator access is required. Check your permissions.'
  if (action === 'cluster') {
    if (response?.status === 400 || response?.status === 409) return 'Cluster creation was rejected. Check the name or select an existing cluster.'
    return 'Cluster creation could not be confirmed. Reload clusters and check the destination before trying again.'
  }
  if (response?.status === 422) return 'Check the host administrator name and password on the destination server.'
  if (response?.status === 409) return 'This host is already managed. Check its current cluster in Hosts before making changes.'
  if (response?.status === 502 && /^Cannot (reach host|query host info):/.test(response.data?.error)) {
    return 'The controller could not contact the host. Check the address, port and host service from the controller.'
  }
  return 'Registration could not be confirmed. Check Hosts and the server’s management status before trying again.'
}
