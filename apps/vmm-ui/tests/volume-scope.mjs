// node --test tests/volume-scope.mjs
import assert from 'node:assert/strict'
import test from 'node:test'
import axios from 'axios'
import ts from 'typescript'
import { readFileSync } from 'node:fs'

// Use the project's TypeScript compiler even on Node builds without native TS support.
const source = readFileSync(new URL('../src/api/coreSan.ts', import.meta.url), 'utf8')
const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2023 } })
const { removalReceipt, adminVolumeUrl, volumeQuery, matchRegisteredVolumes, coldBlocker, diskAssignmentHelp, volumeReferences, indexedMachines, configuredMedia } = await import('data:text/javascript,' + encodeURIComponent(outputText))

const cluster = 'West + & #1/ß'
const name = 'media + ? & = #'
const uuid = '8557742b-b5f1-4447-b12e-8eb53e4702ab'
const base = '/api/volumes/' + uuid
const origin = 'http://portal.test'

test('admin paths use only the cluster and preserve existing parameters', () => {
  for (const suffix of ['', '?force=true', '/browse', '/browse/a%2Fb', '/mkdir', '/files/a%23b',
    '/backends', '/backends/1', '/health', '/repair', '/remove-host', '/chunk-map']) {
    const url = new URL(adminVolumeUrl(base + suffix, cluster), origin)
    assert.equal(url.pathname, '/api/san/volumes/' + uuid + suffix.split('?')[0])
    assert.deepEqual([...url.searchParams], [...(suffix.includes('?') ? [['force', 'true']] : []), ['cluster_id', cluster]])
  }
  assert.equal(adminVolumeUrl('/api/volumes', 'c1'), '/api/san/volumes?cluster_id=c1')
  assert.throws(() => adminVolumeUrl(base, ''))
})

test('registered disk URLs preserve both values through Axios', () => {
  for (const suffix of ['/browse', '/browse/a%2Fb', '/allocate-disk']) {
    const url = new URL(axios.getUri({ url: '/api/san/volumes/' + uuid + suffix, params: volumeQuery(cluster, name) }), origin)
    assert.deepEqual([...url.searchParams], [['cluster_id', cluster], ['volume_name', name]])
    assert.equal(url.pathname, '/api/san/volumes/' + uuid + suffix)
  }
})

test('local firmware, ISO and mixed disks identify the affected device', () => {
  const config = { disk_images: ['/vmm/san/archive/vm.raw'] }
  assert.match(coldBlocker({ ...config, bios_type: 'uefi' }), /NVRAM/)
  assert.match(coldBlocker({ ...config, iso_image: '/tmp/boot.iso' }), /ISO slot/)
  assert.match(coldBlocker({ disk_images: [...config.disk_images, '', '/tmp/old'] }), /Disk slot 2/)
})

test('cold migration reports both slots only for identical nonempty CoreSAN paths', () => {
  const image = '/vmm/san/archive/vm.raw'
  assert.match(coldBlocker({ disk_images: [image, '', image] }), /Disk slot 0 and Disk slot 2 .*same CoreSAN path/)
  assert.match(coldBlocker({ disk_images: ['', image], iso_image: image }), /Disk slot 1 and ISO slot .*same CoreSAN path/)
  assert.equal(coldBlocker({ disk_images: ['', image, '', ''], iso_image: '' }), undefined)
  assert.equal(coldBlocker({ disk_images: [image, '/vmm/san/other/vm.raw', '/vmm/san/archive/VM.raw'],
    iso_image: '/vmm/san/archive/%76m.raw' }), undefined)
})

test('same name requires an exact UUID, cluster and registered host', () => {
  const a = { name, id: uuid, status: 'online' }
  const b = { ...a, id: 'd3961f91-b279-4ee9-aaae-c3743cb2ffc9' }
  const stores = [a, b].map((v, i) => ({
    store_type: 'coresan', cluster_id: 'c' + i, status: 'online',
    mount_path: '/vmm/san/' + name, mount_source: 'coresan://' + v.id,
    host_mounts: [{ mounted: true, host_id: 'h' + i }],
  }))
  assert.deepEqual(matchRegisteredVolumes([a], stores, 'c0', 'h0'), [a])
  assert.deepEqual(matchRegisteredVolumes([b], stores, 'c1', 'h1'), [b])
  assert.deepEqual(matchRegisteredVolumes([a], stores, 'c1'), [])
  assert.deepEqual(matchRegisteredVolumes([b], stores, 'c1', 'h0'), [])
  assert.deepEqual(matchRegisteredVolumes([a, b], stores, 'c1'), [])
  assert.deepEqual(matchRegisteredVolumes([{ ...a, name: 'renamed' }], stores, 'c0'), [])
})

