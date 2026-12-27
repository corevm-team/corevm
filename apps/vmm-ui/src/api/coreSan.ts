import type { CoreSanVolume, Datastore, VmConfig } from './types'

export function canonicalUuid(id: unknown): id is string {
  return typeof id === 'string' && /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/.test(id) &&
    id !== '00000000-0000-0000-0000-000000000000'
}

export const volumeUuid: (id: unknown) => boolean = canonicalUuid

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
    return 'UEFI migration is blocked. The latest persistent OVMF variables cannot be verified on the destination. A local NVRAM copy may be stale, even when the VM is stopped. Keep this VM on its source host until firmware state transfer can be verified.'
  }
  if (config.net_enabled && config.net_mode === 'bridge') return 'The destination cannot verify a host-local bridge TAP attachment.'
  if (!Array.isArray(config.disk_images) || !config.disk_images.some(Boolean)) return 'No CoreSAN VM disks found. Check the VM configuration.'
  const slot = config.disk_images.findIndex((path, i) => path !== '' && (i >= 5 || !volumeRoot(path)))
  if (slot >= 0) return 'Disk slot ' + slot + ' requires a CoreSAN image under /vmm/san/<volume>/<file>. Local or mixed storage cannot be transferred.'
  if (config.iso_image && !volumeRoot(config.iso_image)) return 'ISO slot requires a CoreSAN image. In General, detach the ISO or select a registered CoreSAN ISO before migration.'
  // Compare configured paths verbatim. Alias resolution requires storage evidence.
  const occupied = new Map<string, number>()
  for (const [index, path] of config.disk_images.entries()) {
    if (!path) continue
    const first = occupied.get(path)
    if (first !== undefined) return `Disk slot ${first} and Disk slot ${index} use the same CoreSAN path. In Storage, detach the duplicate or choose a different image before migration.`
    occupied.set(path, index)
  }
  const disk = occupied.get(config.iso_image)
  if (disk !== undefined) return `Disk slot ${disk} and ISO slot use the same CoreSAN path. In General, detach the ISO or choose a different image before migration.`
}

// Admin volume routes never carry the registered disk selector's volume_name.
export function adminVolumeUrl(path: string, clusterId: string) {
  if (!clusterId) throw Error('Choose a CoreSAN cluster first.')
  const [route, query] = path.split('?')
  const params = new URLSearchParams(query)
  params.set('cluster_id', clusterId)
  return route.replace(/^\/api\//, '/api/san/') + '?' + params
}

export function volumeQuery(clusterId: string, volumeName: string) {
  return new URLSearchParams({ cluster_id: clusterId, volume_name: volumeName })
}

export function matchRegisteredVolumes(volumes: CoreSanVolume[], stores: Datastore[], clusterId: string, hostId?: string) {
  if (!Array.isArray(volumes) || !Array.isArray(stores)) throw Error('Invalid storage inventory')
  return volumes.filter(v => {
    if (v?.status !== 'online' || !volumeUuid(v.id) || !pathPart(v.name)) return false
    if (volumes.some(other => other !== v && (other?.id === v.id || other?.name === v.name))) return false
    const source = 'coresan://' + v.id
    const root = '/vmm/san/' + v.name
    const matches = stores.filter(s => s?.cluster_id === clusterId && (s.mount_source === source || s.mount_path === root))
    const [store] = matches
    return matches.length === 1 && store.store_type === 'coresan' && store.status === 'online' &&
      store.mount_source === source && store.mount_path === root && Array.isArray(store.host_mounts) &&
      store.host_mounts.length > 0 && store.host_mounts.every(m => m?.mounted === true && m.host_id) &&
      (!hostId || store.host_mounts.some(m => m.host_id === hostId))
  })
}
