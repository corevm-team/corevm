import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import ts from 'typescript'

const urls = new Map()
for (const name of ['coreSan', 'cpuProfile', 'firmwareEvidence', 'stopEvidence', 'haPlacement', 'haEvidence']) {
  const source = readFileSync(new URL('../src/api/' + name + '.ts', import.meta.url), 'utf8')
  const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2023 } })
  const code = outputText.replace(/from '\.\/(\w+)'/g, (_, dependency) => 'from ' + JSON.stringify(urls.get(dependency)))
  urls.set(name, 'data:text/javascript,' + encodeURIComponent(code))
}
const { currentTarget, cvgSource, placementKey } = await import(urls.get('haPlacement'))
const { evidence, taskSelection, mirrorSummary, drsStatus, verifiedCloseClear, restartPending, activationPending, ramReviewPhase, activationReason } = await import(urls.get('haEvidence'))
const gap = { code: 'verify_cvg1_quiescence', role: 'source', host_id: 'a' }
const target = { code: 'atomic_activation', role: 'target', host_id: 'c' }
const host = { id: 'c', status: 'online', cluster_id: 'production' }
test('CVG1 requires a matching source without a slot, never inferred from old data', () => {
  assert(evidence([gap]))
  assert.equal(cvgSource('a', [], [gap]), 'a')
  assert.equal(cvgSource('a', [target]), undefined)
  for (const diff of [{ slot: 0 }, { role: 'target' }, { host_id: null }, { host_id: 'b' }, { host_id: ' a' }]) {
    assert.equal(cvgSource('a', [gap], [{ ...gap, ...diff }]), null)
  }
  assert(!evidence([{ ...gap, slot: 0 }]))
  assert(!evidence([{ ...gap, role: 'target' }]))
  assert.equal(cvgSource('b', [gap]), null)
})
test('unavailable or conflicting destinations override old firmware, rejection and slot references', () => {
  const unavailable = { role: 'target', code: 'target_unavailable', host_id: null }
  assert(evidence([unavailable]))
  assert(!evidence([{ ...unavailable, host_id: 'c' }]))
  assert.equal(currentTarget([host], [gap, target]), 'c')
  for (const other of [unavailable, { ...target, host_id: 'b' }, { ...target, host_id: null },
    { ...target, code: 'receipt_verify', slot: 1, host_id: null }]) {
    assert.equal(currentTarget([host], [other], [target]), null)
  }
  assert.equal(currentTarget([host], [gap]), undefined)
})
test('maintenance changes placement identity without reacting to sort order or CPU readings', () => {
  const source = { ...host, id: 'a' }
  const key = placementKey([host, source])
  assert.equal(key, placementKey([source, { ...host, cpu_usage_pct: 75 }]))
  for (const diff of [{ status: 'maintenance' }, { maintenance_mode: true }, { status: 'offline' }]) {
    const changed = { ...host, ...diff }
    assert.notEqual(key, placementKey([changed, source]))
    assert.equal(currentTarget([changed], [target]), null)
  }
})
test('task destination is historical and never taken from an old name or confirmation', () => {
  const task = { source_host: 'a', target_host: 'c', target_hostname: 'old-name', confirmed: true,
    missing_evidence_at_selection: [gap, target] }
  assert.deepEqual(taskSelection(JSON.stringify(task)), { target: 'c', gaps: [gap, target] })
  for (const target_host of [undefined, null, 'a', 'b', ' c']) {
    assert.equal(taskSelection(JSON.stringify({ ...task, target_host })), undefined)
  }
  assert.equal(taskSelection('{"target_host":"b",' + JSON.stringify(task).slice(1)), undefined)
})

test('a removed or replaced destination cannot be restored by a late policy response', () => {
  const snapshot = [gap, target]
  assert.equal(currentTarget([host], snapshot), 'c')
  for (const inventory of [[], [{ ...host, id: 'other' }], [host, host], [{ ...host, status: 'maintenance' }],
    [{ ...host, maintenance_mode: true }], [{ ...host, status: 'offline' }]]) {
    assert.notEqual(placementKey(inventory), placementKey([host]))
    assert.equal(currentTarget(inventory, snapshot), null)
  }
})

