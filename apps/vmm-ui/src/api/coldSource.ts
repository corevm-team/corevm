import type { VmDetail } from './types'

// Keep the identity seen when the dialog opened separate from editable approval.
export function sourceIdentity(vm: VmDetail) {
  return JSON.stringify([vm.id, vm.cluster_id, vm.host_id, vm.state, vm.vm_start_id, vm.updated_at])
}

export function migrationSelection(vm: VmDetail, target: string) {
  const c = vm.config
  return JSON.stringify([sourceIdentity(vm), c.cpu_cores, c.ram_mb, c.disk_images, c.iso_image,
    c.bios_type, c.net_enabled, c.net_mode, target])
}

export function stoppedSource(vm: VmDetail) {
  return vm.state === 'stopped' && [vm.id, vm.host_id, vm.cluster_id].every(id =>
    typeof id === 'string' && id.length > 0 && id === id.trim())
}

export const stopRequirement = 'Remote cold migration requires a confirmed stopped source. This workflow does not stop or restart the VM.'
