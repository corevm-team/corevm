// One-way exporter for explicitly selected CoreVM threads. The HTTP process
// only reads the projection, never the Codex control socket or chat history.
const fs = require('node:fs')
const path = require('node:path')
const WS = require('ws')
const root = path.resolve(__dirname, '../../dist/test-live')
const ids = JSON.parse(fs.readFileSync(path.join(root, 'threads.json')))
const socket = new WS('ws+unix://' + (process.env.CODEX_SOCKET ||
  path.join(process.env.HOME, '.codex/app-server-control/app-server-control.sock')) + ':/')
const pending = new Map(), messages = new Map()
let seq = 0
function request(method, params) {
  return new Promise((resolve, reject) => {
    const id = ++seq
    const timeout = setTimeout(() => { pending.delete(id); reject(Error('timeout')) }, 10000)
    pending.set(id, response => {
      clearTimeout(timeout)
      pending.delete(id)
      if (response.error) reject(Error(method))
      else resolve(response.result)
    })
    socket.send(JSON.stringify({id, method, params}))
  })
}
socket.on('message', data => {
  const reply = JSON.parse(data)
  pending.get(reply.id)?.(reply)
})
socket.on('close', () => process.exit(1))
function clean(text) {
  return text.replace(/\[([^\]]+)\]\([^)]+\)/g, '$1')
    .replace(/```[\s\S]*?(```|$)/g, '…').replace(/\*\*/g, '')
    .replace(/https?:\/\/\S+|\/home\/\S+|[\w-]{32,}/gi, '…')
    .split('\n').filter(line => !/password|passwort|bearer|token|secret|api.key|credential|zugangsdaten/i.test(line))
    .join(' ').trim().slice(0, 900)
}
async function collect(threadId) {
  const {thread} = await request('thread/read', {threadId, includeTurns:false})
  const name = thread.name
  if (!name?.startsWith('CoreVM - ')) return
  const {data} = await request('thread/items/list', {threadId, limit:80, sortDirection:'desc', deferImages:true})
  for (const {item, startedAtMs} of data) {
    if (item.type !== 'agentMessage' || !['commentary','final_answer'].includes(item.phase)) continue
    const text = clean(item.text)
    const time = item.startedAtMs || startedAtMs
    if (text && time) messages.set(item.id, {name, time, text})
  }
  return {name, status:thread.status.type}
}
async function poll() {
  const agents = []
  for (const id of ids) {
    try {
      const row = await collect(id)
      if (row) agents.push(row)
    } catch { console.warn('Thread status unavailable') }
  }
  const sorted = [...messages.entries()].sort((a,b) => b[1].time-a[1].time)
  for (const [id] of sorted.slice(150)) messages.delete(id)
  if (agents.length) {
    const tmp = path.join(root,'agents.tmp')
    fs.writeFileSync(tmp, JSON.stringify({agents, messages:sorted.slice(0,150).map(x=>x[1])}))
    fs.renameSync(tmp, path.join(root,'agents.json'))
  }
  setTimeout(poll, 4500)
}
socket.on('open', async () => {
  await request('initialize', {clientInfo:{name:'corevm_test_viewer',version:'1.0'},capabilities:{experimentalApi:true}})
  socket.send(JSON.stringify({method:'initialized'}))
  await poll()
})
