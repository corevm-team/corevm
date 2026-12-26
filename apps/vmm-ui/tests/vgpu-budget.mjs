import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import ts from 'typescript'

const source = readFileSync(new URL('../src/api/vgpuBudget.ts', import.meta.url), 'utf8')
const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2023 } })
const { planRequest, planBalance, checkedPlan, GiB } = await import('data:text/javascript,' + encodeURIComponent(outputText))

const bdf = '0000:01:00.0'
const a = { key: 0, vm: 'a', time: '35', memory: '2', unit: 'GiB' }
const b = { key: 1, vm: 'b', time: '47', memory: '1536', unit: 'MiB' }
test('CoreVM planning uses no manufacturer profile and converts the two units separately', () => {
  assert.deepEqual(planRequest(bdf, [a, b]), { mode: 'corevm_vgpu', bdf, assignments: [
    { vm_id: 'a', time_percent: 35, vram_bytes: 2 * GiB },
    { vm_id: 'b', time_percent: 47, vram_bytes: 1.5 * GiB },
  ] })
  assert.equal(planRequest(bdf, [{ ...a, memory: '1,25' }]).assignments[0].vram_bytes, 1.25 * GiB)
})
test('invalid plans and duplicate VM IDs cannot be sent', () => {
  for (const diff of [{ vm: ' ' }, { vm: ' a ' }, { time: '101' }, { time: '0' }, { time: '0.5' },
    { memory: '0' }, { memory: '-1' }, { memory: '1e100' }]) assert.equal(planRequest(bdf, [a, { ...b, ...diff }]), undefined)
  const rows = Array.from({ length: 32 }, (_, i) => ({ ...a, vm: 'vm-' + i }))
  assert.equal(planRequest(bdf, rows).assignments.length, 32)
  assert.equal(planRequest(bdf, [...rows, a]), undefined)
  assert.equal(planRequest(bdf, []), undefined)
})
test('multi-VM overbooking reaches the planner and preserves both blockers', () => {
  const { assignments } = planRequest(bdf, [a, { ...b, time: '80', memory: '32', unit: 'GiB' }])
  const report = { planning_only: true, blockers: ['TimeOverbooked', 'VramOverbooked'], total_time_percent: 115, total_vram_bytes: 34 * GiB }
  assert.equal(checkedPlan(report, assignments), report)
  assert.throws(() => checkedPlan({ ...report, blockers: [] }, assignments))
  assert.throws(() => checkedPlan({ ...report, planning_only: false }, assignments))
  assert.throws(() => checkedPlan({ ...report, total_vram_bytes: -1 }, assignments))
})

test('CVG1 minimum per VM and stale totals even for blocked plans', () => {
  const request = bytes => planRequest(bdf, [{ ...a, memory: String(bytes / (1024 ** 2)), unit: 'MiB' }])
  assert.equal(request(32799), undefined)
  const { assignments } = request(32800)
  assert.equal(assignments[0].vram_bytes, 32800)
  assert.throws(() => checkedPlan({ planning_only: true, blockers: ['VramUnknown'],
    total_time_percent: 36, total_vram_bytes: 32800 }, assignments))
})

test('switching plan capacity preserves all requests and separates time and memory limits', () => {
  const rows = [a, { ...b, memory: '7168' }]
  const first = planRequest(bdf, rows)
  const other = planRequest('0000:02:00.0', rows)
  assert.deepEqual(first.assignments, other.assignments)
  assert.deepEqual(planBalance(first.assignments, 16 * GiB), { time: 18, memory: 7 * GiB })
  assert.deepEqual(planBalance(other.assignments, 8 * GiB), { time: 18, memory: -GiB })
  const over = planRequest(other.bdf, [a, { ...rows[1], time: '75' }])
  assert.deepEqual(planBalance(over.assignments, 8 * GiB), { time: -10, memory: -GiB })
  assert.deepEqual(planBalance(over.assignments, 16 * GiB), { time: -10, memory: 7 * GiB })
  assert.deepEqual(planBalance(over.assignments, null), { time: -10, memory: null })
  assert.equal(over.assignments[1].time_percent, 75)
  assert.equal(over.assignments[1].vram_bytes, 7 * GiB)
})
