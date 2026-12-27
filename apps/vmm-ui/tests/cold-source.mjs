import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import ts from 'typescript'

const source = readFileSync(new URL('../src/api/coldSource.ts', import.meta.url), 'utf8')
const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2023 } })
const { stoppedSource, migrationSelection, sourceIdentity } = await import('data:text/javascript,' + encodeURIComponent(outputText))

const vm = { id: 'm', host_id: 'a', cluster_id: 'one', state: 'stopped', config: { disk_images: ['/vmm/san/archive/vm.raw'] } }

test('only stopped inventory with a complete source identity can reach preflight', () => {
  assert(stoppedSource(vm))
  for (const state of ['running', 'paused', 'unknown', 'starting', 'stopping', '', null, undefined])
    assert(!stoppedSource({ ...vm, state }))
  for (const change of [{ id: '' }, { host_id: null }, { cluster_id: ' ' }, { host_id: 1 }])
    assert(!stoppedSource({ ...vm, ...change }))
})

test('source changes invalidate the dialog and different selections invalidate approval', () => {
  const original = migrationSelection(vm, 'b')
  for (const change of [{ id: 'm2' }, { state: 'paused' }, { host_id: 'c' }, { cluster_id: 'two' },
    { updated_at: 'later' }, { vm_start_id: 'other' }]) {
    assert.notEqual(sourceIdentity(vm), sourceIdentity({ ...vm, ...change }))
    assert.notEqual(original, migrationSelection({ ...vm, ...change }, 'b'))
  }
  assert.notEqual(original, migrationSelection(vm, 'c'))
  assert.notEqual(original, migrationSelection({ ...vm, config: { ...vm.config, iso_image: '/vmm/san/archive/a.iso' } }, 'b'))
})
