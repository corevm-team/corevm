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

// Read-only inventory. Offline registrations retain disk references across renames.
// Never use these aliases to select a datastore for a new disk.
export function volumeReferences(volume: CoreSanVolume, cluster: string, stores: Datastore[], live: CoreSanVolume[]) {
  const id = volume.id.toLowerCase()
  if (!cluster || !canonicalUuid(id) || !pathPart(volume.name)) throw Error('Invalid volume identity')
  const local = stores.filter(s => s.cluster_id === cluster)
  const aliases = local.filter(s => s.store_type === 'coresan' &&
    s.mount_source?.toLowerCase() === 'coresan://' + id)
  const roots = new Set<string>()
  const pools = new Set<string>()
  let incomplete = false
  for (const store of aliases) {
    const root = store.mount_path
    if (!store.id?.trim() || stores.some(s => s !== store && s.id === store.id) ||
        !root || volumeRoot(root + '/disk') !== root ||
        local.some(s => s.mount_path === root && !aliases.includes(s)) ||
        live.some(v => '/vmm/san/' + v.name === root && v.id.toLowerCase() !== id)) {
      incomplete = true
      continue
    }
    roots.add(root)
    pools.add(store.id)
  }
  return { roots, pools, incomplete: incomplete || !roots.has('/vmm/san/' + volume.name) }
}

// Configuration references are independent of disk index rows and write ownership.
export function configuredMedia(roots: Set<string>, config: { disk_images?: unknown, iso_image?: unknown }, indexed: boolean) {
  const matches = (path: unknown) => roots.has(volumeRoot(path) ?? '')
  // An empty slot is valid. A broken path cannot rule out a reference.
  const unreadable = (path: unknown) => path !== '' && (typeof path !== 'string' ||
    !path.startsWith('/') || !path.slice(1).split('/').every(pathPart) ||
    ((path === '/vmm/san' || path.startsWith('/vmm/san/')) && !volumeRoot(path)))
  const disks = config.disk_images
  const iso = config.iso_image
  return {
    disk: indexed || (Array.isArray(disks) && disks.some(matches)),
    iso: matches(iso),
    incomplete: !Array.isArray(disks) || disks.some(unreadable) || (iso !== undefined && unreadable(iso)),
  }
}

// GET /api/storage/images uses datastore-relative paths and nullable LEFT JOIN fields.
export type ClusterImageRef = { pool_id: string | null, vm_id: string | null, vm_name: string | null, path: string }

export function indexedMachines(pools: Set<string>, images: ClusterImageRef[], candidates: Map<string, string>) {
  const machines = new Map<string, string>()
  let incomplete = false
  for (const image of images) {
    if (!image.pool_id || !pools.has(image.pool_id) || image.vm_id === null) continue
    const name = candidates.get(image.vm_id)
    if (!name || typeof image.path !== 'string' || !image.path.split('/').every(pathPart)) {
      incomplete = true
      continue
    }
    machines.set(image.vm_id, name)
  }
  return { machines, incomplete }
}

export function diskAssignmentHelp(reason: string) {
  if (reason === 'Disk inventory: assigned disk missing from the VM slots')
    return 'An assigned disk is missing from the VM slots. Compare the registered disk paths with all attached disks.'
  const match = /^(Disk\(\d+\)|Iso): (.+)$/.exec(reason)
  if (!match) return
  const [, slot, problem] = match
  switch (problem) {
    case 'disk assigned to another VM':
      return slot + ' · Disk assigned to another VM. Check which VM owns this file, including earlier names of the CoreSAN volume.'
    case 'only raw CoreSAN images have a verified direct UDS backend':
      return slot + ' · Raw image required. Check the registered image format and the direct CoreSAN connection for this slot.'
    case 'assigned disk is outside the cluster CoreSAN inventory':
      return slot + ' · Check that the assigned disk belongs to a CoreSAN volume registered in this cluster.'
    case 'image registered as a writable VM disk':
      return slot + ' · Check the ISO path against the registered writable VM disks.'
    case 'ambiguous disk inventory':
      return slot + ' · Multiple disk records match. Compare the registered paths and VM owners.'
  }
}

export function removalReceipt(status: number, body: unknown, volume: string, node: string) {
  if (!body || typeof body !== 'object' || Array.isArray(body) || !volume.trim() || !node.trim())
    return 'unknown'
  const data = body as Record<string, unknown>
  if (status === 200 && data.success === true && !('error' in data) && !('code' in data) &&
      data.volume_id === volume && data.node_id === node &&
      typeof data.replicas_removed === 'number' && Number.isSafeInteger(data.replicas_removed) && data.replicas_removed > 0)
    return data.replicas_removed

  if (status !== 409 || typeof data.error !== 'string' || !data.error.trim()) return 'unknown'
  // The controller can reject a changed registration before contacting CoreSAN.
  if (Object.keys(data).length === 1 &&
      data.error === 'CoreSAN volume or host registration changed. Refresh the cluster inventory.')
    return 'registration'
  if (Object.keys(data).length !== 4 || data.node_id !== node || data.volume_id !== volume) return 'unknown'
  switch (data.code) {
    case 'coresan_replicas_pending':
    case 'coresan_ftt_insufficient':
    case 'coresan_no_replicas':
    case 'coresan_removal_incomplete':
      return data.code
    default:
      return 'unknown'
  }
}
