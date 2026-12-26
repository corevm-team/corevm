import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import ts from 'typescript'

function moduleUrl(name, dependencies = {}) {
  const source = readFileSync(new URL('../src/api/' + name + '.ts', import.meta.url), 'utf8')
  const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2023 } })
  return 'data:text/javascript,' + encodeURIComponent(outputText.replace(/from '([^']+)'/g,
    (_, id) => 'from ' + JSON.stringify(dependencies[id] ?? import.meta.resolve(id))))
}
const { startFailure, UnconfirmedStart } = await import(moduleUrl('startFailure', { './writerEvidence': moduleUrl('writerEvidence') }))
const failure = (status, error) => ({ isAxiosError: true, response: { status, data: { error } } })

test('explicit native rejection is reported directly and through the controller', () => {
  for (const reason of ['VM start rejected: DeviceUnavailable', 'VM failed to start: runtime stopped', 'Failed to spawn VM thread: unavailable']) {
    const direct = startFailure(failure(500, reason))
    assert.match(direct, /^Native start failed\. This request did not start the VM\./)
    assert.equal(startFailure(failure(502, JSON.stringify({ error: reason }))), direct)
    assert(direct.includes(reason))
  }
})
test('missing agent confirmation never becomes an explicit rejection', () => {
  for (const error of [{ isAxiosError: true }, new UnconfirmedStart(), failure(502, 'Invalid response: no content'),
    failure(502, 'Connection failed: timeout'), failure(500, 'VM thread exited before confirming startup')]) {
    assert.match(startFailure(error), /^Start unconfirmed\./)
  }
})