const selected = { id: uuid, name: 'archive' }
const current = { id: 'a', cluster_id: cluster, store_type: 'coresan', mount_source: 'coresan://' + uuid, mount_path: '/vmm/san/archive' }
const former = { ...current, id: 'b', mount_source: 'coresan://' + uuid.toUpperCase(), mount_path: '/vmm/san/old', status: 'offline' }
const other = { ...former, id: 'c', mount_source: 'coresan://d3961f91-b279-4ee9-aaae-c3743cb2ffc9' }
const image = { path: 'dir/disk.raw', vm_id: 'm', vm_name: 'example', pool_id: 'b' }
const candidates = new Map([['m', 'example']])

test('volume references include offline aliases and deduplicate relative disk rows by VM ID', () => {
  const refs = volumeReferences(selected, cluster, [current, former], [selected])
  assert.deepEqual([...refs.roots], [current.mount_path, former.mount_path])
  assert.equal(refs.incomplete, false)
  const rows = [image, { ...image, pool_id: 'a' }, { ...image, vm_id: null, vm_name: null }]
  assert.deepEqual(indexedMachines(refs.pools, rows, candidates), { machines: candidates, incomplete: false })
  const oldOnly = volumeReferences(selected, cluster, [former], [selected])
  assert(oldOnly.incomplete)
  assert(oldOnly.pools.has('b'))
})

test('volume references isolate empty, foreign, malformed and unassigned inventory', () => {
  const refs = volumeReferences(selected, cluster, [current, { ...former, cluster_id: 'foreign' }, other], [selected])
  assert.deepEqual([...refs.pools], ['a'])
  for (const rows of [[], [image], [{ ...image, pool_id: 'c' }], [{ ...image, pool_id: null }]]) {
    assert.deepEqual(indexedMachines(refs.pools, rows, candidates), { machines: new Map(), incomplete: false })
  }
  for (const fields of [{ vm_id: 'foreign' }, { path: '' }, { path: '../file' }, { path: '/vmm/san/archive/file' }]) {
    assert.deepEqual(indexedMachines(refs.pools, [{ ...image, pool_id: 'a', ...fields }], candidates),
      { machines: new Map(), incomplete: true })
  }
  assert(volumeReferences(selected, cluster, [], [selected]).incomplete)
})

test('volume references reject a reused name, conflicting root or duplicate datastore ID', () => {
  for (const refs of [
    volumeReferences(selected, cluster, [current, former, other], [selected]),
    volumeReferences(selected, cluster, [current, former], [selected, { id: other.mount_source.slice(10), name: 'old' }]),
    volumeReferences(selected, cluster, [current, former, { ...other, id: 'b', mount_path: '/vmm/san/else' }], [selected]),
  ]) {
    assert(refs.incomplete)
    assert.deepEqual([...refs.roots], [current.mount_path])
    assert.deepEqual([...refs.pools], ['a'])
  }
})

test('HA disk assignment guidance preserves the reported slot and leaves other reasons intact', () => {
  for (const slot of ['Disk(0)', 'Disk(2)', 'Iso']) {
    assert(diskAssignmentHelp(slot + ': disk assigned to another VM').startsWith(slot + ' ·'))
    assert.match(diskAssignmentHelp(slot + ': only raw CoreSAN images have a verified direct UDS backend'), /Raw image required/)
  }
  assert.match(diskAssignmentHelp('Disk inventory: assigned disk missing from the VM slots'), /Compare the registered disk paths/)
  assert.equal(diskAssignmentHelp('Disk(1): unrecognized reason'), undefined)
})

