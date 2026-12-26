import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import ts from 'typescript'

const source = readFileSync(new URL('../src/api/diskAllocation.ts', import.meta.url), 'utf8')
const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2023 } })
const { allocationFailure, allocationConfirmed } = await import('data:text/javascript,' + encodeURIComponent(outputText))

test('409 distinguishes an existing disk from a renamed or stale volume', () => {
  assert.equal(allocationFailure(409, { error: 'Disk already exists' }), 'exists')
  for (const error of ['Volume name changed', 'CoreSAN volume or host registration changed.', '']) {
    assert.equal(allocationFailure(409, { error }), 'registration')
  }
})

test('gateway and transport failures leave the allocation outcome unknown', () => {
  for (const error of ['Disk already exists', 'Volume name changed', 'Timeout']) {
    assert.equal(allocationFailure(502, { error }), 'unknown')
  }
  assert.equal(allocationFailure(undefined, null), 'unknown')
})

test('allocation must confirm the UUID, relative path and requested capacity', () => {
  const id = 'd3961f91-b279-4ee9-aaae-c3743cb2ffc9'
  const path = 'example/second.raw'
  const valid = { success: true, path: '/vmm/san/' + id + '/' + path, size_bytes: 32 * 1024 ** 3 }
  assert.equal(allocationConfirmed(valid, id, path, 32), true)
  for (const wrong of [null, { ok: true }, { ...valid, success: false }, { ...valid, size_bytes: 1 },
    { ...valid, path: '/vmm/san/archive/' + path }, { ...valid, path: valid.path + '.bak' }]) {
    assert.equal(allocationConfirmed(wrong, id, path, 32), false)
  }
})

test('actual CoreSAN volume size limit is a capacity refusal only with HTTP 400', () => {
  const error = 'Volume size limit exceeded. Max: 4294967296 bytes, used: 3221225472 bytes, requested: 2147483648 bytes'
  assert.equal(allocationFailure(400, { error }), 'capacity')
  assert.equal(allocationFailure(400, error), 'capacity')
  assert.equal(allocationFailure(502, { error }), 'unknown')
})
