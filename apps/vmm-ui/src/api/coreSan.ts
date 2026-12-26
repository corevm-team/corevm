import type { VmConfig } from './types'

export function volumeUuid(id: unknown) {
  return typeof id === 'string' && /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/.test(id) &&
    id !== '00000000-0000-0000-0000-000000000000'
}

export function pathPart(name: unknown) {
  return typeof name === 'string' && name.trim() === name && !!name &&
    !['.', '..'].includes(name) && !/[/\p{Cc}]/u.test(name)
}

export function volumeRoot(path: unknown) {
  if (typeof path !== 'string' || !path.startsWith('/vmm/san/')) return
  const [name, ...file] = path.slice('/vmm/san/'.length).split('/')
  if (pathPart(name) && file.length && file.every(pathPart)) return '/vmm/san/' + name
}

// These checks can rule out a cold transfer. Only the controller can verify slot ownership.
export function coldBlocker(config: VmConfig) {
  if (config.bios_type === 'uefi') {
    return 'UEFI migration is blocked. The latest persistent OVMF variables cannot be verified on the destination. A local NVRAM copy may be stale, even when the VM is stopped.'
  }
  if (config.net_enabled && config.net_mode === 'bridge') return 'The destination cannot verify a host-local bridge TAP attachment.'
  if (!Array.isArray(config.disk_images) || !config.disk_images.some(Boolean)) return 'No CoreSAN VM disks found. Check the VM configuration.'
  const slot = config.disk_images.findIndex((path, i) => path !== '' && (i >= 5 || !volumeRoot(path)))
  if (slot >= 0) return 'Disk slot ' + slot + ' requires a CoreSAN image under /vmm/san/<volume>/<file>. Local or mixed storage cannot be transferred.'
  if (config.iso_image && !volumeRoot(config.iso_image)) return 'Detach the ISO or select a CoreSAN ISO before migration.'
}