test('old heartbeats, historical quorum and a visible target never attest current mirroring', () => {
  const quorum = { code: 'quorum', role: 'cluster' }
  const gaps = [quorum, target]
  for (const last_heartbeat of [null, '2000-01-01', '2026-04-04']) {
    assert.equal(currentTarget([{ ...host, last_heartbeat }], gaps), 'c')
    const report = { mode: 'ram_mirror', quorum: true, confirmed: true, cluster_ha_enabled: true,
      host_monitoring: true, recovery_needs_review: true, missing_evidence: gaps,
      ram_mirror: { available: false, blockers: ['No current CoreSAN quorum certificate'], missing_evidence: gaps } }
    assert.deepEqual(mirrorSummary(report), { policy: 'Configured', availability: 'Unavailable', quorumMissing: true })
    assert.deepEqual(mirrorSummary({ ...report, mode: 'off', missing_evidence: [] }),
      { policy: 'Disabled', availability: 'Unavailable', quorumMissing: true })
    assert.equal(mirrorSummary({ ...report, ram_mirror: { ...report.ram_mirror, available: true } }).availability,
      'Conflicting reports')
  }
})
test('explicit availability describes prerequisites independently of policy and never a live generation', () => {
  const report = { mode: 'off', missing_evidence: [], ram_mirror: { available: true, blockers: [], missing_evidence: [] } }
  assert.deepEqual(mirrorSummary(report), { policy: 'Disabled', availability: 'Available according to controller', quorumMissing: false })
  assert.equal(mirrorSummary({ mode: 'restart', missing_evidence: [] }).availability, 'Unknown')
  assert.equal(mirrorSummary({ mode: 'ram_mirror', ram_mirror: { available: true } }).availability, 'Unknown')
  assert.equal(mirrorSummary({ ...report, missing_evidence: [{ code: 'quorum', role: 'target', host_id: 'c' }] }).quorumMissing, false)
})

test('a disconnected agent invalidates the candidate even before the online flag changes', () => {
  const agent = { ...host, connection_state: 'disconnected' }
  assert.notEqual(placementKey([agent]), placementKey([host]))
  assert.equal(currentTarget([agent], [target]), null)
})

test('DRS checks exact VM identity, HA review and both independent CLOSE evidence lists', () => {
  const close = { code: 'verify_coresan_flush_and_close', role: 'source', host_id: 'a' }
  const base = { vm_id: 'vm0', mode: 'off', recovery_needs_review: false, blockers: ['CLOSE'],
    missing_evidence: [], ram_mirror: { missing_evidence: [] } }
  const check = changes => drsStatus('vm0', { ...base, ...changes })
  const clear = { complete: true, review: false, close: false }
  assert.deepEqual(check({}), clear)
  assert.deepEqual(check({ recovery_needs_review: true }), { ...clear, review: true })
  assert.deepEqual(check({ missing_evidence: [close] }), { ...clear, close: true })
  assert.deepEqual(check({ recovery_needs_review: true, ram_mirror: { missing_evidence: [close] } }),
    { complete: true, review: true, close: true })
  for (const vm_id of [undefined, 'vm0 ', 'vm00', 'VM0']) {
    assert.deepEqual(check({ vm_id, recovery_needs_review: true, missing_evidence: [close] }), { ...clear, complete: false })
  }
  for (const bad of [{ missing_evidence: null }, { ram_mirror: {} }, { recovery_needs_review: 'false' }]) {
    assert.equal(check(bad).complete, false)
  }
  assert.deepEqual(check({ missing_evidence: [close], ram_mirror: null }), { complete: false, close: true, review: false })
})

test('CLOSE history requires the exact DRS VM and a VM-wide check without host or slot', async () => {
  const { closeHistory, drsCloseConflict } = await import(urls.get('stopEvidence'))
  const code = 'inspect_coresan_close_history'
  const response = { vm_id: 'vm0', code }
  assert(drsCloseConflict('vm0', 409, response))
  for (const data of [{ code }, { ...response, vm_id: 'vm00' }, { ...response, code: 'other' }, null]) {
    assert(!drsCloseConflict('vm0', 409, data))
  }
  assert(!drsCloseConflict('vm0', 502, response))
  const check = { code, host_id: null }
  const recovery = { close_blocker: 'Earlier journal unreadable', cluster_start_blocked: true, next_checks: [check] }
  assert.equal(closeHistory(recovery), true)
  assert.equal(closeHistory(undefined), false)
  assert.equal(closeHistory({ close_blocker: null, next_checks: [] }), false)
  for (const changes of [{ close_blocker: null }, { cluster_start_blocked: false }, { next_checks: [] },
    { next_checks: [check, check] }, { next_checks: [{ code, host_id: 'h0' }] }, { next_checks: [{ ...check, slot: 'iso' }] }]) {
    assert.equal(closeHistory({ ...recovery, ...changes }), null)
  }
})

