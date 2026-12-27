import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import ts from 'typescript'

const source = readFileSync(new URL('../src/api/migrationReceipt.ts', import.meta.url), 'utf8')
const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2023 } })
const { migrationTaskId } = await import('data:text/javascript,' + encodeURIComponent(outputText))

const receipt = { ok: true, action: 'migration_started', migration_type: 'cold', task_id: '87f83f0d-e8f8-4972-9add-52dac807f936' }
for (const mode of ['manual', 'drs']) {
  const read = data => migrationTaskId(data, mode, 'vm1', 'h1')
  test(mode + ' accepts matching receipts and rejects mismatched or invalid identities', () => {
    assert.equal(read(receipt), receipt.task_id)
    assert.equal(read({ ...receipt, vm_id: 'vm1', target_host_id: 'h1' }), receipt.task_id)
    for (const [field, other] of [['vm_id', 'vm10'], ['target_host_id', 'h10']]) {
      for (const value of [other, '', null, undefined, 1]) {
        assert.equal(read({ ...receipt, [field]: value }), undefined)
      }
    }
  })
  test(mode + ' rejects unsuitable task links and conflicting error fields', () => {
    assert.equal(read({ ...receipt, task_id: 'move-1' }), 'move-1')
    for (const task_id of [undefined, null, 2, {}, [], '', ' ', ' id', 'id ', 'a b', 'a\nb', '.', '..', 'a/b', 'a\\b', '%2e', '?x', '#x', '\ud800']) {
      assert.equal(read({ ...receipt, task_id }), undefined)
    }
    for (const error of ['rejected', '', false, null, undefined, {}]) {
      assert.equal(read({ ...receipt, error }), undefined)
    }
    for (const invalid of [null, [], {}, true, 'ok', Object.create(receipt)]) assert.equal(read(invalid), undefined)
  })
  test(mode + ' validates explicit success markers even for legacy responses', () => {
    for (const [key, wrong] of [['ok', false], ['action', 'queued'], ['migration_type', 'live']]) {
      const partial = { ...receipt }
      delete partial[key]
      assert.equal(read(partial), mode === 'manual' ? receipt.task_id : undefined)
      for (const value of [wrong, undefined, null, '', 1]) {
        assert.equal(read({ ...receipt, [key]: value }), undefined)
      }
    }
    assert.equal(read({ task_id: 'older-task' }), mode === 'manual' ? 'older-task' : undefined)
  })
}