test('ISO references use unambiguous roots and combine disk inventory and VM paths', () => {
  const { roots } = volumeReferences(selected, cluster, [current, former], [selected])
  const iso = { disk_images: [], iso_image: '/vmm/san/old/dir/boot.iso' }
  assert.deepEqual(configuredMedia(roots, iso, false), { disk: false, iso: true, incomplete: false })
  assert.deepEqual(configuredMedia(roots, iso, true), { disk: true, iso: true, incomplete: false })
  assert.deepEqual(configuredMedia(roots, { ...iso, disk_images: ['/vmm/san/archive/vm.raw'] }, false),
    { disk: true, iso: true, incomplete: false })
  for (const stores of [[current, former, other], [current, { ...former, cluster_id: 'else' }]]) {
    assert(!configuredMedia(volumeReferences(selected, cluster, stores, [selected]).roots, iso, false).iso)
  }
  for (const iso_image of ['', '/vmm/san/old-extra/file.iso', '/vmm/san/old/../file.iso', null])
    assert(!configuredMedia(roots, { disk_images: [], iso_image }, false).iso)
})

test('unreadable disk slots flag partial results without discarding disk or ISO references', () => {
  const roots = new Set(['/vmm/san/archive'])
  const disk = '/vmm/san/archive/data.raw'
  const other = '/vmm/san/else/data.raw'
  for (const bad of [null, 42, ' ', 'dir/path', '/vmm/san/archive', '/vmm/san/archive//file', '/vmm/san/archive/../file']) {
    assert.deepEqual(configuredMedia(roots, { disk_images: [disk, bad, other], iso_image: disk + '.iso' }, false),
      { disk: true, iso: true, incomplete: true })
    assert.deepEqual(configuredMedia(roots, { disk_images: [other, bad, ''] }, false),
      { disk: false, iso: false, incomplete: true })
  }
  assert.deepEqual(configuredMedia(roots, { disk_images: ['', other, '/local/image.raw'], iso_image: '' }, false),
    { disk: false, iso: false, incomplete: false })
})

test('remove-host conflicts require the exact volume, node and response shape', () => {
  const registration = { error: 'CoreSAN volume or host registration changed. Refresh the cluster inventory.' }
  const check = (body, status = 409) => removalReceipt(status, body, uuid, 'n1')
  assert.equal(check(registration), 'registration')
  assert.equal(check({ ...registration, code: null }), 'unknown')
  for (const code of ['coresan_replicas_pending', 'coresan_ftt_insufficient', 'coresan_no_replicas', 'coresan_removal_incomplete']) {
    const body = { code, node_id: 'n1', volume_id: uuid, error: 'independent of wording' }
    assert.equal(check(body), code)
    for (const key of Object.keys(body)) {
      const partial = { ...body }
      delete partial[key]
      assert.equal(check(partial), 'unknown')
    }
    for (const change of [{ code: 'other' }, { node_id: 'n2' }, { volume_id: uuid.toUpperCase() },
      { error: ' ' }, { error: 1 }, { success: true }, { replicas_removed: 1 }])
      assert.equal(check({ ...body, ...change }), 'unknown')
    for (const status of [200, 400, 502]) assert.equal(check(body, status), 'unknown')
  }
})

test('remove-host success requires positive confirmed replica removals', () => {
  const check = body => removalReceipt(200, body, uuid, 'n1')
  const ok = { node_id: 'n1', volume_id: uuid, success: true, replicas_removed: 2, message: 'done' }
  assert.equal(check(ok), 2)
  for (const replicas_removed of [0, -1, null, undefined, '2', 1.5, true, NaN, Infinity, Number.MAX_SAFE_INTEGER + 1])
    assert.equal(check({ ...ok, replicas_removed }), 'unknown')
  for (const change of [{ node_id: undefined }, { volume_id: undefined }, { success: false }, { success: 1 }, { success: undefined }, { error: 'failed' },
    { code: 'other' }, { node_id: 'n2' }, { volume_id: null }])
    assert.equal(check({ ...ok, ...change }), 'unknown')
  for (const bad of [null, [], {}, '', { error: 'SAN endpoint returned 409 Conflict' }]) assert.equal(check(bad), 'unknown')
  assert.equal(removalReceipt(409, ok, uuid, 'n1'), 'unknown')
})
