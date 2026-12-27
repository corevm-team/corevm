import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import ts from 'typescript'

async function component(name) {
  const source = readFileSync(new URL('../src/components/' + name + '.ts', import.meta.url), 'utf8')
  const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2023 } })
  return import('data:text/javascript,' + encodeURIComponent(outputText))
}
const { consoleFrames } = await component('consoleFrames')
const { consolePointer } = await component('consolePointer')

test('delayed bitmap cannot replace a newer size or survive a reconnect', async () => {
  const pending = [], closed = [], drawn = [], sizes = []
  globalThis.createImageBitmap = () => new Promise(resolve => pending.push(id => resolve({ id, close: () => closed.push(id) })))
  const canvas = { getContext: () => ({ drawImage: image => drawn.push(image.id), clearRect() {} }) }
  const session = () => consoleFrames(canvas, size => sizes.push(size.w))
  const first = session()
  const old = first.render(new ArrayBuffer(1), 10, 10)
  const fresh = first.render(new ArrayBuffer(1), 20, 20)
  pending[1](2)
  await fresh
  pending[0](1)
  await old
  const late = first.render(new ArrayBuffer(1), 30, 30)
  first.dispose()
  const next = session()
  const current = next.render(new ArrayBuffer(1), 40, 40)
  pending[3](4)
  await current
  pending[2](3)
  await late
  assert.deepEqual(closed, [2, 1, 4, 3])
  assert.deepEqual(drawn, [2, 4])
  assert.deepEqual(sizes, [20, 40])
  assert.equal(canvas.width, 40)
  next.dispose()
})

test('fallback releases each URL once on decode error and teardown', async t => {
  const revoked = []
  let finish
  globalThis.createImageBitmap = async () => { throw Error('unsupported') }
  globalThis.Image = class { decode() { return new Promise(resolve => { finish = resolve }) } }
  t.mock.method(URL, 'revokeObjectURL', url => revoked.push(url))
  let count = 0
  t.mock.method(URL, 'createObjectURL', () => 'blob:' + ++count)
  const frames = consoleFrames({ getContext: () => ({ clearRect() {} }) }, () => {})
  const pending = frames.render(new ArrayBuffer(1), 1, 1)
  await new Promise(resolve => setImmediate(resolve))
  globalThis.Image = class { async decode() { throw Error('bad JPEG') } }
  await frames.render(new ArrayBuffer(1), 1, 1)
  assert.deepEqual(revoked, ['blob:2'])
  frames.dispose()
  assert.deepEqual(revoked, ['blob:2', 'blob:1'])
  finish()
  await pending
  assert.equal(revoked.length, 2)
})

test('pointer ignores closed sockets and releases an outside drag on its original socket', () => {
  globalThis.window = new EventTarget()
  const canvas = Object.assign(new EventTarget(), { width: 100, height: 100,
    getBoundingClientRect: () => ({ left: 0, top: 0, width: 100, height: 100 }) })
  const events = []
  const socket = { readyState: 0, OPEN: 1, send: data => events.push(JSON.parse(data)) }
  const emit = (target, type, buttons) => target.dispatchEvent(Object.assign(new Event(type), {
    buttons, button: 0, clientX: 10, clientY: 20, deltaY: 1 }))
  const detach = consolePointer(canvas, socket)
  emit(canvas, 'mousedown', 1)
  emit(canvas, 'wheel', 0)
  assert.deepEqual(events, [])
  socket.readyState = 1
  emit(canvas, 'mousedown', 1)
  emit(window, 'mouseup', 0)
  emit(canvas, 'wheel', 0)
  assert.deepEqual(events.map(e => [e.type, e.buttons ?? e.delta]), [
    ['mouse_move', 1], ['mouse_rel', 1], ['mouse_move', 0], ['mouse_rel', 0], ['mouse_wheel', 1],
  ])
  emit(canvas, 'mousedown', 1)
  socket.readyState = 3
  events.length = 0
  emit(canvas, 'mousemove', 1)
  emit(canvas, 'wheel', 1)
  detach()
  assert.deepEqual(events, [])
  const stop = consolePointer(canvas, { ...socket, readyState: 1 })
  emit(canvas, 'mouseup', 0)
  emit(canvas, 'mousemove', 1)
  stop()
  assert.deepEqual(events, [{ type: 'mouse_move', x: 10, y: 20, buttons: 0 }])
})

test('guest coordinates include both edges and stay bounded across drag layout changes', () => {
  globalThis.window = new EventTarget()
  const rect = { left: 10, top: 20, width: 400, height: 300 }
  const canvas = Object.assign(new EventTarget(), { width: 800, height: 600, getBoundingClientRect: () => rect })
  const events = []
  const stop = consolePointer(canvas, { readyState: 1, OPEN: 1, send: data => events.push(JSON.parse(data)) })
  function emit(type, clientX, clientY) {
    canvas.dispatchEvent(Object.assign(new Event(type), { clientX, clientY, button: 0, buttons: type === 'mouseup' ? 0 : 1 }))
  }
  emit('mousedown', 10, 20)
  emit('mousemove', 410, 320)
  Object.assign(rect, { left: 40, top: 60, width: 200, height: 150 })
  emit('mousemove', 140, 135)
  emit('mousemove', -10, 321)
  emit('mouseup', 600, -10)
  stop()
  assert.deepEqual(events.filter(e => e.type === 'mouse_move').map(e => [e.x, e.y, e.buttons]), [
    [0, 0, 1], [800, 600, 1], [400, 300, 1], [0, 600, 1], [800, 0, 0],
  ])
})
