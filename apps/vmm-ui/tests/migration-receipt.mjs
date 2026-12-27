import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import ts from 'typescript'

const source = readFileSync(new URL('../src/api/migrationReceipt.ts', import.meta.url), 'utf8')
const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2023 } })
const { migrationConflictMismatch, migrationIdentityMismatch, migrationTaskId, migrationRejection, migrationRefusal, migrationRisk } = await import('data:text/javascript,' + encodeURIComponent(outputText))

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

test('manual and DRS require a clear refusal for the requested VM and destination', () => {
  const refusal = (body, status = 409) => migrationRejection(status, body, 'vm1', 'h1')
  const error = 'Destination unavailable'
  for (const status of [400, 403, 409, 422]) assert.equal(refusal({ error }, status), error)
  assert.equal(refusal({ error, ok: false, vm_id: 'vm1', target_host_id: 'h1' }), error)
  assert.equal(refusal({ error, code: 'inspect_coresan_close_history', vm_id: 'vm1' }), error)
  for (const body of [null, '', {}, [], { error: ' ' }, { error: true }, { error: [error] }])
    assert.equal(refusal(body), undefined)
  for (const extra of [receipt, { ok: true }, { success: true }, { action: 'migration_started' },
    { task_id: 'task' }, { task_id: null }, { task_id: '' }, { vm_id: 'vm10' }, { vm_id: null },
    { target_host_id: 'h10' }, { target_host_id: null }, { migration_type: 'live' }])
    assert.equal(refusal({ error, ...extra }), undefined)
  assert.equal(refusal({ error }, 502), undefined)
})

test('fresh migration check distinguishes an empty journal from failed reads and open handovers', () => {
  const read = (data, status = 200) => migrationRisk(status, data, 'vm1', 'h1')
  assert.equal(read({ error: 'No cold migration for VM' }, 404), undefined)
  for (const status of [undefined, 403, 404, 409, 502]) assert.ok(migrationRisk(status, {}, 'vm1', 'h1'))
  const side = id => ({ host_id: id, error: null, observation: { node: id, vm: 'vm1', writer_handoff_pending: false } })
  const settled = {
    vm_id: 'vm1', migration_type: 'cold', migration_blocked: false, vm_operation_active: false,
    status: 'completed', owner_host_id: 'h1', source: side('h0'), target: side('h1'),
    recovery: { cluster_start_blocked: false, ha_blocked: false, next_checks: [{ code: 'verify_coresan_uds_binding', host_id: 'h1', slot: { disk: 0 } }] },
  }
  assert.equal(read(settled), undefined)
  assert.equal(read({ ...settled, status: 'failed', source: side('h1'), target: side('h0') }), undefined)
  assert.ok(read({ error: 'No cold migration for VM', vm_id: 'other' }, 404))
  for (const change of [{ vm_id: 'vm2' }, { owner_host_id: 'h0' }, { migration_blocked: true },
    { vm_operation_active: true }, { status: 'needs_review' }, { status: 'in_progress' }, { status: 'pending' },
    { source: null }, { source: side('h1') }, { target: side('h2') },
    { target: { ...side('h1'), observation: { ...side('h1').observation, writer_handoff_pending: true } } },
    { recovery: { ...settled.recovery, next_checks: [{ code: 'inspect_coresan_close_history' }] } },
    { recovery: { ...settled.recovery, cluster_start_blocked: true } }]) assert.ok(read({ ...settled, ...change }))
})

test('legacy agents need explicit CoreSAN writer evidence on both hosts', () => {
  const side = (node, pending) => ({ host_id: node, error: null, observation: {
    node, vm: 'vm1', ...(pending === undefined ? {} : { writer_handoff_pending: pending }),
  } })
  const read = (a, b, status = 200, next_checks = []) => migrationRisk(status, {
    vm_id: 'vm1', migration_type: 'cold', migration_blocked: false, vm_operation_active: false,
    status: 'completed', owner_host_id: 'h1', source: side('h0', a), target: side('h1', b),
    recovery: next_checks && { cluster_start_blocked: false, ha_blocked: false, next_checks },
  }, 'vm1', 'h1')
  assert.match(read(undefined, false), /CoreSAN writer evidence.*the source/)
  assert.match(read(undefined, undefined, 200, null), /CoreSAN writer evidence.*both hosts/)
  assert.ok(read(false, false, 200, null))
  assert.match(read(false, null), /CoreSAN writer evidence.*the destination/)
  assert.match(read(undefined, undefined, 200, [{ code: 'missing_writer_handoff_status' }]),
    /both hosts.*agent versions.*writer_handoff_pending = false/)
  assert.match(read('false', false), /invalid on the source/)
  assert.match(read(false, true), /handoff is pending/)
  assert.equal(read(false, false), undefined)
  for (const status of [403, 404]) assert.match(read(undefined, undefined, status), /controller access/)
  assert.equal(migrationRisk(404, { error: 'No cold migration for VM' }, 'vm1', 'h1'), undefined)
})