test('CPU snapshot binds exact VM, both endpoints and canonical start, negative verdicts only', async () => {
  const { cpuFinding, cpuProfilePath, cpuFailure } = await import(urls.get('cpuProfile'))
  const start = 'a0b1c2d3-1111-4333-8111-0123456789ab'
  const other = 'a0b1c2d3-1111-4333-8111-0123456789ac'
  const ids = { vm: 'vm 1', source: 'a & b', target: 'b+2' }
  const bound = { ...ids, start }
  const body = { vm_id: ids.vm, source_host_id: ids.source, target_host_id: ids.target, vm_start_id: start,
    cpu_profile: 'unavailable', error: 'Controller explanation' }
  const url = '/api/vms/vm%201/migration/cpu-profile?source_host_id=a+%26+b&target_host_id=b%2B2'
  assert.equal(cpuProfilePath(ids), url)
  assert.equal(cpuProfilePath(bound), url + '&vm_start_id=' + start)
  assert.equal(cpuFinding(ids, 200, body).start, start)
  for (const [cpu_profile, message] of [['unavailable', /No verified source/], ['source_only', /Comparison pending/],
    ['incompatible', /incompatible/]]) {
    assert.match(cpuFinding(bound, 200, { ...body, cpu_profile }).message, message)
  }
  for (const changes of [{ vm_id: 'vm 10' }, { source_host_id: 'a' }, { target_host_id: 'b' },
    { vm_start_id: undefined }, { vm_start_id: start.toUpperCase() }, { vm_start_id: other },
    { vm_start_id: '00000000-0000-0000-0000-000000000000' }, { cpu_profile: 'compatible' },
    { cpu_profile: 'toString' }, { error: '  ' }]) {
    assert.equal(cpuFinding(bound, 200, { ...body, ...changes }), undefined)
  }
  for (const status of [201, 204, 400, 403, 404, 409, 422, 503]) {
    assert.equal(cpuFinding(bound, status, body), undefined)
    assert.doesNotMatch(cpuFailure(status), /incompatible/)
  }
})

test('retiring a remembered CLOSE hold requires complete current evidence for the same VM', () => {
  const base = { vm_id: 'vm0', recovery_needs_review: false, missing_evidence: [], ram_mirror: { missing_evidence: [] } }
  const close = { code: 'verify_coresan_flush_and_close', role: 'source', host_id: 'a' }
  assert.equal(verifiedCloseClear('vm0', base), true)
  for (const change of [{ error: 'failed' }, { vm_id: 'vm01' }, { recovery_needs_review: true },
    { missing_evidence: [close] }, { ram_mirror: { missing_evidence: [close] } },
    { missing_evidence: null }, { ram_mirror: {} }])
    assert.equal(verifiedCloseClear('vm0', { ...base, ...change }), false)
})

test('unconfirmed restart is cluster-scoped and independent of CLOSE and destination evidence', () => {
  const restart = { code: 'unresolved_restart_reservation', role: 'cluster' }
  const close = { code: 'verify_coresan_flush_and_close', role: 'source', host_id: 'a' }
  assert(evidence([restart]))
  assert(restartPending([], [restart]))
  assert(restartPending([restart], []))
  assert.equal(currentTarget([host], [restart, close]), undefined)
  assert.equal(currentTarget([host], [restart, close, target]), 'c')
  for (const change of [{ role: 'source' }, { host_id: 'c' }, { slot: 0 }]) {
    const invalid = [{ ...restart, ...change }]
    assert(!evidence(invalid))
    assert(!restartPending(invalid))
  }
  const report = { vm_id: 'vm0', recovery_needs_review: false, missing_evidence: [close], ram_mirror: { missing_evidence: [restart] } }
  assert.deepEqual(drsStatus('vm0', report), { complete: true, review: true, close: true })
  assert.equal(drsStatus('vm01', report).review, false)
  assert(!verifiedCloseClear('vm0', { ...report, missing_evidence: [] }))
})

