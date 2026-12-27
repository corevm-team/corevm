import type { Host } from '../api/types'

export function hasCpuSample(host: Host) {
  return host.cpu_usage_valid === true && Number.isFinite(host.cpu_usage_pct) &&
    host.cpu_usage_pct >= 0 && host.cpu_usage_pct <= 100
}

export function hostCpu(host: Host, digits = 0) {
  return hasCpuSample(host) ? host.cpu_usage_pct.toFixed(digits) + '%' : 'Unavailable'
}
