import { canonicalUuid } from './coreSan'

export const cpuReasons = {
  unavailable: 'No verified source CPU measurement for this VM start.',
  source_only: 'Source CPU profile measured. Target measurement unavailable. Comparison pending.',
  incompatible: 'Measured source and target CPU profiles are incompatible.',
}

export type CpuSelection = { vm: string, source: string, target: string, start?: string }

export function cpuProfilePath({ vm, source, target, start }: CpuSelection) {
  const params = new URLSearchParams({ source_host_id: source, target_host_id: target })
  if (start) params.set('vm_start_id', start)
  return '/api/vms/' + encodeURIComponent(vm) + '/migration/cpu-profile?' + params
}

export function cpuFinding(selection: CpuSelection, status: number, body: unknown) {
  if (status !== 200 || !body || typeof body !== 'object') return
  const report = body as Record<string, unknown>
  const code = report.cpu_profile
  if (selection.source === selection.target || !selection.vm || !selection.source || !selection.target ||
    report.vm_id !== selection.vm || report.source_host_id !== selection.source || report.target_host_id !== selection.target ||
    !canonicalUuid(report.vm_start_id) || (selection.start !== undefined && selection.start !== report.vm_start_id) ||
    typeof code !== 'string' || !Object.hasOwn(cpuReasons, code) ||
    typeof report.error !== 'string' || !report.error.trim()) return
  return { start: report.vm_start_id, message: cpuReasons[code as keyof typeof cpuReasons], reason: report.error }
}

export function cpuFailure(status?: number) {
  switch (status) {
    case 400: return 'Invalid CPU query. Verify VM start and host IDs.'
    case 403: return 'Access denied. Check VM read permissions.'
    case 404: case 405: case 501: return 'CPU profile route or VM unavailable. Check the controller version and VM inventory.'
    case 409: return 'VM start or host selection changed. Verify both hosts and request a new snapshot.'
    case 422: return 'CPU comparison unavailable. Check VM placement, CoreSAN and agent support.'
    case 503: return 'Cannot verify this VM start and both agent responses. Check connectivity and agent versions.'
    case 200: return 'Unverified response. Check the VM start, both host IDs and controller version.'
    default: return 'No verified CPU report. Check the controller connection and try again.'
  }
}
