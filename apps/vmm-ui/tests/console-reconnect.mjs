import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import ts from 'typescript'

const source = readFileSync(new URL('../src/components/consoleReconnect.ts', import.meta.url), 'utf8')
const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2023 } })
const { consoleReconnect } = await import('data:text/javascript,' + encodeURIComponent(outputText))

function fixture(t) {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  let now = 0
  t.mock.method(performance, 'now', () => now)
  globalThis.window = new EventTarget()
  const state = { token: 'test', online: true, opens: 0, closes: 0, probes: 0, status: 503 }
  Object.defineProperty(globalThis, 'localStorage', { configurable: true, value: { getItem: () => state.token } })
  Object.defineProperty(globalThis, 'navigator', { configurable: true, value: { get onLine() { return state.online } } })
  globalThis.fetch = async (_, { signal }) => {
    state.probes++
    state.signal = signal
    return state.pending ?? { status: state.status }
  }
  const session = consoleReconnect(state.token, value => { state.view = value }, () => state.opens++, () => state.closes++)
  t.after(session.dispose)
  session.start()
  return { session, state, tick(ms) { now += ms; t.mock.timers.tick(ms) }, network(online) {
    state.online = online
    window.dispatchEvent(new Event(online ? 'online' : 'offline'))
  } }
}
const settle = () => new Promise(resolve => setImmediate(resolve))

test('short-lived upgrades back off to 30 seconds, stable connection resets the delay', async t => {
  const { session, state, tick } = fixture(t)
  for (const delay of [2, 4, 8, 16, 30, 30, 30, 30, 30]) {
    const before = state.opens
    session.opened()
    session.disconnected()
    await settle()
    assert.equal(state.view, delay)
    tick(delay * 1000 - 1)
    assert.equal(state.opens, before)
    tick(1)
    assert.equal(state.opens, before + 1)
  }
  session.opened()
  tick(30000)
  session.disconnected()
  await settle()
  assert.equal(state.view, 2)
  session.retryNow()
  session.retryNow()
  tick(30000)
  assert.equal(state.opens, 11)
})

test('offline cancels the timer, a pair of online events starts only one check, 401 stops retries', async t => {
  const { state, session, network, tick } = fixture(t)
  session.disconnected()
  await settle()
  network(false)
  session.retryNow()
  tick(180000)
  assert.equal(state.view, 'offline')
  assert.equal(state.opens, 1)
  assert.equal(state.probes, 1)
  state.status = 401
  network(true)
  network(true)
  await settle()
  assert.equal(state.view, 'expired')
  network(false)
  network(true)
  session.retryNow()
  tick(180000)
  assert.equal(state.probes, 2)
  assert.equal(state.opens, 1)
})

for (const reason of ['user change', 'navigation']) {
  test(reason + ' cancels in-flight auth and ignores a late answer', async t => {
    const { state, session, network, tick } = fixture(t)
    let finish
    state.pending = new Promise(resolve => { finish = resolve })
    session.disconnected()
    if (reason === 'navigation') session.dispose()
    else {
      state.token = 'other'
      window.dispatchEvent(new Event('storage'))
      assert.equal(state.view, 'changed')
    }
    assert(state.signal.aborted)
    finish({ status: 200 })
    await settle()
    network(true)
    tick(180000)
    assert.equal(state.opens, 1)
    assert.equal(state.probes, 1)
  })
}

test('going offline closes the active socket and waits for online before probing', async t => {
  const { state, session, network, tick } = fixture(t)
  session.opened()
  network(false)
  assert.equal(state.closes, 1)
  session.disconnected()
  tick(240000)
  assert.equal(state.probes, 0)
  assert.equal(state.opens, 1)
  network(true)
  await settle()
  assert.equal(state.probes, 1)
  assert.equal(state.opens, 2)
  state.token = 'new session'
  window.dispatchEvent(new Event('storage'))
  assert.equal(state.closes, 2)
  session.disconnected()
  tick(240000)
  assert.equal(state.view, 'changed')
  assert.equal(state.probes, 1)
  assert.equal(state.opens, 2)
})
