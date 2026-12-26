import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import ts from 'typescript'

const source = readFileSync(new URL('../src/api/firmwareEvidence.ts', import.meta.url), 'utf8')
const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2023 } })
const { firmwareTarget } = await import('data:text/javascript,' + encodeURIComponent(outputText))

const gap = { code: 'verify_persistent_firmware_state', role: 'target', host_id: 'c' }
test('only explicit, consistent firmware evidence names an HA destination', () => {
  assert.equal(firmwareTarget('a', [gap], [gap]), 'c')
  assert.equal(firmwareTarget('a', [], [gap]), 'c')
  assert.equal(firmwareTarget('a', [gap], [{ ...gap, host_id: 'b' }]), null)
  for (const diff of [{ host_id: null }, { host_id: 'a' }, { host_id: '' }, { role: 'source' }, { slot: 1 }]) {
    assert.equal(firmwareTarget('a', [{ ...gap, ...diff }]), null)
  }
})
test('unrelated target evidence never supplies missing firmware information', () => {
  const other = { ...gap, code: 'atomic_activation' }
  assert.equal(firmwareTarget('a', [other]), undefined)
  assert.equal(firmwareTarget('a', [other, { ...gap, host_id: null }]), null)
})
