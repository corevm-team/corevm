import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import ts from 'typescript'

const source = readFileSync(new URL('../src/components/consoleKeyboard.ts', import.meta.url), 'utf8')
const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2023 } })
const { guestKeyboard } = await import('data:text/javascript,' + encodeURIComponent(outputText))

function connection() {
  const events = []
  const socket = { OPEN: 1, readyState: 1, send: data => events.push(JSON.parse(data)) }
  return { events, socket, keyboard: guestKeyboard(socket) }
}

test('capture forwards Tab and releases held keys once in reverse order on the original connection', () => {
  const first = connection()
  const next = connection()
  first.keyboard.key('Enter', 28, false, false)
  first.keyboard.key('ShiftLeft', 42, true, false)
  first.keyboard.key('Tab', 15, true, false)
  first.keyboard.release()
  first.keyboard.release()
  next.keyboard.key('Tab', 15, true, true)
  next.keyboard.key('Tab', 15, false, false)
  next.keyboard.key('ShiftLeft', 42, false, false)
  assert.deepEqual(first.events, [
    { type: 'key', code: 42, pressed: true }, { type: 'key', code: 15, pressed: true },
    { type: 'key', code: 15, pressed: false }, { type: 'key', code: 42, pressed: false },
  ])
  assert.deepEqual(next.events, [])
})

test('a disconnected console discards pending releases', () => {
  const { keyboard, socket, events } = connection()
  keyboard.key('ControlLeft', 29, true, false)
  socket.readyState = 3
  keyboard.release()
  assert.deepEqual(events, [{ type: 'key', code: 29, pressed: true }])
})
