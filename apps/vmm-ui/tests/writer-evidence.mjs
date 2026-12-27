import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import ts from 'typescript'

const source = readFileSync(new URL('../src/api/writerEvidence.ts', import.meta.url), 'utf8')
const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2023 } })
const { writerScope, writerState, targetStartStatus, pendingWriter, missingWriter } = await import('data:text/javascript,' + encodeURIComponent(outputText))

test('stopped, installed and locally possible are separate from writer evidence', () => {
  assert.equal(writerState(true, 'blocked', [pendingWriter]), 'pending')
  assert.equal(writerState(true, 'fenced', []), 'pending')
  assert.equal(writerState(false, 'possible', []), 'clear')
  assert.equal(writerState(undefined, 'possible', []), 'unreported')
  assert.equal(writerState(undefined, 'possible', [missingWriter]), 'unknown')
  for (const [pending, local, codes] of [[true, 'possible', []], [false, 'blocked', []], [false, 'possible', [pendingWriter]],
    [false, 'possible', [missingWriter]], ['false', 'possible', []], [undefined, 'unknown', [pendingWriter, missingWriter]]]) {
    assert.equal(writerState(pending, local, codes), 'inconsistent')
  }
})

test('writer and ordered slot evidence are scoped to one side with no guessed disk', () => {
  for (const code of [pendingWriter, missingWriter, 'verify_source_fence_slots', 'missing_source_fence_slots',
    'verify_target_install_slots', 'missing_target_install_slots', 'verify_target_checkpoint_binding']) {
    assert.equal(writerScope(code, 'a', undefined, 'a', 'b'), !code.includes('target'))
    assert.equal(writerScope(code, 'b', undefined, 'a', 'b'), !code.includes('source'))
    assert.equal(writerScope(code, null, undefined, 'a', 'b'), false)
    assert.equal(writerScope(code, 'c', undefined, 'a', 'b'), false)
    assert.equal(writerScope(code, 'b', { disk: 0 }, 'a', 'b'), false)
  }
  assert(writerScope('compare_checkpoint_slot_order', null, undefined, 'a', 'b'))
})

test('target_start requires an explicit controller verdict and a matching observation', () => {
  assert.equal(targetStartStatus('unconfirmed', true, true, true), 'unconfirmed')
  assert.equal(targetStartStatus('definition_missing', true, false, true), 'definition_missing')
  for (const absent of [null, undefined]) {
    assert.equal(targetStartStatus(absent, true, true, true), 'unknown')
    assert.equal(targetStartStatus(absent, true, false), 'unknown')
    assert.equal(targetStartStatus(absent, true), 'unknown')
  }
  assert.equal(targetStartStatus('definition_missing', true, true), 'inconsistent')
  assert.equal(targetStartStatus('unconfirmed', true, false, true), 'inconsistent')
  assert.equal(targetStartStatus('unconfirmed', true, true, false), 'inconsistent')
  assert.equal(targetStartStatus('unconfirmed', false, true, true), 'inconsistent')
  assert.equal(targetStartStatus('unexpected', true), 'inconsistent')
  for (const code of ['verify_target_definition', 'verify_target_runtime']) {
    assert.equal(writerScope(code, 'a', undefined, 'a', 'b'), false)
    assert.equal(writerScope(code, 'b', undefined, 'a', 'b'), true)
  }
})

test('destination generation checks are separate from a writer hold and scoped to the target', () => {
  for (const code of ['target_start_generation_changed', 'missing_target_start_generation']) {
    assert(writerScope(code, 'b', undefined, 'a', 'b'))
    assert(!writerScope(code, 'a', undefined, 'a', 'b'))
    assert(!writerScope(code, 'b', { disk: 0 }, 'a', 'b'))
  }
  assert.equal(targetStartStatus('unconfirmed', true, true, false, true), 'generation_unconfirmed')
  assert.equal(targetStartStatus('unconfirmed', true, undefined, undefined, true), 'generation_unconfirmed')
  assert.equal(targetStartStatus(null, false, true, false, false), 'unknown')
})

test('source generation checks only identify the source host without a slot', () => {
  for (const code of ['source_start_generation_changed', 'missing_source_start_generation', 'invalid_source_start_generation']) {
    assert(writerScope(code, 'a', undefined, 'a', 'b'))
    assert(!writerScope(code, 'b', undefined, 'a', 'b'))
    assert(!writerScope(code, null, undefined, 'a', 'b'))
    assert(!writerScope(code, 'a', { disk: 0 }, 'a', 'b'))
  }
})