test('CoreSAN proof guidance requires the exact confirmed migration conflict', () => {
  const error = 'CoreSAN UDS proof and verified target receipt are required for every slot'
  const read = (body, status = 409) => migrationRefusal(status, body, 'v', 't')
  assert(read({ error }).missingProof)
  assert(read({ error, vm_id: 'v', target_host_id: 't' }).missingProof)
  for (const body of [{ error: error + ' ' }, { error: 'Other' }, { error, code: 'inspect_coresan_close_history' }])
    assert.equal(read(body).missingProof, false)
  assert.equal(read({ error }, 403).missingProof, false)
  for (const extra of [{ vm_id: 'other' }, { target_host_id: 'other' }, { ok: true }, { task_id: 'started' }])
    assert.equal(read({ error, ...extra }), undefined)
  assert.equal(read({ error }, 502), undefined)
  assert.equal(migrationRefusal(undefined, undefined, 'v', 't'), undefined)
})

test('manual 409 distinguishes conflicting identities from a legacy or absent reply', () => {
  const request = { vm_id: 'vm0', target_host_id: 'h1' }
  const error = 'CoreSAN UDS proof and verified target receipt are required for every slot'
  for (const body of [undefined, { error }, { error, ...request }])
    assert.equal(migrationIdentityMismatch(body, 'vm0', 'h1'), false)
  for (const change of [{ vm_id: 'vm1' }, { target_host_id: 'h2' }, { vm_id: null }, { target_host_id: '' }]) {
    const body = { error, ...request, ...change }
    assert(migrationIdentityMismatch(body, 'vm0', 'h1'))
    assert.equal(migrationRefusal(409, body, 'vm0', 'h1'), undefined)
  }
})

test('manual and DRS slot proof code requires a complete 409 identity without a start receipt', () => {
  const code = 'coresan_slot_proof_required'
  const ids = { vm_id: 'v', target_host_id: 't' }
  const legacy = 'CoreSAN UDS proof and verified target receipt are required for every slot'
  const read = (body, status = 409) => migrationRefusal(status, body, 'v', 't')
  const coded = { ...ids, code, error: 'Nachweise fehlen' }
  assert.equal(read(coded).missingProof, true)
  assert.equal(read({ ...coded, error: legacy }).missingProof, true)
  for (const status of [200, 400, 403, 422, 502]) assert(!read(coded, status)?.missingProof)
  for (const other of [null, '', 'other', 'inspect_coresan_close_history'])
    assert.equal(read({ ...ids, code: other, error: legacy }).missingProof, false)
  for (const partial of [{ vm_id: 'v' }, { target_host_id: 't' }]) {
    assert.equal(read({ ...partial, code, error: legacy }), undefined)
    assert.equal(read({ ...partial, error: legacy }), undefined)
  }
  assert.equal(read({ code, error: legacy }), undefined)
  for (const conflict of [{ vm_id: 'x' }, { target_host_id: 'x' }, { ok: true }, { success: true },
    { action: 'migration_started' }, { task_id: 'new' }, { migration_type: 'live' }])
    assert.equal(read({ ...coded, ...conflict }), undefined)
})

test('manual and DRS distinguish a conflicting 409 from missing confirmation', () => {
  const check = response => migrationConflictMismatch(response, 'vm0', 'h1')
  const ids = { vm_id: 'vm0', target_host_id: 'h1' }
  assert.equal(check(undefined), false)
  for (const data of [null, {}, ids]) assert.equal(check({ status: 409, data }), false)
  for (const data of [{ ...ids, vm_id: 'vm1' }, { ...ids, target_host_id: 'h2' }]) {
    assert.equal(check({ status: 409, data }), true)
    assert.equal(check({ status: 503, data }), false)
  }
})