test('controller activation blocker remains independent of the restart reservation', () => {
  const restart = 'Restart reservation unresolved. Verify the activation and storage ownership before retrying.'
  const activation = 'HA writer transition or activation uncertain. Verify both hosts and storage ownership before retrying.'
  assert(activationPending({ blockers: [restart, activation] }))
  assert(activationPending({ blockers: [activation] }))
  assert(!activationPending({ blockers: [restart] }))
  assert(!activationPending({ ram_mirror: { blockers: [activation] } }))
  assert(!activationPending({ blockers: activation }))
})

test('activation_review supplements both historical blockers and cannot cancel other holds', () => {
  const release = 'HA activation uncertain. Verify both hosts and storage ownership before retrying.'
  const wider = 'HA writer transition or activation uncertain. Verify both hosts and storage ownership before retrying.'
  const base = { vm_id: 'vm0', recovery_needs_review: false, missing_evidence: [], ram_mirror: { missing_evidence: [] } }
  for (const extra of [{ activation_review: true }, { blockers: [release] },
    { activation_review: false, blockers: [wider] }, { activation_review: 'false', blockers: [release] },
    { activation_review: true, blockers: [release, wider] }]) {
    const report = { ...base, ...extra }
    assert(activationPending(report))
    assert(drsStatus('vm0', report).review)
    assert(!drsStatus('vm1', report).review)
  }
  assert(!activationPending({ activation_review: 'true' }))
  assert(!drsStatus('vm0', { ...base, activation_review: null }).complete)
  assert(drsStatus('vm0', { ...base, activation_review: false, recovery_needs_review: true }).review)
  assert(drsStatus('vm0', { ...base, activation_review: false,
    missing_evidence: [{ code: 'unresolved_restart_reservation', role: 'cluster' }] }).review)
})

test('RAM journal phase requires a matching VM and active activation review', () => {
  const report = { vm_id: 'vm0', activation_review: true }
  for (const phase of ['before_resume', 'activation_sent']) {
    const current = { ...report, ram_review_phase: phase }
    assert.equal(ramReviewPhase('vm0', current), phase)
    assert.equal(ramReviewPhase('vm1', current), undefined)
    for (const flag of [false, undefined, 'true', null])
      assert.equal(ramReviewPhase('vm0', { ...current, activation_review: flag }), undefined)
  }
  for (const phase of [undefined, null, 'sent', 'activation_sent ', ['before_resume']]) {
    const current = { ...report, ram_review_phase: phase }
    assert.equal(ramReviewPhase('vm0', current), undefined)
    assert(activationPending(current))
  }
  assert(activationReason('RAM recovery stopped before resume. Verify writer ownership.'))
  assert(activationReason('RAM resume may have reached the target. Check the target before retrying.'))
  assert(!activationReason('RAM recovery stopped before resume. Check another issue.'))
})

test('partial and conflicting RAM reviews keep both hosts under review without a phase', () => {
  const before = 'RAM recovery stopped before resume. Verify writer ownership.'
  const sent = 'RAM resume may have reached the target. Check the target before retrying.'
  const base = { vm_id: 'vm0', recovery_needs_review: false, missing_evidence: [],
    ram_mirror: { available: true, blockers: [], missing_evidence: [] } }
  for (const extra of [
    { blockers: [before] }, { blockers: [sent], activation_review: false },
    { ram_review_phase: 'activation_sent' },
    { activation_review: true, ram_review_phase: 'before_resume', blockers: [before] },
    { activation_review: true, recovery_needs_review: true, ram_review_phase: 'activation_sent', blockers: [before] },
    { activation_review: true, recovery_needs_review: true, ram_review_phase: 'before_resume', blockers: [before, sent] },
  ]) {
    const report = { ...base, ...extra }
    assert(activationPending(report))
    assert(drsStatus('vm0', report).review)
    assert.equal(ramReviewPhase('vm0', report), undefined)
    assert.equal(mirrorSummary(report).availability, 'Conflicting reports')
  }
  assert(!activationPending({ ...base, ram_review_phase: 'future' }))
})
