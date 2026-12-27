// node --test tests/volume-scope.mjs
import assert from 'node:assert/strict'
import test from 'node:test'
import axios from 'axios'
import ts from 'typescript'
import { readFileSync } from 'node:fs'

// Use the project's TypeScript compiler even on Node builds without native TS support.
const source = readFileSync(new URL('../src/api/coreSan.ts', import.meta.url), 'utf8')
const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2023 } })
const { adminVolumeUrl, volumeQuery, matchRegisteredVolumes, coldBlocker } = await import('data:text/javascript,' + encodeURIComponent(outputText))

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
