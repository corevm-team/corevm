import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import ts from 'typescript'

const source = readFileSync(new URL('../src/api/stopEvidence.ts', import.meta.url), 'utf8')
const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2023 } })
const { closeHold, readCheckpoint, updateHolds } = await import('data:text/javascript,' + encodeURIComponent(outputText))

const gap = { code: 'verify_coresan_flush_and_close', role: 'source', host_id: 'node-a' }
test('process-wide hold names only a unique explicit source', () => {
  assert.equal(closeHold([], undefined), undefined)
  assert.equal(closeHold([{ code: 'host_fence', host_id: 'node-a' }]), undefined)
  assert.deepEqual(closeHold([gap], [gap]), { source: 'node-a' })
  for (const diff of [{ host_id: null }, { host_id: '' }, { host_id: ' ' }, { role: 'target' }, { slot: 1 }]) {
    assert.deepEqual(closeHold([{ ...gap, ...diff }]), { source: null })
  }
  assert.deepEqual(closeHold([gap], [{ ...gap, host_id: 'node-b' }]), { source: null })
  assert.deepEqual(closeHold([{ ...gap, host_id: null }, { code: 'host_fence', host_id: 'node-a' }]), { source: null })
})

const journal = [{ step: 'stop_intent', seq: 8 }]
const accepted = [...journal, { step: 'stop_accepted', seq: 9 }]
const cp = { checkpoint_id: '32a0f410-b66b-40cb-82ac-5495aabc05cf', stop_seq: 8,
  target_prepared: false, source_closed: false, target_verified: false }

test('each confirmation requires prior acknowledgements and the matching journal entry', () => {
  for (let mask = 0; mask < 8; mask++) {
    const current = { ...cp, target_prepared: !!(mask & 1), source_closed: !!(mask & 2), target_verified: !!(mask & 4) }
    assert.equal(readCheckpoint(current, journal), [0, 1, 3].includes(mask) ? current : null)
    assert.equal(readCheckpoint(current, accepted), mask === 7 ? current : null)
  }
})

test('old responses stay readable and corrupt checkpoint evidence is never confirmed', () => {
  for (const old of [undefined, null]) assert.equal(readCheckpoint(old, journal), undefined)
  for (const diff of [{ stop_seq: 9 }, { checkpoint_id: '' }, { target_prepared: 'false' }, { source_closed: 0 }]) {
    assert.equal(readCheckpoint({ ...cp, ...diff }, journal), null)
  }
  assert.equal(readCheckpoint(cp, undefined), null)
  assert.equal(readCheckpoint(cp, []), null)
})

test('HA review and migration close survive independent updates in either order', () => {
  for (const [first, second] of [['close', 'review'], ['review', 'close']]) {
    const initial = updateHolds(undefined, { [first]: true })
    const both = updateHolds(initial, { [second]: true })
    assert.deepEqual(both, { close: true, review: true })
    assert.deepEqual(updateHolds(both, { close: undefined, review: undefined }), both)
    const one = updateHolds(both, { [first]: false })
    assert.equal(one[first], false)
    assert.equal(one[second], true)
    assert.deepEqual(updateHolds(one, { [second]: false }), { close: false, review: false })
  }
})
