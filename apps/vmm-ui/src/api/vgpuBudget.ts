export const maxAssignments = 32
export const GiB = 1024 ** 3
// CVG1 broker REQUIRED_BYTES: two RGBA frames plus control data.
const minimumBytes = 2 * 64 * 64 * 4 + 32
export interface PlanRow {
  key: number
  vm: string
  time: string
  memory: string
  unit: 'GiB' | 'MiB'
}
export interface Assignment {
  vm_id: string
  time_percent: number
  vram_bytes: number
}

function parseMemory(memory: string, unit: PlanRow['unit']) {
  const amount = Number(memory.replace(',', '.'))
  const bytes = Math.round(amount * (unit === 'GiB' ? GiB : 1024 ** 2))
  const error = !/^\d*([.,]\d+)?$/.test(memory) || !Number.isSafeInteger(bytes) || bytes <= 0
    ? 'Enter a positive memory amount in the selected unit.'
    : bytes < minimumBytes ? 'Use at least 32,800 bytes per VM. Try 1 MiB or more.' : ''
  return { amount, bytes, error }
}

export function changeMemoryUnit(row: PlanRow, unit: PlanRow['unit']): PlanRow {
  if (unit === row.unit) return row
  if (row.memory === '') return { ...row, unit }
  const { amount, error } = parseMemory(row.memory, row.unit)
  if (error) return row
  // Scaling by a power of two preserves the binary value exactly. Keep the
  // shortest round-tripping decimal and round to whole bytes only at submission.
  const converted = String(unit === 'MiB' ? amount * 1024 : amount / 1024)
  return { ...row, unit, memory: row.memory.includes(',') ? converted.replace('.', ',') : converted }
}

export function assignmentRows(rows: PlanRow[]) {
  const ids = rows.map(row => row.vm.trim())
  return rows.map(({ time, memory, unit }, i) => {
    const vm_id = ids[i]
    const time_percent = Number(time)
    const { bytes: vram_bytes, error: memoryError } = parseMemory(memory, unit)
    const errors = {
      vm: !vm_id || /\p{Cc}/u.test(vm_id) ? 'Enter a VM ID.'
        : ids.indexOf(vm_id) !== ids.lastIndexOf(vm_id) ? 'Use each VM ID only once.' : '',
      time: !/^\d+$/.test(time) || time_percent < 1 || time_percent > 100 ? 'Use a whole time percentage from 1 to 100.' : '',
      memory: memoryError,
    }
    return { assignment: { vm_id, time_percent, vram_bytes }, errors }
  })
}

// Highlight the first crossing of each ceiling in input order. A valid but
// overbooked proposal remains eligible for the controller's planning check.
export function budgetCrossings(parsed: ReturnType<typeof assignmentRows>, capacity: number | null) {
  let time = 100
  let memory = capacity && capacity > 0 && Number.isSafeInteger(capacity) ? capacity : NaN
  const first = { time: -1, memory: -1 }
  parsed.forEach(({ assignment, errors }, index) => {
    time -= errors.time ? NaN : assignment.time_percent
    memory -= errors.memory ? NaN : assignment.vram_bytes
    if (time < 0 && first.time < 0) first.time = index
    if (memory < 0 && first.memory < 0) first.memory = index
  })
  return first
}

export function planRequest(bdf: string, rows: PlanRow[]) {
  if (!rows.length || rows.length > maxAssignments) return
  const parsed = assignmentRows(rows)
  if (parsed.some(item => Object.values(item.errors).some(Boolean))) return
  const assignments = parsed.map(item => item.assignment)
  return { mode: 'corevm_vgpu', bdf, assignments }
}

// Differences against the planning ceilings only. No live reservation data
// is available from the diagnostics endpoint.
export function planBalance(assignments: Assignment[], capacity: number | null) {
  const total = assignments.reduce((sum, item) => sum + item.vram_bytes, 0)
  return {
    time: 100 - assignments.reduce((sum, item) => sum + item.time_percent, 0),
    memory: capacity !== null && Number.isSafeInteger(capacity) && capacity > 0 && Number.isSafeInteger(total)
      ? capacity - total : null,
  }
}

export interface PlanResult {
  planning_only: true
  blockers: string[]
  total_time_percent: number
  total_vram_bytes: number
}

export function checkedPlan(result: PlanResult, assignments: Assignment[]): PlanResult {
  if (result?.planning_only !== true || !Array.isArray(result.blockers) ||
    !result.blockers.every(code => typeof code === 'string' && code.trim()) ||
    ![result.total_time_percent, result.total_vram_bytes].every(n => Number.isSafeInteger(n) && n >= 0)) {
    throw Error('Invalid planner response')
  }
  if ((!result.blockers.length && result.total_time_percent > 100) ||
    result.total_time_percent !== assignments.reduce((sum, item) => sum + item.time_percent, 0) ||
    result.total_vram_bytes !== assignments.reduce((sum, item) => sum + item.vram_bytes, 0)) {
    throw Error('Inconsistent planner response')
  }
  return result
}
