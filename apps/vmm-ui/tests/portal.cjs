const {chromium}=require('playwright')
const assert=require('node:assert/strict')
// The return path is part of the read-only volume fixture.
if (process.argv.includes('--host-guide-back') && !process.argv.includes('--volume-return')) process.argv.push('--volume-return')
const GiB=1024**3
const vms=['billing-db','gateway','build-runner','qa-linux','mail','backup'].map((name,i)=>({name,id:'vm'+i,guest_os:'Debian 12',cpu_cores:i+2,ram_mb:4096,cluster_id:'c1',host_id:'h'+i%2,resource_group_id:i%2+1,state:i%3?'running':'stopped',created_at:'2026-04-04'}))
const hosts=['berlin-01','berlin-02'].map((hostname,i)=>({hostname,id:'h'+i,address:'10.0.4.'+(12+i),cluster_id:'c1',cpu_usage_pct:23,cpu_cores:16,cpu_threads:32,total_ram_mb:65536,free_ram_mb:24576,version:'1.0',vm_count:3,status:'online'}))
const datasets={
'hosts':hosts,clusters:[{id:'c1',name:'Production',host_count:2}],vms,
'resource-groups':[{id:1,name:'Finance',vm_count:3},{id:2,name:'Test',vm_count:3}],
'system/stats':{total_hosts:2,online_hosts:2,total_vms:6,running_vms:4,stopped_vms:2,total_ram_mb:131072,used_ram_mb:65536,total_disk_bytes:512*GiB,used_disk_bytes:128*GiB},
'network/stats':{total_rx_bytes:7845612},
'storage/datastores':[{id:'ds1',name:'Archive',store_type:'coresan',mount_source:'coresan://d3961f91-b279-4ee9-aaae-c3743cb2ffc9',mount_path:'/vmm/san/archive',total_bytes:512*GiB,free_bytes:312*GiB,host_mounts:[{host_id:'h0',hostname:'berlin-01',mounted:true}],status:'online',cluster_id:'c1'}],
'storage/pools':[{name:'Local pool',pool_type:'local',path:'/mnt/volumes',id:1,total_bytes:512*GiB,free_bytes:312*GiB}],
'storage/images':[{name:'billing-db.qcow2',vm_id:'vm0',vm_name:'billing-db',id:1,format:'qcow2',size_bytes:80*GiB}],
'storage/stats':{total_bytes:512*GiB,free_bytes:312*GiB,used_bytes:200*GiB,vm_disk_bytes:80*GiB,total_pools:1,online_pools:1,total_images:1},
tasks:['running','failed','completed'].map((status,i)=>({id:String(i),task_type:'vm.migrate',target_type:'vm',target_id:'vm'+i,status,progress_pct:46,created_at:'2026-05-01 11:15:00',error:i===1?'Host offline':null})),
}

const origin = 'http://portal.test'
const noMigration = [{ error: 'No cold migration for VM' }, 404]
const policy = {
  vm_id: 'vm0', mode: 'off', recovery_needs_review: false, cluster_ha_enabled: true, host_monitoring: true,
  blockers: [], ram_mirror: { available: false, blockers: ['Missing storage proof'] },
}

// All network requests are intercepted. No real credentials or running guests.
async function expandClusterInventory(page) {
  const tree = page.locator('aside button[title="Berlin"]')
  await tree.waitFor()
  if (await tree.getAttribute('aria-expanded') === 'false') await tree.press('Enter')
}

async function readerDisks(page, de) {
  const main = page.locator('main')
  const help = main.locator('#ha-reader-help')
  await help.waitFor()
  assert.equal(await main.locator('#ha-heading').getAttribute('aria-describedby'), 'ha-reader-help')
  assert.equal(await help.getAttribute('lang'), de ? 'de' : 'en')
  assert.match(await help.innerText(), de
    ? /HA-Prüfung benötigt Administratorrechte für Cluster- und Speicherdaten.*Datenträgerliste.*Pfade dieser VM.*schreibgeschützt.*keine Startfreigabe/
    : /HA checks require administrator access to cluster and storage data.*disk list.*disk paths.*read-only.*cannot confirm permission to start/)
  const link = main.getByRole('link', { name: de ? 'Angeschlossene Datenträger prüfen' : 'Review attached disks', exact: true })
  assert.equal(await main.locator('a[href$="?tab=storage"]').count(), 1)
  assert.equal(await link.getAttribute('href'), '/vms/vm0?tab=storage')
  assert.equal(await link.getAttribute('lang'), de ? 'de' : 'en')
  return link
}

async function taskHaLink(page, vm, review) {
  const de = await page.evaluate(() => navigator.language.startsWith('de'))
  const name = review ? (de ? 'HA-Aktivierung prüfen' : 'Review HA activation') : (de ? 'HA prüfen' : 'Review HA')
  return page.locator('main').getByRole('link', { name: name + ' · VM ' + vm, exact: true })
}

async function journalTitle(page) {
  return await page.evaluate(() => navigator.language.startsWith('de'))
    ? 'Das Migrationsprotokoll fehlt oder ist widersprüchlich. Die Übergabe ist ungeklärt.'
    : 'Migration journal unavailable or inconsistent. Handover is unverified.'
}

async function migrationNotice(page, vm = 'vm0', target = 'h1') {
  const de = await page.evaluate(() => navigator.language.startsWith('de'))
  const message = de
    ? `Migration für VM ${vm} von Host h0 zu Host ${target} unbestätigt. Prüfen Sie beide Hosts. Keine Kopie starten und die Migration nicht wiederholen.`
    : `Migration of VM ${vm} from host h0 to host ${target} is unconfirmed. Check both hosts. Do not start either copy or retry migration.`
  const warning = page.getByRole('alert').filter({ has: page.getByText(message, { exact: true }) })
  const review = warning.getByRole('link', { name: de ? 'Unbestätigte Migration prüfen' : 'Review unconfirmed migration', exact: true })
  return { warning, review }
}

async function exercise(page, mode) {
  const { width } = page.viewportSize()
  const cluster = mode === 'cluster'
  const gpuKey = cluster ? 'hosts/h0/gpus' : 'system/gpus'
  const gpuPath = cluster ? '/cluster/hosts/h0' : '/'
  const gpuRequests = []
  const diagnoses = []
  const protectionRequests = []
  const errors = []
  const writes = []
  const storagePosts = []
  const button = name => page.getByRole('button', { name, exact: true })
  const visit = async path => {
    await page.goto(origin + path)
    await page.locator('header').getByText('alex').waitFor({ state: 'attached' })
    const viewport = await page.evaluate(() => [innerWidth, matchMedia('(min-width: 1024px)').matches])
    assert.deepEqual(viewport, [width, width >= 1024], mode + ' ' + path + ' layout viewport')
    if (width < 1024) await button('Open navigation').waitFor({ state: 'visible' })
    else assert.equal(await button('Open navigation').count(), 0)
    if (cluster) await page.locator('aside a[href="/operations/tasks"]').waitFor({ state: 'attached' })
  }
  let role = 'admin'
  const overrides = new Map()
  const setupPosts = []
  const setupResponses = []
  let reviewAfterStart
  let failTasks = false
  let empty = false
  page.on('pageerror', e => errors.push(e.message))
  page.setDefaultTimeout(10000)
  await page.addInitScript(checkSignIn => {
    if (!checkSignIn || location.pathname !== '/login') localStorage.setItem('vmm_token', 'local-test')
  }, process.argv.includes('--console-auth'))
  await page.route('**/*', async route => {
    const req = route.request()
    const { pathname, hostname } = new URL(req.url())
    if (hostname === 'plain.example' && pathname === '/api/system/info' && req.url().startsWith('http://plain.example:9444/')) {
      return route.fulfill({ json: {}, headers: { 'Access-Control-Allow-Origin': origin } })
    }
    if (hostname !== 'portal.test') return route.abort()
    if (!pathname.startsWith('/api/')) {
      const file = pathname.startsWith('/assets/') || pathname.startsWith('/icons/os/') ? pathname : '/index.html'
      return route.fulfill({ path: 'dist' + file })
    }
    const key = pathname.slice(5)
    const readOnly = (process.argv.includes('--migration') && process.argv.includes('--disk-link')) || ['--ha-task-links', '--migration-task-changed', '--migration-task-return', '--dual-active', '--journal-help', '--receipt-loss', '--ha-task-return', '--ha-readonly-disks', '--ha-ram-phase', '--ha-task-switch', '--migration-proof-code', '--drs-proof-code', '--volume-return', '--volume-slots', '--migration-proof-ids', '--volume-refresh', '--drs-proof-ids', '--volume-iso', '--volume-progress', '--drs-proof', '--drs-lost', '--ha-disks', '--migration-proof', '--volume-alias', '--cold-source', '--cold-guidance', '--source-generation', '--ha-activation-compat', '--ha-activation', '--start-generation', '--console-retry', '--console-auth', '--console-fullscreen', '--console-session', '--console-keys', '--lazy-console', '--vgpu-first-error', '--ha-restart', '--close-refresh', '--close-history', '--migration-session', '--migration-hold', '--migration-identity', '--migration-review', '--migration-lost', '--san-recheck', '--san-stop', '--san-write', '--san-delete', '--san-paths', '--picker-retry', '--vm-confirm', '--receipt-race', '--task-revoked', '--task-return', '--start-receipt', '--quorum-tasks', '--cpu-timeout', '--cpu-profile', '--cpu-route', '--ram-help', '--disk-host-loss'].some(flag => process.argv.includes(flag))
    const diskFixture = req.method() === 'POST' && key.endsWith('/allocate-disk') && overrides.has(key)
    if (req.method() !== 'GET' && (readOnly || (process.argv.includes('--disk-fields') && !diskFixture))) {
      writes.push([req.method(), key])
      return route.abort()
    }
    if (key.startsWith('san/volumes') && page.url().includes('/storage/coresan')) {
      const params = new URL(req.url()).searchParams
      if (!params.get('cluster_id') || params.has('volume_name')) errors.push('Invalid admin scope ' + key)
    }
    const respond = (json, status = 200, headers) => route.fulfill({ status, json, headers })
    if (key.endsWith('/ha') || key.endsWith('/maintenance') || key.endsWith('/activate')) {
      protectionRequests.push([role, key, req.method(), req.postData() ? req.postDataJSON() : null])
      if (req.method() !== 'GET' && overrides.has(key + ':write')) return respond(...overrides.get(key + ':write'))
    }
    if (key.endsWith('/migration/status')) diagnoses.push([role, key, req.method()])
    if (key.includes('/gpus')) gpuRequests.push([key, req.method()])
    if ((key === gpuKey + '/check' || key === 'hosts/h1/gpus/check') && req.method() === 'POST') {
      if (overrides.has(key)) return respond(...await overrides.get(key))
      return respond({ blockers: ['NoProfiles', 'ComputeGuaranteeMissing', 'VramGuaranteeMissing', 'GuestAssignmentUnavailable'] })
    }
    if (req.method() === 'POST' && ['clusters', 'hosts'].includes(key) && setupResponses.length) {
      // Only record non-secret destinations. Never log the entire request.
      const { name, address, cluster_id } = req.postDataJSON()
      setupPosts.push(key === 'hosts' ? [key, address, cluster_id] : [key, name])
      const next = setupResponses.shift()
      if (next === 'disconnect') return route.abort('connectionfailed')
      return respond(...next)
    }
    if (req.method() !== 'GET') {
      if (['storage/datastores', 'storage/wizard/setup'].includes(key) && req.method() === 'POST') {
        storagePosts.push([key, req.postDataJSON()])
        return respond(...overrides.get(key + ':post'))
      }
      if (diskFixture) {
        storagePosts.push([key, req.method(), Object.fromEntries(new URL(req.url()).searchParams), req.postDataJSON()])
        return respond(...overrides.get(key))
      }
      if (overrides.has('vm-write') && (key === 'vms' || key === 'vms/vm0')) {
        const body = req.postDataJSON()
        storagePosts.push([key, req.method(), body.cluster_id, (body.config || body).disk_images])
        return respond({ error: 'Controller reply for verified images' }, 409)
      }
      if (key === 'vms/vm0/start' && overrides.has('managed-start')) {
        storagePosts.push([key, req.method()])
        return respond(...overrides.get('managed-start'))
      }
      writes.push(key)
      if (req.method() === 'POST' && key === 'drs/1/apply' && overrides.has(key + ':write')) {
        return respond(...await overrides.get(key + ':write'))
      }
      if (key === 'vms/vm0/migrate') {
        assert.deepEqual(req.postDataJSON(), { target_host_id: 'h1' })
        if (reviewAfterStart) overrides.set('vms/vm0/migration/status', [reviewAfterStart])
        return respond({ task_id: 'older-task', migration_type: 'cold' })
      }
      if (key === 'vms/vm0/ha') {
        assert.deepEqual(req.postDataJSON(), { mode: 'restart' })
        return respond({ vm_id: 'vm0', requested_mode: 'restart', mode: 'off', blockers: ['Disk inventory missing'],
          missing_evidence: [{ code: 'disk_inventory', role: 'source', host_id: 'h0' }] }, 409)
      }
      return respond({ error: 'Test action denied' }, 403)
    }
    if (key === 'san/volumes' && overrides.has('san/volumes:c1')) {
      const cid = new URL(req.url()).searchParams.get('cluster_id')
      if (!cid) errors.push('Unscoped volume query')
      if (cid) return respond(...await overrides.get(key + ':' + cid))
    }
    if (overrides.has(key)) return respond(...await overrides.get(key))
    if (key.endsWith('/migration/status')) return respond(...noMigration)
    if (key === 'system/info') return respond({ mode, cluster_name: 'Berlin', version: '1', platform: 'Linux', arch: 'x86', cpu_count: 32 })
    if (key === 'auth/me') return respond({ username: 'alex', role })
    if (key === 'vms/vm0/ha') return respond(policy)
    if (key === 'vms/vm0') {
      const config = { ...vms[0], disk_images: ['/vmm/san/archive/billing.raw'] }
      return respond(cluster ? { vm: vms[0], config } : { ...vms[0], config, disks: [] })
    }
    if (key === 'tasks/0') return respond(datasets.tasks[0])
    if (key === 'tasks/older-task') return respond({ ...datasets.tasks[0], id: 'older-task', status: 'needs_review' })
    if (key === 'tasks/missing') return respond({ error: 'Task not found' }, 404)
    if (key === 'tasks' && failTasks) return respond({}, 503)
    if (key === 'vms' && empty) return respond([])
    return respond(datasets[key] || [])
  })

  if (process.argv.includes('--volume-return') || process.argv.includes('--volume-slots') || process.argv.includes('--volume-refresh') || process.argv.includes('--volume-iso') || process.argv.includes('--volume-alias') || process.argv.includes('--volume-progress')) {
    const current = datasets['storage/datastores'][0]
    const id = current.mount_source.slice('coresan://'.length)
    const former = { ...current, id: 'old', mount_source: 'coresan://' + id.toUpperCase(),
      mount_path: '/vmm/san/former', status: 'offline' }
    const foreign = { ...former, id: 'remote', cluster_id: 'c2' }
    const other = { ...former, id: 'other', mount_source: 'coresan://8557742b-b5f1-4447-b12e-8eb53e4702ab' }
    const volume = { id, name: 'archive', status: 'online', total_bytes: 64 * GiB, free_bytes: 40 * GiB,
      ftt: 0, backend_count: 1, local_raid: 'stripe' }
    const image = { ...datasets['storage/images'][0], id: 'disk', pool_id: former.id, path: 'dir/disk.raw' }
    overrides.set('san/status', [[{ running: true, volumes: [], node_id: 'node1', hostname: 'berlin-01', _host_id: 'h0' }]])
    overrides.set('san/volumes:c1', [[volume]])
    overrides.set('storage/datastores', [[current, former, foreign]])
    overrides.set('vms', [vms.slice(0, 3)])
    overrides.set('storage/images', [[image, { ...image, id: 'second', path: 'other.raw' },
      { ...image, id: 'third', pool_id: foreign.id, vm_id: 'vm2', vm_name: vms[2].name }]])
    for (const vm of vms.slice(0, 3)) {
      overrides.set('vms/' + vm.id, [{ vm, config: { ...vm, disk_images: [
        vm.id === 'vm2' ? '/vmm/san/unrelated/file.raw' : '/vmm/san/former/dir/' + vm.id + '.raw',
      ] } }])
    }
    const open = async () => {
      await visit('/storage/coresan?cluster_id=c1')
      await button('Select volume archive ' + id).press('Enter')
    }
    const section = page.locator('main section').filter({ has: page.getByRole('heading', { name: /^VMs in the disk inventory/ }) }).last()
    const links = section.getByRole('link')
    const check = button('Check VM configurations')
    if (process.argv.includes('--volume-slots')) {
      const bad = section.getByRole('alert').filter({ hasText: 'VM inventory is incomplete' })
      const disk = '/vmm/san/archive/vm.raw'
      const outside = '/vmm/san/other/data.raw'
      overrides.set('storage/images', [[]])
      overrides.set('vms', [[vms[0]]])
      await open()
      await section.getByText(/No linked VM records/).waitFor()
      async function scan(disk_images) {
        overrides.set('vms/vm0', [{ vm: vms[0], config: { ...vms[0], disk_images } }])
        const read = page.waitForRequest(r => r.url().endsWith('/api/vms/vm0'))
        await check.press('Enter')
        await read
        await section.getByText('VM configurations processed · 1 of 1').waitFor()
        await check.and(page.locator(':focus')).waitFor()
      }
      await scan([outside, null, disk])
      await bad.waitFor()
      await section.getByRole('link', { name: 'billing-db · vm0' }).waitFor()
      await checkWidth(page)
      await scan([outside, '/vmm/san/archive//broken', ''])
      await bad.waitFor()
      assert.equal(await links.count(), 0)
      assert.equal(await section.getByText(/No linked VM records/).count(), 0)
      await scan([outside, '', '/vmm/san/other/two.raw'])
      await section.getByText(/No linked VM records/).waitFor()
      assert.equal(await bad.count(), 0)
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'unreadable disk slots, retained match, incomplete empty result and valid unrelated paths')
      return
    }
    if (process.argv.includes('--volume-return') && process.argv.includes('--host-node-id')) {
      role = 'viewer'
      const de = width === 320
      await page.addInitScript(lang => Object.defineProperty(navigator, 'language', { value: lang }), de ? 'de-DE' : 'en-US')
      const card = page.getByRole('region', { name: 'CoreSAN' })
      const report = { ...hosts[0], connection_state: 'connected', last_heartbeat: '2026-02-01 10:00:00',
        san_enabled: true, san_address: '10.0.4.12:7443', san_volumes: 0, san_peers: 0 }
      async function inspect(fields) {
        overrides.set('hosts', [[{ ...report, ...fields }]])
        await visit('/cluster/hosts/h0')
        await card.waitFor()
        await checkWidth(page)
        assert(await card.evaluate(el => el.scrollWidth <= el.clientWidth))
        const text = await card.innerText()
        assert.doesNotMatch(text, /undefined|null|\.\.\.|…/)
        return text
      }
      for (const id of ['n7', 'coresan-' + 'abcdef'.repeat(22) + '-end']) {
        assert.match(await inspect({ san_node_id: id }), /ACTIVE/)
        assert.equal(await card.locator('bdi').innerText(), id)
        await card.getByText(de ? 'Knoten-ID' : 'Node ID', { exact: true }).waitFor()
      }
      for (const id of [undefined, null, '', '   ']) {
        const text = await inspect({ san_node_id: id })
        assert.match(text, de ? /Knoten-ID fehlt.*CoreSAN-Konfiguration/ : /node ID is missing.*CoreSAN configuration/)
        assert.doesNotMatch(text, /ACTIVE/)
      }
      for (const state of [{ status: 'offline' }, { connection_state: 'disconnected' }, { last_heartbeat: null }]) {
        const text = await inspect({ ...state, san_node_id: 'old-node' })
        assert.match(text, de ? /Keine aktuelle Online-Meldung.*Hostverbindung/ : /No current online report.*host connection/)
        assert.doesNotMatch(text, /ACTIVE|old-node|10\.0\.4/)
      }
      assert.match(await inspect({ san_enabled: false, san_node_id: '' }), de ? /keinen aktiven.*vmm-san/ : /not reported.*vmm-san/)
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'CoreSAN node identity requires a connected host report, full ID visible')
      return
    }
    if (process.argv.includes('--volume-return') && process.argv.includes('--volume-escape')) {
      role = 'viewer'
      assert.equal(width, 320)
      const name = 'archive-' + 'production'.repeat(5)
      const selected = { ...volume, name }
      overrides.set('san/volumes:c1', [[{ ...volume, id: other.mount_source.slice('coresan://'.length) }, selected]])
      overrides.set('san/volumes/' + id + '/browse', [[]])
      await page.addInitScript(() => document.addEventListener('DOMContentLoaded', () => {
        document.documentElement.style.fontSize = '200%'
      }, { once: true }))
      await visit('/storage/coresan?cluster_id=c1')
      const select = button('Select volume ' + name + ' ' + id)
      await select.press('Enter')
      await page.locator('#volume-heading:focus').waitFor()
      for (const action of ['Health', 'Allocation Details', 'Browse']) {
        await page.keyboard.press('Tab')
        await button(action).and(page.locator(':focus')).waitFor()
      }
      const opener = await button('Browse').elementHandle()
      await page.keyboard.press('Enter')
      const dialog = page.getByRole('dialog', { name: 'Browse: ' + name, exact: true })
      await dialog.getByText('No files in this volume').waitFor()
      assert.doesNotMatch(await dialog.innerText(), /upload|new folder/i)
      await page.keyboard.press('Escape')
      await dialog.waitFor({ state: 'hidden' })
      assert(await opener.evaluate(el => {
        const rect = el.getBoundingClientRect()
        const area = el.closest('main').getBoundingClientRect()
        return document.activeElement === el && getComputedStyle(document.documentElement).fontSize === '32px' &&
          rect.top >= Math.max(0, area.top) && rect.bottom <= Math.min(innerHeight, area.bottom) &&
          rect.left >= 0 && rect.right <= innerWidth &&
          el.contains(document.elementFromPoint(rect.left + rect.width / 2, rect.top + rect.height / 2))
      }), 'Escape must restore visible focus to the original Browse button')
      await opener.dispose()
      assert.equal(await select.getAttribute('aria-pressed'), 'true')
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'viewer Escape returns to the original Browse button at 200% font size')
      return
    }
    if (process.argv.includes('--volume-return') && process.argv.includes('--volume-race')) {
      role = 'viewer'
      const name = 'archive-' + 'production'.repeat(5)
      const second = { ...volume, id: other.mount_source.slice('coresan://'.length), name }
      const mount_path = '/vmm/san/' + name
      overrides.set('clusters', [[datasets.clusters[0], { ...datasets.clusters[0], id: 'c2' }]])
      overrides.set('hosts', [[hosts[0], { ...hosts[1], cluster_id: 'c2' }]])
      overrides.set('san/status', [[{ running: true, volumes: [], node_id: 'n1', hostname: 'berlin-01', _host_id: 'h0' },
        { running: true, volumes: [], node_id: 'n2', hostname: 'berlin-02', _host_id: 'h1' }]])
      overrides.set('san/volumes:c1', [[{ ...volume, name }]])
      overrides.set('san/volumes:c2', [[second]])
      overrides.set('storage/datastores', [[{ ...current, mount_path }, { ...other, cluster_id: 'c2', mount_path }]])
      const vm = { ...vms[1], cluster_id: 'c2' }
      overrides.set('vms', [[vms[0], vm]])
      overrides.set('vms/vm1', [{ vm, config: { ...vm, disk_images: [mount_path + '/' + image.path] } }])
      overrides.set('storage/images', [[{ ...image, pool_id: current.id },
        { ...image, id: 'second', pool_id: other.id, vm_id: 'vm1', vm_name: vms[1].name }]])
      await visit('/storage/coresan?' + new URLSearchParams({ cluster_id: 'c1', volume: id, name }))
      const old = section.getByRole('link', { name: 'billing-db · vm0', exact: true })
      await old.waitFor()
      // Hold the first cluster's fetch until the second cluster has rendered its own VM.
      let release
      overrides.set('san/volumes:c1', new Promise(resolve => { release = resolve }))
      const firstCluster = req => {
        const url = new URL(req.url())
        return url.pathname === '/api/san/volumes' && url.searchParams.get('cluster_id') === 'c1'
      }
      const started = page.waitForRequest(firstCluster)
      await button('Refresh CoreSAN').press('Enter')
      await started
      await page.getByLabel('CoreSAN cluster', { exact: true }).selectOption('c2')
      const select = button('Select volume ' + name + ' ' + second.id)
      await select.waitFor()
      assert.equal(await old.count(), 0)
      await select.press('Enter')
      const currentLink = section.getByRole('link', { name: 'gateway · vm1', exact: true })
      await currentLink.waitFor()
      assert.equal(await links.count(), 1)
      const response = page.waitForResponse(firstCluster)
      release([[{ ...volume, name }]])
      assert.deepEqual(await (await response).json(), [{ ...volume, name }])
      await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))))
      assert.equal(await select.getAttribute('aria-pressed'), 'true')
      assert.equal(await old.count(), 0)
      assert.equal(await links.count(), 1)
      const href = '/vms/vm1?' + new URLSearchParams({ cluster_id: 'c2', volume: second.id, name })
      assert.equal(await currentLink.getAttribute('href'), href)
      await checkWidth(page)
      await currentLink.press('Enter')
      await page.waitForURL(origin + href)
      await page.locator('#vm-disks:focus').waitFor()
      await page.locator('main').getByText(mount_path + '/' + image.path, { exact: true }).waitFor()
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'late volume refresh cannot restore a VM from another cluster with the same volume name')
      return
    }
    if (process.argv.includes('--volume-return') && process.argv.includes('--reader-folders')) {
      role = 'viewer'
      const de = width === 320
      await page.addInitScript(lang => Object.defineProperty(navigator, 'language', { value: lang }), de ? 'de-DE' : 'en-US')
      const root = 'san/volumes/' + id + '/browse'
      const prefix = 'installation'.repeat(7)
      const parent = prefix + 'A'
      const child = prefix + 'B'
      const folder = name => ({ name, is_dir: true })
      const nested = root + '/' + encodeURIComponent(parent + '/' + child)
      overrides.set(root, [[folder('other'), folder(parent)]])
      overrides.set(root + '/' + parent, [[folder('sibling'), folder(child)]])
      overrides.set(nested, [{}, 503])
      await open()
      await button('Browse').press('Enter')
      const dialog = page.getByRole('dialog')
      const group = dialog.getByRole('group', { name: 'Folder contents' })
      const item = name => group.getByRole('button', { name, exact: true })
      const press = key => page.keyboard.press(key)
      async function focused(el) {
        await el.and(page.locator(':focus')).waitFor()
        assert(await el.evaluate(node => {
          const r = node.getBoundingClientRect()
          return node.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2))
        }), 'Focused folder control is obscured')
      }
      await item(parent).press('Enter')
      await item(child).waitFor()
      await focused(group)
      await press('Tab')
      await focused(item('sibling'))
      await press('Tab')
      await focused(item(child))
      await press('Enter')
      const retry = item(de ? 'Ordner erneut laden' : 'Retry folder')
      await focused(retry)
      assert.equal(await retry.getAttribute('aria-describedby'), await group.getByRole('alert').getAttribute('id'))
      assert.match(await group.getByRole('alert').innerText(), de ? /Ordner nicht lesbar.*CoreSAN/ : /Cannot read this folder.*CoreSAN/)
      await checkWidth(page)
      let finish
      overrides.set(nested, new Promise(resolve => { finish = resolve }))
      await press('Enter')
      await focused(group)
      await group.getByText('Loading...').waitFor()
      finish([[{ name: 'sample.raw', is_dir: false, size_bytes: GiB }]])
      await group.getByText('sample.raw').waitFor()
      await focused(group)
      await press('Shift+Tab')
      await focused(button('Up'))
      await press('Enter')
      await focused(item(child))
      await checkWidth(page)
      await dialog.getByRole('button', { name: '/', exact: true }).press('Enter')
      await focused(item(parent))
      overrides.set(root + '/' + parent, new Promise(resolve => { finish = resolve }))
      await press('Enter')
      await group.getByText('Loading...').waitFor()
      await press('Shift+Tab')
      await focused(button('Up'))
      finish([[folder(child)]])
      await item(child).waitFor()
      await focused(button('Up'))
      assert.equal(await dialog.locator('input').count(), 0)
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'reader folder retry, keyboard Up and breadcrumb restore exact long names')
      return
    }
    if (process.argv.includes('--volume-return') && process.argv.includes('--viewer-volume')) {
      role = 'viewer'
      const name = 'archive-' + 'production'.repeat(5)
      const otherId = other.mount_source.slice('coresan://'.length)
      overrides.set('clusters', [[{ ...datasets.clusters[0], id: 'c2' }, datasets.clusters[0]]])
      overrides.set('san/volumes:c2', [[{ ...volume, id: otherId, name }]])
      overrides.set('san/volumes:c1', [[{ ...volume, name }]])
      const mount_path = '/vmm/san/' + name
      overrides.set('storage/datastores', [[{ ...current, mount_path }, { ...other, cluster_id: 'c2', mount_path }]])
      overrides.set('storage/images', [[{ ...image, pool_id: current.id }]])
      overrides.set('vms/vm0', [{ vm: vms[0], config: { ...vms[0], disk_images: [mount_path + '/' + image.path] } }])
      const scope = new URLSearchParams({ cluster_id: 'c1', volume: id, name })
      const selected = button('Select volume ' + name + ' ' + id)
      const link = section.getByRole('link', { name: 'billing-db · vm0', exact: true })
      await visit('/storage/coresan?cluster_id=c1')
      await selected.press('Enter')
      await link.waitFor()
      assert.equal(await link.getAttribute('href'), '/vms/vm0?' + scope)
      await link.press('Enter')
      const back = page.locator('main').getByRole('link', { name: /Return to CoreSAN/ })
      await back.waitFor()
      assert.equal(await back.getAttribute('href'), '/storage/coresan?' + scope)
      assert((await back.innerText()).includes(name))
      await checkWidth(page)
      await back.press('Enter')
      await page.waitForURL(origin + '/storage/coresan?' + scope)
      const title = page.locator('#volume-heading:focus')
      await title.waitFor()
      assert.equal(await title.innerText(), 'Volume · ' + name)
      assert.equal(await page.getByLabel('CoreSAN cluster', { exact: true }).inputValue(), 'c1')
      assert.equal(await selected.getAttribute('aria-pressed'), 'true')
      assert.equal(await button('Select volume ' + name + ' ' + otherId).count(), 0)
      await link.waitFor()
      assert.equal(await links.count(), 1)
      await checkWidth(page)
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'viewer keyboard return preserves the cluster and volume despite identical long names')
      return
    }
    if (process.argv.includes('--volume-return') && process.argv.includes('--volume-empty')) {
      role = 'viewer'
      const de = width === 320
      await page.addInitScript(lang => Object.defineProperty(navigator, 'language', { value: lang }), de ? 'de-DE' : 'en-US')
      overrides.set('san/volumes:c1', [[{ ...volume, backend_count: 0, ftt: 1 }]])
      const main = page.locator('main')
      await open()
      await main.locator('#volume-heading:focus').waitFor()
      await main.getByText(de ? /meldende Knoten zählt keine Datenträger.*Storage Backends/ : /reporting node counts no disks.*Storage Backends/).waitFor()
      await main.getByText(de ? /FTT=1 benötigt 2 Knoten/ : /FTT=1 requires 2 nodes/).waitFor()
      await main.getByRole('button', { name: /Storage Backends.*0/i }).press('Enter')
      await main.getByText(de ? /Liste kann unvollständig sein/ : /list may be incomplete/).waitFor()
      assert.equal(await main.getByText('No backends configured.').count(), 0)
      assert.doesNotMatch(await main.innerText(), /add (more )?(cluster )?hosts|create a new one|upload/i)
      await checkWidth(page)
      await button('Disks & Nodes').press('Enter')
      await main.getByText(de ? /Nur ein Knoten/ : /Single node. Ask an administrator/).waitFor()
      assert.doesNotMatch(await main.innerText(), /add cluster hosts above/i)
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'empty volume gives viewers read-only storage and redundancy guidance')
      return
    }
    const poolRows = ['node1', 'node2'].map((node_id, index) => ({
      id: '00000000-0000-4000-8000-00000000000' + index, node_id, path: '/' + node_id,
      total_bytes: GiB, free_bytes: GiB, status: 'online', last_check: null, claimed_disk_id: '',
      _host_id: hosts[index].id, _host_name: hosts[index].hostname,
    }))
    const completePool = [poolRows, 200, { 'X-CoreVM-Inventory': 'complete' }]
    if (process.argv.includes('--volume-return') && process.argv.includes('--volume-placement')) {
      role = 'operator'
      const de = width === 320
      await page.addInitScript(lang => Object.defineProperty(navigator, 'language', { value: lang }), de ? 'de-DE' : 'en-US')
      const members = [...hosts, { ...hosts[1], id: 'h2', hostname: 'other', cluster_id: 'c2' },
        { ...hosts[1], id: 'h3', hostname: 'duplicate' }].map((h, i) => ({
          ...h, san_enabled: true, san_node_id: i === 3 ? 'node1' : 'node' + (i + 1), san_address: '10.0.4.' + (10 + i) + ':7443',
        }))
      const reports = members.map(h => ({
        _host_id: h.id, _host_name: h.hostname, running: true, volumes: [], node_id: h.san_node_id,
        address: h.san_address, hostname: h.hostname, uptime_secs: 60, peer_count: 1, available_disks: 0,
        claimed_disks: 2, storage_total_bytes: 64 * GiB, storage_free_bytes: 40 * GiB, benchmark_summary: null,
        quorum_status: 'active', is_leader: h.id === 'h0',
      }))
      overrides.set('hosts', [members])
      overrides.set('san/status', [reports])
      const requests = []
      await page.route(url => url.hostname === 'portal.test' && url.pathname === '/api/san/volumes', route => {
        const req = route.request()
        if (req.method() !== 'POST') return route.fallback()
        requests.push([new URL(req.url()).search, req.postDataJSON()])
        return route.fulfill({ status: 502, json: { error: 'Volume already exists' } })
      })
      await visit('/storage/coresan?cluster_id=c1')
      await button('New Volume').press('Enter')
      const dialog = page.getByRole('dialog', { name: 'Create Volume' })
      await dialog.getByLabel('Volume name').fill('placement')
      const ftt = dialog.getByRole('combobox', { name: de ? 'Tolerierte Knotenausfälle' : 'Host failures to tolerate' })
      const submit = dialog.getByRole('button', { name: /^Create Volume/ })
      assert.equal(await dialog.getByRole('checkbox').count(), 3) // Protocols only
      assert.doesNotMatch(await dialog.innerText(), /always included|berlin-0|Hosts \(/)
      await ftt.focus()
      await page.keyboard.press('ArrowDown')
      await dialog.getByRole('status').filter({ hasText: de ? /FTT=2.*3 Knoten.*2 online gemeldet.*Verteilung/ : /FTT=2.*3 node.*2 reported online.*placement/ }).waitFor()
      assert(await submit.isDisabled())
      assert(await dialog.evaluate(el => el.scrollWidth <= el.clientWidth))
      await checkWidth(page)
      await page.keyboard.press('ArrowUp')
      assert(await submit.isEnabled())
      await submit.press('Enter')
      await dialog.getByRole('alert').waitFor()
      assert.deepEqual(requests, [['?cluster_id=c1', { name: 'placement', max_size_bytes: 10 * GiB,
        ftt: 1, local_raid: 'stripe', access_protocols: ['fuse'], dedup: false }]])
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'CoreSAN placement policy without client-selected targets')
      return
    }
    if (process.argv.includes('--volume-return') && process.argv.includes('--pool-capacity')) {
      role = 'viewer'
      const de = width === 320
      await page.addInitScript(lang => Object.defineProperty(navigator, 'language', { value: lang }), de ? 'de-DE' : 'en-US')
      overrides.set('san/volumes:c1', [[{ ...volume, backend_count: 0, total_bytes: 0, free_bytes: 0 }]])
      const rows = [
        { ...poolRows[0], status: 'offline', claimed_disk_id: 'disk-a', total_bytes: 12 * GiB },
        { ...poolRows[1], claimed_disk_id: '', total_bytes: 16 * GiB },
      ]
      overrides.set('san/volumes/' + id + '/backends', [rows, 200, { 'X-CoreVM-Inventory': 'complete' }])
      await open()
      const main = page.locator('main')
      await main.locator('#volume-heading:focus').waitFor()
      await main.getByText(de ? /meldende Knoten zählt keine Datenträger/ : /reporting node counts no disks/).waitFor()
      await main.getByText(de ? /Nutzbare Kapazität am meldenden Knoten/ : /Usable capacity on the reporting node/).waitFor()
      await main.getByText('0 B', { exact: true }).waitFor()
      const toggle = main.getByRole('button', { name: /Storage Backends.*2/ })
      await toggle.press('Enter')
      await toggle.and(page.locator(':focus')).waitFor()
      for (const [path, reason] of [
        ['/node1', de ? /Nicht online.*Kapazität/ : /Not online.*capacity/],
        ['/node2', de ? /Keine Datenträgerbindung.*Kapazität/ : /No disk claim.*capacity/],
      ]) {
        const row = main.getByText(path, { exact: true }).locator('../..')
        await row.getByText(reason).waitFor()
        assert.doesNotMatch(await row.innerText(), /GB/)
      }
      assert.doesNotMatch(await main.innerText(), /Speicherpools sind leer|storage pools are empty|No backends configured|0 confirmed|0 bestätigt/)
      assert.equal(await main.getByTitle(/^Remove (Host|Backend)$/).count(), 0)
      await checkWidth(page)
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'offline and unclaimed pool entries remain visible without usable capacity')
      return
    }
    if (process.argv.includes('--volume-return') && (process.argv.includes('--backend-status') || process.argv.includes('--add-host-status') || process.argv.includes('--host-guide') || process.argv.includes('--host-guide-back'))) {
      const de = width === 320
      await page.addInitScript(lang => Object.defineProperty(navigator, 'language', { value: lang }), de ? 'de-DE' : 'en-US')
      const nodes = hosts.map((h, i) => ({
        _host_id: h.id, _host_name: h.hostname, running: true, volumes: [], node_id: poolRows[i].node_id,
        address: h.address, hostname: h.hostname, uptime_secs: 60, peer_count: 0, available_disks: 1,
        claimed_disks: 0, storage_total_bytes: 0, storage_free_bytes: 0, benchmark_summary: null,
        quorum_status: 'active', is_leader: !i,
      }))
      const failed = { _host_id: 'h1', _host_name: hosts[1].hostname, running: false, error: 'CoreSAN status unavailable' }
      const remote = { ...failed, _host_id: 'h2', _host_name: 'outside' }
      overrides.set('hosts', [[...hosts.map(h => ({ ...h, san_enabled: true })),
        { ...hosts[0], id: 'h2', hostname: 'outside', cluster_id: 'c2', san_enabled: true },
        { ...hosts[1], id: 'h3', hostname: 'spare', san_enabled: false },
        { ...hosts[1], id: 'h4', hostname: 'alternate', address: '10.0.4.17', san_enabled: false }]])
      overrides.set('san/volumes/' + id + '/backends', completePool)
      const main = page.locator('main')
      const warning = main.getByRole('status').filter({ hasText: de ? /CoreSAN-Zähler für berlin-02.*Refresh CoreSAN/ : /CoreSAN counters for berlin-02.*Refresh CoreSAN/ })
      if (process.argv.includes('--host-guide-back')) {
        role = 'operator'
        const name = de ? 'CoreSAN-Aufnahme prüfen' : 'Check CoreSAN setup'
        const dialog = page.getByRole('dialog', { name })
        const choice = dialog.getByRole('combobox')
        const link = dialog.locator('a[href="/cluster/hosts/h4"]')
        const all = overrides.get('hosts')[0]
        const remaining = all.filter(h => h.id !== 'h4')
        overrides.set('san/status', [[...nodes, remote]])
        overrides.set('clusters', [[datasets.clusters[0], { ...datasets.clusters[0], id: 'c2', name: 'Other' }]])
        for (const entry of ['volume', 'nodes', 'removed']) {
          await open()
          await main.locator('#volume-heading:focus').waitFor()
          const fromNodes = entry === 'nodes'
          if (fromNodes) await button('Disks & Nodes').press('Enter')
          else await main.getByRole('button', { name: /Storage Backends/ }).press('Enter')
          const originUrl = page.url()
          await button(name).press('Enter')
          await dialog.getByRole('button', { name: 'Close dialog' }).and(page.locator(':focus')).waitFor()
          await page.keyboard.press('Tab')
          await page.keyboard.press('ArrowDown')
          await page.keyboard.press('Tab')
          await link.and(page.locator(':focus')).waitFor()
          await page.keyboard.press('Enter')
          await main.getByRole('heading', { name: 'alternate' }).waitFor()
          overrides.set('hosts', [entry === 'removed' ? remaining : [all[1], all[0], ...all.slice(2)]])
          await page.goBack()
          await page.waitForURL(originUrl)
          await main.getByText('CoreSAN', { exact: true }).first().waitFor()
          assert.equal(await page.getByLabel('CoreSAN cluster', { exact: true }).inputValue(), 'c1')
          if (entry === 'removed') {
            await main.getByRole('alert').filter({ hasText: de ? /vorherige Host/ : /previous host/ }).and(page.locator(':focus')).waitFor()
            assert.equal(await dialog.count(), 0)
          } else {
            await link.and(page.locator(':focus')).waitFor()
            assert.equal(await choice.inputValue(), 'h4')
            assert(await link.evaluate(el => {
              const r = el.getBoundingClientRect()
              return r.left >= 0 && r.right <= innerWidth && el.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2))
            }))
            await page.keyboard.press('Escape')
            await button(name).and(page.locator(':focus')).waitFor()
            if (fromNodes) await main.getByText('Participating Nodes').waitFor()
            else await main.getByText('/node2', { exact: true }).waitFor()
          }
          await checkWidth(page)
          overrides.set('hosts', [all])
        }
        overrides.set('hosts', [remaining])
        await visit('/cluster/hosts/h4')
        await main.getByRole('alert').filter({ hasText: /Host not found/ }).waitFor()
        assert.equal(await main.getByRole('heading').count(), 0)
        assert.equal(new URL(page.url()).pathname, '/cluster/hosts/h4')
        assert.deepEqual(writes, [])
        assert.deepEqual(errors, [])
        console.log(width, 'host guide returns to exact host or explains missing selection')
        return
      }
      if (process.argv.includes('--host-guide')) {
        const name = de ? 'CoreSAN-Aufnahme prüfen' : 'Check CoreSAN setup'
        overrides.set('san/status', [[...nodes, remote]])
        for (role of ['viewer', 'operator', 'admin']) {
          await open()
          await main.locator('#volume-heading:focus').waitFor()
          await main.getByRole('button', { name: /Storage Backends/ }).press('Enter')
          await main.getByText('/node2', { exact: true }).waitFor()
          if (role === 'viewer') {
            assert.equal(await button(name).count(), 0)
            await button('Disks & Nodes').press('Enter')
            await main.getByText('Participating Nodes').waitFor()
            assert.equal(await button(name).count(), 0)
            continue
          }
          await button(name).press('Enter')
          const dialog = page.getByRole('dialog', { name })
          await dialog.getByRole('button', { name: 'Close dialog' }).and(page.locator(':focus')).waitFor()
          const help = await dialog.innerText()
          assert.match(help, de ? /vmm-san.*prüfen.*starten/ : /check.*vmm-san.*start/)
          assert.match(help, de ? /Hostmeldung.*ACTIVE.*Knoten-ID/ : /host report.*ACTIVE.*node ID/)
          assert.doesNotMatch(help, /provisioned automatically|san-data|Backend will be created/)
          await page.keyboard.press('Tab')
          await page.keyboard.press('ArrowDown')
          await page.keyboard.press('Tab')
          const link = dialog.getByRole('link', { name: de ? 'Hoststatus prüfen · alternate' : 'Check host status · alternate' })
          await link.and(page.locator(':focus')).waitFor()
          assert.equal(await link.getAttribute('href'), '/cluster/hosts/h4')
          assert(await dialog.evaluate(el => el.scrollWidth <= el.clientWidth))
          await checkWidth(page)
          await page.keyboard.press('Enter')
          await page.waitForURL('**/cluster/hosts/h4')
          await main.getByRole('heading', { name: 'alternate' }).waitFor()
          await main.getByRole('region', { name: 'CoreSAN' }).getByText(de ? 'Nicht bestätigt' : 'Unconfirmed', { exact: true }).waitFor()
          await checkWidth(page)
        }
        assert.deepEqual(writes, [])
        assert.deepEqual(errors, [])
        console.log(width, 'CoreSAN setup guidance links to the selected host without changes')
        return
      }
      if (process.argv.includes('--add-host-status')) {
        const refresh = button('Refresh CoreSAN')
        const dialog = page.getByRole('dialog', { name: de ? 'CoreSAN-Aufnahme prüfen' : 'Check CoreSAN setup' })
        const choice = dialog.getByRole('combobox')
        for (role of ['operator', 'admin']) {
          overrides.set('san/status', [[...nodes, remote]])
          await open()
          await main.locator('#volume-heading:focus').waitFor()
          if (role === 'admin') await button('Disks & Nodes').press('Enter')
          else await main.getByRole('button', { name: /Storage Backends/ }).press('Enter')
          const add = button(de ? 'CoreSAN-Aufnahme prüfen' : 'Check CoreSAN setup')
          // A refresh started before opening the dialog finishes during selection.
          let finish
          overrides.set('san/status', new Promise(resolve => { finish = resolve }))
          const started = page.waitForRequest(req => new URL(req.url()).pathname === '/api/san/status')
          await refresh.press('Enter')
          await started
          await add.press('Enter')
          await dialog.getByRole('button', { name: 'Close dialog' }).and(page.locator(':focus')).waitFor()
          await page.keyboard.press('Tab')
          await choice.and(page.locator(':focus')).waitFor()
          await page.keyboard.press('ArrowDown')
          assert.equal(await choice.inputValue(), 'h4')
          finish([[failed, nodes[0], remote]])
          await warning.waitFor()
          await dialog.waitFor({ state: 'detached' })
          assert.equal(await add.count(), 0)
          await warning.and(page.locator(':focus')).waitFor()
          assert(await warning.evaluate(el => {
            const r = el.getBoundingClientRect()
            return r.left >= 0 && r.right <= innerWidth && r.top >= 0 && r.bottom <= innerHeight &&
              el.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2))
          }))
          await checkWidth(page)
          overrides.set('san/status', [[...nodes, remote]])
          await page.keyboard.press('Tab')
          await refresh.and(page.locator(':focus')).waitFor()
          await page.keyboard.press('Enter')
          await warning.waitFor({ state: 'detached' })
          assert.equal(await dialog.count(), 0, 'old host selection reopened after recovery')
          await refresh.and(page.locator(':focus')).waitFor()
          await add.press('Enter')
          assert.equal(await choice.inputValue(), 'h3')
          await dialog.getByRole('button', { name: 'Close dialog' }).and(page.locator(':focus')).waitFor()
          await page.keyboard.press('Escape')
          await add.and(page.locator(':focus')).waitFor()
          await checkWidth(page)
        }
        assert.deepEqual(writes, [])
        assert.deepEqual(errors, [])
        console.log(width, 'mixed status discards Add Host selection and returns keyboard focus')
        return
      }
      for (role of ['operator', 'admin']) {
        overrides.set('san/status', [[failed, nodes[0], remote]])
        await open()
        await main.locator('#volume-heading:focus').waitFor()
        await warning.waitFor()
        assert.doesNotMatch(await warning.innerText(), /outside/)
        await main.getByRole('button', { name: /Storage Backends/ }).press('Enter')
        await main.getByText('/node2', { exact: true }).waitFor()
        assert.equal(await main.getByTitle('Remove Host').count(), 0)
        assert.doesNotMatch(await main.innerText(), /CoreSAN-Aufnahme prüfen|Check CoreSAN setup|Add Host|1\/1|pools are empty|Speicherpools sind leer/)
        await checkWidth(page)
        await button('Disks & Nodes').press('Enter')
        await main.getByText('Participating Nodes').waitFor()
        assert.doesNotMatch(await main.innerText(), /CoreSAN-Aufnahme prüfen|Check CoreSAN setup|Add Host|Single-node|Nur ein Knoten/)
        overrides.set('san/status', [[...nodes, remote]])
        await button('Refresh CoreSAN').press('Enter')
        await warning.waitFor({ state: 'detached' })
        await button(de ? 'CoreSAN-Aufnahme prüfen' : 'Check CoreSAN setup').waitFor()
        await checkWidth(page)
      }
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'unreadable node counters scoped to cluster, complete pool still readable')
      return
    }
    if (process.argv.includes('--volume-return') && process.argv.includes('--backend-empty-confirmed')) {
      const de = width === 320
      await page.addInitScript(lang => Object.defineProperty(navigator, 'language', { value: lang }), de ? 'de-DE' : 'en-US')
      const key = 'san/volumes/' + id + '/backends'
      overrides.set('san/volumes:c1', [[{ ...volume, backend_count: 0 }]])
      const main = page.locator('main')
      const toggle = main.getByRole('button', { name: /Storage Backends/ })
      const retry = button(de ? 'Speicherdaten erneut laden' : 'Retry storage details')
      const empty = de ? /CoreSAN-Hosts haben geantwortet.*Speicherpools sind leer/ : /CoreSAN hosts responded.*storage pools are empty/
      const failed = de ? /Speicherdaten nicht abrufbar/ : /Storage details unavailable/
      const partial = de ? /Liste kann unvollständig sein/ : /list may be incomplete/
      const complete = [[], 200, { 'X-CoreVM-Inventory': 'complete' }]
      async function expectState(expected, count) {
        await main.getByText(expected).waitFor()
        await toggle.and(page.locator(':focus')).waitFor()
        assert((await toggle.innerText()).includes(count))
        for (const text of [empty, failed, partial]) assert.equal(await main.getByText(text).count(), Number(text === expected))
        assert.equal(await main.getByTitle(/^Remove (Host|Backend)$/).count(), 0)
        await checkWidth(page)
      }
      for (role of ['viewer', 'operator', 'admin']) {
        overrides.set(key, complete)
        await open()
        await main.locator('#volume-heading:focus').waitFor()
        await toggle.press('Enter')
        const confirmed = de ? '0 bestätigt' : '0 confirmed'
        await expectState(empty, confirmed)
        for (const [response, expected, count] of [
          [[{ error: 'No online CoreSAN host in this cluster.' }, 503], failed, '—'],
          [[[], 200, { 'X-CoreVM-Inventory': 'partial' }], partial, de ? '0 gemeldet' : '0 reported'],
          [complete, empty, confirmed],
        ]) {
          overrides.set(key, response)
          await page.keyboard.press('Tab')
          await retry.and(page.locator(':focus')).waitFor()
          assert(await retry.evaluate(el => {
            const r = el.getBoundingClientRect()
            return r.left >= 0 && r.right <= innerWidth && el.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2))
          }))
          await page.keyboard.press('Enter')
          await expectState(expected, count)
        }
      }
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'confirmed empty pools, read failure, partial and recovery without removal')
      return
    }
    if (process.argv.includes('--volume-return') && process.argv.includes('--backends-incomplete')) {
      role = 'viewer'
      const de = width === 320
      await page.addInitScript(lang => Object.defineProperty(navigator, 'language', { value: lang }), de ? 'de-DE' : 'en-US')
      overrides.set('san/volumes:c1', [[{ ...volume, backend_count: 2 }]])
      const main = page.locator('main')
      const toggle = main.getByRole('button', { name: /Storage Backends/ })
      const failed = de ? /Speicherdaten nicht abrufbar/ : /Storage details unavailable/
      const partial = de ? /Liste kann unvollständig sein/ : /list may be incomplete/
      async function inspect(response, message) {
        overrides.set('san/volumes/' + id + '/backends', response)
        await open()
        await main.locator('#volume-heading:focus').waitFor()
        await toggle.press('Enter')
        await main.getByText(message).waitFor()
        await toggle.and(page.locator(':focus')).waitFor()
        assert.doesNotMatch(await main.innerText(), /No backends configured|No storage attached|add (cluster )?hosts|Remove Backend/i)
        await checkWidth(page)
      }
      await inspect([{}, 503], failed)
      assert.doesNotMatch(await toggle.innerText(), /\(0\)/)
      const retry = button(de ? 'Speicherdaten erneut laden' : 'Retry storage details')
      overrides.set('san/volumes/' + id + '/backends', completePool)
      await page.keyboard.press('Tab')
      await retry.and(page.locator(':focus')).waitFor()
      await page.keyboard.press('Enter')
      await main.getByText('/node2', { exact: true }).waitFor()
      await toggle.and(page.locator(':focus')).waitFor()
      assert.equal(await toggle.getAttribute('aria-expanded'), 'true')
      assert.equal(await retry.count(), 0)
      assert.equal(await main.getByText(failed).count(), 0)
      await inspect([[]], partial)
      assert.match(await toggle.innerText(), de ? /0 gemeldet/ : /0 reported/)
      await inspect([[poolRows[0]], 200, { 'X-CoreVM-Inventory': 'partial' }], partial)
      assert.match(await toggle.innerText(), de ? /1 gemeldet/ : /1 reported/)
      await main.getByText('/node1', { exact: true }).waitFor()
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'reader distinguishes unavailable and partial CoreSAN backend lists')
      return
    }
    if (process.argv.includes('--volume-return') && process.argv.includes('--remove-host-return')) {
      const de = width === 320
      await page.addInitScript(lang => Object.defineProperty(navigator, 'language', { value: lang }), de ? 'de-DE' : 'en-US')
      const key = 'san/volumes/' + id
      const poolKey = key + '/backends'
      const next = { ...poolRows[1], node_id: 'replacement', path: '/fresh' }
      const updated = [poolRows[0], next]
      const main = page.locator('main')
      const toggle = main.getByRole('button', { name: /Storage Backends/ })
      const refresh = button('Refresh CoreSAN')
      const back = button(de ? 'Zur Knotenauswahl' : 'Return to node selection')
      const actions = main.getByTitle('Remove Host', { exact: true })
      const posts = []
      const prompts = []
      let rejected
      page.on('dialog', async dialog => {
        prompts.push(dialog.message())
        if (dialog.message().includes('node1')) await dialog.accept()
        else await dialog.dismiss()
      })
      await page.route(url => url.hostname === 'portal.test' && url.pathname === '/api/' + key + '/remove-host', route => {
        const req = route.request()
        posts.push([req.method(), new URL(req.url()).search, req.postDataJSON()])
        return route.fulfill({ status: 409, json: { code: 'coresan_replicas_pending',
          volume_id: id, node_id: rejected ? 'node1' : 'wrong-node', error: 'Replicas pending' } })
      })
      async function focused(el) {
        await el.and(page.locator(':focus')).waitFor()
        assert(await el.evaluate(node => {
          const r = node.getBoundingClientRect()
          return r.left >= 0 && r.right <= innerWidth && node.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2))
        }))
      }
      async function locked() {
        assert.equal(await back.count(), 0)
        assert.equal(await actions.count(), 0)
      }
      for (role of ['operator', 'admin']) for (rejected of [false, true]) {
        const start = posts.length
        const firstPrompt = prompts.length
        overrides.set('san/volumes:c1', [[volume]])
        overrides.set(poolKey, completePool)
        await open()
        await main.locator('#volume-heading:focus').waitFor()
        await toggle.press('Enter')
        await actions.first().press('Enter')
        const notice = main.getByRole('alert').filter({ hasText: 'node1' })
        await focused(notice)
        await main.getByText('/node2', { exact: true }).waitFor()
        await locked()
        await page.keyboard.press('Tab')
        await focused(refresh)
        if (!rejected) {
          overrides.set('san/volumes:c1', [[{ ...volume, backend_count: 7 }]])
          const read = page.waitForResponse(r => new URL(r.url()).pathname === '/api/san/volumes')
          await page.keyboard.press('Enter')
          await read
          await main.getByText('7 backends', { exact: true }).waitFor()
          await locked()
          await notice.waitFor()
        } else {
          overrides.set(poolKey, [updated, 200, { 'X-CoreVM-Inventory': 'partial' }])
          await page.keyboard.press('Enter')
          await main.getByText('/fresh', { exact: true }).waitFor()
          await locked()
          let release
          overrides.set(poolKey, new Promise(resolve => { release = resolve }))
          const started = page.waitForRequest(r => new URL(r.url()).pathname === '/api/' + poolKey)
          await focused(refresh)
          await page.keyboard.press('Enter')
          await started
          await locked()
          release([updated, 200, { 'X-CoreVM-Inventory': 'complete' }])
          await back.waitFor()
          await focused(refresh)
          await page.keyboard.press('Tab')
          await focused(back)
          await page.keyboard.press('Enter')
          await focused(toggle)
          assert.equal(await toggle.getAttribute('aria-expanded'), 'true')
          assert.equal(await notice.count(), 0)
          assert.equal(await actions.count(), 2)
          await page.keyboard.press('Tab')
          await page.keyboard.press('Tab')
          await focused(button(de ? 'Knoten replacement entfernen' : 'Remove host replacement'))
          await checkWidth(page)
          await page.keyboard.press('Enter')
          assert(prompts.at(-1).includes('replacement'))
          assert.equal(await actions.count(), 2)
        }
        assert.equal(prompts.length, firstPrompt + (rejected ? 2 : 1))
        assert.deepEqual(posts.slice(start), [['POST', '?cluster_id=c1', { node_id: 'node1' }]])
      }
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'explicit inventory refresh after rejection, new node focus, no replay, uncertain result held')
      return
    }
    if (process.argv.includes('--remove-host-switch')) {
      const key = 'san/volumes/' + id + '/backends'
      const clusterChoice = page.getByLabel('CoreSAN cluster', { exact: true })
      const toggle = page.getByRole('button', { name: /Storage Backends/ })
      const remove = page.getByTitle('Remove Host', { exact: true })
      const alt = poolRows.map((row, i) => ({ ...row, path: '/fresh' + i, node_id: 'node' + (i + 3), _host_id: 'h' + (i + 2), _host_name: 'other' + i }))
      overrides.set('clusters', [[datasets.clusters[0],{...datasets.clusters[0],id:'c2',name:'Other'}]])
      overrides.set('hosts', [[...hosts,...hosts.map((h,i)=>({...h,id:'h'+(i+2),hostname:'other'+i,cluster_id:'c2'}))]])
      overrides.set('san/status', [[{ running:true, volumes:[], node_id:'node1', hostname:'berlin-01', _host_id:'h0' }, {running:true, volumes:[],node_id:'node3',hostname:'other0',_host_id:'h2'}]])
      overrides.set('san/volumes:c2', [[volume]])
      role = 'operator'
      const posts = []
      const stale = []
      const path = '/api/san/volumes/' + id + '/remove-host'
      let release
      const hold = new Promise(resolve => { release = resolve })
      await page.route(url => url.hostname === 'portal.test' && url.pathname === path, async route => {
        const req = route.request()
        posts.push([req.method(), new URL(req.url()).search, req.postDataJSON()])
        await hold
        await route.fulfill({ status: 409, json: { code: 'coresan_replicas_pending',
          volume_id: id, node_id: 'node1', error: 'Replicas pending' } })
      })
      overrides.set(key, completePool)
      await open()
      await page.locator('#volume-heading:focus').waitFor()
      await toggle.press('Enter')
      await page.getByText('/node2', { exact: true }).waitFor()
      const started = page.waitForRequest(req => new URL(req.url()).pathname === path)
      page.once('dialog', dialog => dialog.accept())
      await remove.first().press('Enter')
      await started
      overrides.set(key, [alt, 200, { 'X-CoreVM-Inventory': 'complete' }])
      await clusterChoice.focus()
      await page.keyboard.press('ArrowDown')
      await page.waitForURL(u => u.searchParams.get('cluster_id') === 'c2')
      await page.getByText('Cluster · Other · c2', { exact: true }).first().waitFor()
      await clusterChoice.and(page.locator(':focus')).waitFor()
      const select = button('Select volume archive ' + id)
      for (let i = 0; i < 30 && !await select.evaluate(el => el === document.activeElement); i++) await page.keyboard.press('Tab')
      await select.and(page.locator(':focus')).waitFor()
      await page.keyboard.press('Enter')
      await page.locator('#volume-heading:focus').waitFor()
      await toggle.press('Enter')
      await page.getByText('/fresh1', { exact: true }).waitFor()
      page.on('request', req => {
        if (new URL(req.url()).searchParams.get('cluster_id') === 'c1') stale.push(req.url())
      })
      const finished = page.waitForResponse(resp => new URL(resp.url()).pathname === path)
      release()
      await (await finished).finished()
      await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))))
      await toggle.and(page.locator(':focus')).waitFor()
      assert.equal(await page.locator('main p[tabindex="-1"] strong bdi').count(), 0)
      assert.equal(await remove.count(), 2)
      assert.deepEqual(posts, [['POST', '?cluster_id=c1', { node_id: 'node1' }]])
      assert.deepEqual(stale, [])
      await checkWidth(page)
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'late removal reply stays with original cluster and preserves focus')
      return
    }
    if (process.argv.includes('--volume-return') && process.argv.includes('--remove-host-conflict')) {
      role = 'operator'
      const de = width === 320
      await page.addInitScript(lang => Object.defineProperty(navigator, 'language', { value: lang }), de ? 'de-DE' : 'en-US')
      const key = 'san/volumes/' + id
      const node = 'node-' + 'abcdef'.repeat(12)
      const rows = [{ ...poolRows[0], node_id: node }, poolRows[1]]
      const pool = [rows, 200, { 'X-CoreVM-Inventory': 'complete' }]
      const main = page.locator('main')
      const posts = []
      const dialogs = []
      page.on('dialog', async dialog => {
        dialogs.push([dialog.type(), dialog.message()])
        if (dialog.type() === 'confirm') await dialog.accept()
        else await dialog.dismiss()
      })
      const conflict = { code: 'coresan_ftt_insufficient', node_id: node, volume_id: id, error: 'opaque controller message' }
      const success = { node_id: node, volume_id: id, success: true, replicas_removed: 2, message: 'Removed 2 replica records for this node and volume.' }
      const cases = [
        [409, conflict, /zu wenige Kopien|Too few copies/],
        [409, { ...conflict, code: 'coresan_replicas_pending' }, /Replikate oder Reparaturen|Replicas or repairs/],
        [409, { ...conflict, code: 'coresan_no_replicas' }, /keine Replikatzuordnungen|No replica mappings/],
        [409, { ...conflict, code: 'coresan_removal_incomplete' }, /Entfernung zurückgerollt|Removal rolled back/],
        [409, { error: 'CoreSAN volume or host registration changed. Refresh the cluster inventory.' }, /Registrierung|registration/],
        [409, { ...conflict, node_id: 'other-node' }],
        [409, { ...conflict, volume_id: 'other-volume' }],
        [502, { error: 'SAN https://san.internal.test/api/volumes/' + id + '/remove-host returned 409 Conflict: blocked' }],
        [200, { ...success, replicas_removed: 0 }],
        [200, { ...success, node_id: 'other-node' }],
        [200, { ...success, volume_id: 'other-volume' }],
        [200, null],
        [200, success, /Entfernte Replikatzuordnungen für dieses Volume: 2|Replica mappings removed for this volume: 2/],
      ]
      let reply
      await page.route(url => url.hostname === 'portal.test' && url.pathname === '/api/' + key + '/remove-host', route => {
        const req = route.request()
        posts.push([req.method(), new URL(req.url()).search, req.postDataJSON()])
        if (reply.json?.code === 'coresan_ftt_insufficient' && reply.json.node_id === node && reply.json.volume_id === id)
          overrides.set(key + '/backends', [{ error: 'No online CoreSAN host in this cluster.' }, 503])
        if (reply.status === 502) overrides.set('san/volumes:c1', [{ error: 'No online CoreSAN host in this cluster.' }, 503])
        return route.fulfill(reply)
      })
      const successOnly = process.argv.includes('--remove-host-success')
      for (const [status, json, message] of (successOnly ? cases.slice(-1) : cases)) {
        reply = json ? { status, json } : { status, body: '' }
        overrides.set(key + '/backends', pool)
        overrides.set('san/volumes:c1', [[volume]])
        await open()
        await main.locator('#volume-heading:focus').waitFor()
        await main.getByRole('button', { name: /Storage Backends/ }).press('Enter')
        const postCount = posts.length
        await main.getByTitle('Remove Host').first().press('Enter')
        const notice = main.getByRole(json === success ? 'status' : 'alert').filter({ hasText: node })
        if (status === 502) await main.getByText('CoreSAN Not Available').waitFor()
        if (json === conflict) await main.getByText(de ? /Speicherdaten nicht abrufbar/ : /Storage details unavailable/).waitFor()
        await notice.and(page.locator(':focus')).waitFor()
        assert.match(await notice.innerText(), message || /Entfernen nicht bestätigt|Removal unconfirmed/)
        assert.match(await notice.innerText(), /Volume archive/)
        assert.doesNotMatch(await main.innerText(), /san.internal.test|opaque controller message|other-node|other-volume/)
        assert(await notice.evaluate(el => {
          const r = el.getBoundingClientRect()
          return r.left >= 0 && r.right <= innerWidth && el.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2))
        }))
        await checkWidth(page)
        await page.keyboard.press('Tab')
        await button(status === 502 ? 'Retry' : 'Refresh CoreSAN').and(page.locator(':focus')).waitFor()
        overrides.set('san/volumes:c1', [[volume]])
        const read = page.waitForResponse(r => r.request().method() === 'GET' && new URL(r.url()).pathname === '/api/san/volumes')
        await page.keyboard.press('Enter')
        await read
        await main.locator('#volume-heading').waitFor()
        await notice.waitFor()
        if (json === success) {
          await button('Refresh CoreSAN').and(page.locator(':focus')).waitFor()
          await main.getByText('/node1', { exact: true }).waitFor()
          await main.getByText('/node2', { exact: true }).waitFor()
          assert.match(await notice.innerText(), message)
          assert.match(await notice.innerText(), /Knotenpools bleiben erhalten|Node pools are unchanged/)
        }
        assert.equal(await main.getByTitle('Remove Host').count(), 0)
        assert.equal(dialogs.length, postCount + 1)
        const [type, prompt] = dialogs.at(-1)
        assert.equal(type, 'confirm')
        assert(prompt.includes(node) && prompt.includes('archive'))
        assert.match(prompt, /Replikatzuordnungen|replica mappings/)
        assert.doesNotMatch(prompt, /backend|drain/i)
        assert.deepEqual(posts.slice(postCount), [['POST', '?cluster_id=c1', { node_id: node }]])
      }
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, successOnly ? 'confirmed removal, node pools preserved' : 'structured host removal, empty repeat, exact IDs, keyboard focus and read-only follow-up')
      return
    }
    if (process.argv.includes('--volume-return') && process.argv.includes('--backend-actions')) {
      const de = width === 320
      await page.addInitScript(lang => Object.defineProperty(navigator, 'language', { value: lang }), de ? 'de-DE' : 'en-US')
      const key = 'san/volumes/' + id + '/backends'
      // The third host contributes no rows. The list alone cannot tell an
      // empty node pool from an omitted response.
      const members = [...hosts, { ...hosts[1], id: 'h2', hostname: 'berlin-03', address: '10.0.4.14' }]
      overrides.set('hosts', [members.map((host, i) => ({ ...host, san_enabled: true, san_node_id: 'node' + (i + 1) }))])
      overrides.set('clusters', [[{ ...datasets.clusters[0], host_count: 3 }]])
      // One backend on the reporting node. This matches the first partial list.
      overrides.set('san/volumes:c1', [[{ ...volume, backend_count: 1 }]])
      const main = page.locator('main')
      const toggle = main.getByRole('button', { name: /Storage Backends/ })
      const retry = button(de ? 'Speicherdaten erneut laden' : 'Retry storage details')
      async function actions(count) {
        assert.equal(await main.getByTitle('Remove Host', { exact: true }).count(), count, role)
        assert.equal(await main.getByTitle('Remove Backend', { exact: true }).count(), 0, role)
        assert.doesNotMatch(await main.innerText(), /No backends configured|No backends — add hosts|Add cluster hosts to contribute/)
      }
      async function recheck(response) {
        overrides.set(key, response)
        await toggle.and(page.locator(':focus')).waitFor()
        await page.keyboard.press('Tab')
        await retry.and(page.locator(':focus')).waitFor()
        await page.keyboard.press('Enter')
      }
      for (role of ['operator', 'admin']) {
        overrides.set(key, [{ error: 'No online CoreSAN host in this cluster.' }, 503])
        await open()
        await main.locator('#volume-heading:focus').waitFor()
        await toggle.press('Enter')
        await main.getByText(de ? /Speicherdaten nicht abrufbar/ : /Storage details unavailable/).waitFor()
        assert.doesNotMatch(await toggle.innerText(), /\(0\)/)
        await actions(0)
        for (const response of [
          [poolRows.slice(0, 1), 200, { 'X-CoreVM-Inventory': 'partial' }],
          [poolRows, 200, { 'X-CoreVM-Inventory': 'partial' }],
          [poolRows],
        ]) {
          await recheck(response)
          await toggle.and(page.locator(':focus')).waitFor()
          await retry.waitFor()
          await main.getByText('/node1', { exact: true }).waitFor()
          await main.getByText(de ? /Liste kann unvollständig sein/ : /list may be incomplete/).waitFor()
          assert.equal(await main.getByText('/node2', { exact: true }).count(), response[0].length - 1)
          await actions(0)
        }
        await checkWidth(page)
        await recheck(completePool)
        await main.getByTitle('Remove Host', { exact: true }).first().waitFor()
        await toggle.and(page.locator(':focus')).waitFor()
        assert.equal(await retry.count(), 0)
        await actions(2)
      }
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'operator and admin backend actions withheld on failed and partial reads')
      return
    }
    if (process.argv.includes('--volume-return') && process.argv.includes('--volume-access')) {
      const root = 'san/volumes/' + id
      overrides.set('san/volumes:c1', [[{ ...volume, status: 'degraded', backend_count: 2 }]])
      overrides.set(root + '/backends', completePool)
      overrides.set(root + '/browse', [[{ name: 'sample.raw', is_dir: false, size_bytes: GiB }]])
      const main = page.locator('main')
      for (role of ['viewer', 'admin']) {
        const admin = role === 'admin'
        await open()
        await main.locator('#volume-heading:focus').waitFor()
        await page.keyboard.press('Tab')
        await button(admin ? 'Edit Volume' : 'Health').and(page.locator(':focus')).waitFor()
        for (const action of ['Edit Volume', 'Delete', 'Repair', 'Auto-Claim', 'New Volume']) {
          assert.equal(await button(action).count(), Number(admin), action)
        }
        await main.getByRole('button', { name: /Storage Backends.*2/i }).press('Enter')
        await main.getByText('/node2', { exact: true }).waitFor()
        assert.equal(await main.getByTitle('Remove Host').count(), admin ? 2 : 0)
        assert.equal(await main.getByTitle('Remove Backend').count(), 0)
        assert.equal(await page.getByRole('button', { name: /^(CoreSAN-Aufnahme prüfen|Check CoreSAN setup)$/ }).count(), Number(admin))
        await button('Browse').press('Enter')
        const dialog = page.getByRole('dialog')
        await dialog.getByText('sample.raw', { exact: true }).waitFor()
        assert.equal(await dialog.locator('input[type=file]').count(), Number(admin))
        for (const action of ['New Folder', 'Delete sample.raw']) assert.equal(await button(action).count(), Number(admin))
        await page.keyboard.press('Escape')
        await dialog.waitFor({ state: 'hidden' })
        await checkWidth(page)
      }
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'viewer read-only volume and files, admin controls, keyboard access')
      return
    }
    if (process.argv.includes('--volume-return')) {
      const iso = '/vmm/san/former/boot.iso'
      const only = section.getByRole('link', { name: 'gateway · vm1 · ISO', exact: true })
      const back = page.locator('main').getByRole('link', { name: /Return to CoreSAN.*archive/ })
      const last = overrides.get('vms/vm2')
      overrides.set('vms/vm1', [{ vm: vms[1], config: { ...vms[1], disk_images: [], iso_image: iso } }])
      await open()
      await section.getByRole('link', { name: 'billing-db · vm0' }).waitFor()
      await check.press('Enter')
      await only.waitFor()
      let release
      overrides.set('vms/vm2', new Promise(resolve => { release = resolve }))
      await check.press('Enter')
      await section.getByText('Checking VM configurations · 2 of 3').waitFor()
      await only.press('Enter')
      await back.waitFor()
      await page.locator('main').getByText(iso, { exact: true }).waitFor()
      overrides.set('vms/vm2', last)
      const reads = []
      page.on('request', req => {
        if (/^\/api\/vms\/vm[0-2]$/.test(new URL(req.url()).pathname)) reads.push(new URL(req.url()).pathname)
      })
      await back.press('Enter')
      await check.and(page.locator(':focus')).waitFor()
      release(last)
      await section.getByText(/previous VM link came from a configuration check/).waitFor()
      assert.equal(await button('Select volume archive ' + id).getAttribute('aria-pressed'), 'true')
      assert.equal(await only.count(), 0)
      await checkWidth(page)
      assert.deepEqual(reads, [])
      await page.keyboard.press('Enter')
      await only.and(page.locator(':focus')).waitFor()
      assert.deepEqual(reads, ['/api/vms/vm0', '/api/vms/vm1', '/api/vms/vm2'])
      await checkWidth(page)
      await page.keyboard.press('Enter')
      await back.waitFor()
      overrides.set('san/volumes:c1', [[{ ...volume, id: other.mount_source.slice('coresan://'.length) }]])
      await back.press('Enter')
      await page.getByText(/Volume selection changed/).waitFor()
      assert.equal(await check.count(), 0)
      assert.equal(await page.locator('main button[aria-pressed=true][aria-label^="Select volume"]').count(), 0)
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'keyboard return during VM checks, explicit ISO rediscovery and conflicting volume ID')
      return
    }
    if (process.argv.includes('--volume-refresh')) {
      const second = { ...volume, id: other.mount_source.slice('coresan://'.length), name: 'second' }
      const stores = [current, former, { ...other, mount_path: '/vmm/san/second' }]
      overrides.set('san/volumes:c1', [[volume, second]])
      overrides.set('storage/datastores', [stores])
      const stale = section.getByRole('alert').filter({ hasText: /references are out of date/ })
      const done = section.getByText('VM configurations processed · 3 of 3')
      const matched = section.getByRole('link', { name: 'gateway · vm1' })
      async function scan() {
        await check.press('Enter')
        await done.waitFor()
        await matched.waitFor()
        assert.equal(await stale.count(), 0)
        assert.equal(await links.count(), 2)
      }
      await open()
      await section.getByRole('link', { name: 'billing-db · vm0' }).waitFor()
      await scan()
      for (const key of ['storage/datastores', 'vms']) {
        const original = overrides.get(key)
        overrides.set(key, [{ error: 'Offline' }, 503])
        await check.press('Enter')
        await stale.waitFor()
        await check.and(page.locator(':focus')).waitFor()
        assert.equal(await links.count(), 2)
        await matched.waitFor()
        await checkWidth(page)
        overrides.set(key, original)
        await scan()
      }
      // A conflicting registration supersedes the last successful read, even during a VM outage.
      overrides.set('storage/datastores', [[current, former, other]])
      overrides.set('vms', [{ error: 'Offline' }, 503])
      const failure = page.waitForResponse(r => r.url().endsWith('/api/vms') && r.status() === 503)
      await check.press('Enter')
      await failure
      await check.and(page.locator(':focus')).waitFor()
      await section.getByText(/The VM inventory is incomplete/).waitFor()
      assert.equal(await links.count(), 0)
      overrides.set('vms', [vms.slice(0, 3)])
      overrides.set('storage/datastores', [stores])
      await scan()
      overrides.set('storage/datastores', [{ error: 'Offline' }, 503])
      await check.press('Enter')
      await stale.waitFor()
      await button('Select volume second ' + second.id).press('Enter')
      await section.getByText(/The VM inventory is incomplete/).waitFor()
      assert.equal(await links.count(), 0)
      assert.equal(await stale.count(), 0)
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'stale references, keyboard recovery, registration conflict and volume switch')
      return
    }
    if (process.argv.includes('--volume-iso')) {
      const iso = '/vmm/san/former/dir/boot.iso'
      const detail = (vm, disk_images, iso_image) => [{ vm, config: { ...vm, disk_images, iso_image } }]
      overrides.set('vms', [[...vms.slice(0, 3), { ...vms[3], cluster_id: 'c2' }]])
      overrides.set('vms/vm0', detail(vms[0], ['/vmm/san/archive/system.raw'], iso))
      overrides.set('vms/vm1', detail(vms[1], [], iso))
      overrides.set('vms/vm2', detail({ ...vms[2], cluster_id: 'c2' }, [], iso))
      overrides.set('vms/vm3', detail(vms[3], [], iso))
      const reads = []
      page.on('request', req => {
        if (/^\/api\/vms\/vm[0-3]$/.test(new URL(req.url()).pathname)) reads.push(new URL(req.url()).pathname)
      })
      await open()
      await section.getByRole('link', { name: 'billing-db · vm0' }).waitFor()
      await check.press('Enter')
      const only = section.getByRole('link', { name: 'gateway · vm1 · ISO', exact: true })
      await only.waitFor()
      await section.getByRole('link', { name: 'billing-db · vm0 · Disk and ISO', exact: true }).waitFor()
      assert.equal(await links.count(), 2)
      assert.deepEqual(reads, ['/api/vms/vm0', '/api/vms/vm1', '/api/vms/vm2'])
      await section.getByRole('alert').filter({ hasText: 'VM inventory is incomplete' }).waitFor()
      await checkWidth(page)
      await only.press('Enter')
      await page.waitForURL(url => url.pathname === '/vms/vm1')
      await page.locator('main').getByText(iso, { exact: true }).waitFor()
      await page.locator('main').getByRole('link', { name: /Return to CoreSAN.*archive/ }).press('Enter')
      await section.getByRole('link', { name: 'billing-db · vm0' }).waitFor()
      overrides.set('storage/datastores', [[current, former, other]])
      await check.press('Enter')
      await section.getByText('VM configurations processed · 3 of 3').waitFor()
      assert.equal(await section.getByRole('link', { name: /ISO/ }).count(), 0)
      assert.equal(await links.count(), 1)
      await section.getByRole('link', { name: 'billing-db · vm0', exact: true }).waitFor()
      await section.getByRole('alert').filter({ hasText: 'VM inventory is incomplete' }).waitFor()
      await checkWidth(page)
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'ISO only, combined disk and ISO, foreign VM and ambiguous former name')
      return
    }
    if (process.argv.includes('--volume-progress')) {
      const second = { ...volume, id: other.mount_source.slice('coresan://'.length), name: 'second' }
      overrides.set('san/volumes:c1', [[volume, second]])
      overrides.set('storage/datastores', [[current, former, { ...other, mount_path: '/vmm/san/second' }]])
      const indexed = section.getByRole('link', { name: 'billing-db · vm0' })
      const matched = section.getByRole('link', { name: 'gateway · vm1' })
      const cancel = button('Cancel configuration check')
      const detail = overrides.get('vms/vm1')
      const reads = []
      page.on('request', req => {
        if (/^\/api\/vms\/vm[0-2]$/.test(new URL(req.url()).pathname)) reads.push(new URL(req.url()).pathname)
      })
      await open()
      await indexed.waitFor()
      async function pauseScan() {
        let resume
        overrides.set('vms/vm1', new Promise(resolve => { resume = resolve }))
        const requested = page.waitForRequest(req => req.url().endsWith('/api/vms/vm1'))
        await check.press('Enter')
        await requested
        await section.getByText('Checking VM configurations · 1 of 3').waitFor()
        await cancel.and(page.locator(':focus')).waitFor()
        await indexed.waitFor()
        assert.deepEqual(reads.splice(0), ['/api/vms/vm0', '/api/vms/vm1'])
        await checkWidth(page)
        return () => resume(detail)
      }
      const cancelled = await pauseScan()
      await page.keyboard.press('Enter')
      await check.and(page.locator(':focus')).waitFor()
      await section.getByText(/Check cancelled/).waitFor()
      cancelled()
      await indexed.waitFor()
      assert.equal(await matched.count(), 0)
      overrides.set('vms/vm1', detail)
      overrides.set('vms/vm2', [{ error: 'Offline' }, 503])
      await check.press('Enter')
      await section.getByText('VM configurations processed · 3 of 3').waitFor()
      await section.getByRole('alert').filter({ hasText: 'VM inventory is incomplete' }).waitFor()
      await matched.waitFor()
      assert.deepEqual(reads.splice(0), ['/api/vms/vm0', '/api/vms/vm1', '/api/vms/vm2'])
      await check.and(page.locator(':focus')).waitFor()
      const late = await pauseScan()
      await matched.waitFor()
      await button('Select volume second ' + second.id).press('Enter')
      await section.getByText(/No linked VM records/).waitFor()
      late()
      await checkWidth(page)
      assert.equal(await links.count(), 0)
      assert.equal(await cancel.count(), 0)
      assert.deepEqual(reads, [])
      await button('Select volume archive ' + id).press('Enter')
      await indexed.waitFor()
      assert.equal(await matched.count(), 0)
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'serial VM scan, retained links, keyboard cancel, incomplete inventory and late volume switch')
      return
    }
    await open()
    await section.getByRole('link', { name: 'billing-db · vm0' }).waitFor()
    assert.equal(await links.count(), 1)
    await check.press('Enter')
    const alias = section.getByRole('link', { name: 'gateway · vm1' })
    await alias.waitFor()
    assert.equal(await links.count(), 2)
    assert.equal(await section.getByRole('alert').count(), 0)
    await checkWidth(page)
    await alias.press('Enter')
    await page.waitForURL(url => url.pathname === '/vms/vm1')
    const params = new URL(page.url()).searchParams
    assert.deepEqual([params.get('cluster_id'), params.get('volume'), params.get('name')], ['c1', id, 'archive'])
    overrides.set('storage/images', [[]])
    await page.locator('main').getByRole('link', { name: /Return to CoreSAN.*archive/ }).press('Enter')
    await section.getByText(/No linked VM records/).waitFor()
    overrides.set('storage/datastores', [[current, former, other]])
    overrides.set('storage/images', [[image]])
    await open()
    const warning = section.getByRole('alert').filter({ hasText: 'VM inventory is incomplete' })
    await warning.waitFor()
    assert.equal(await links.count(), 0)
    await check.press('Enter')
    await section.getByRole('heading', { name: /or with matching disk or ISO paths/ }).waitFor()
    await warning.waitFor()
    assert.equal(await links.count(), 0)
    await checkWidth(page)
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'CoreSAN offline aliases, unique VM links, keyboard return, empty, foreign and ambiguous references')
    return
  }
  if (process.argv.includes('--console-retry')) {
    const sockets = []
    const inputs = []
    const probes = []
    await page.routeWebSocket('**/*', socket => {
      sockets.push(socket)
      socket.onMessage(message => inputs.push(JSON.parse(message).type))
    })
    await page.clock.install()
    await visit('/vms/vm0/console')
    const main = page.locator('main')
    const ready = main.locator('button:enabled').filter({ hasText: 'Capture keyboard' })
    const retry = button('Retry now')
    const network = online => page.evaluate(value => {
      Object.defineProperty(navigator, 'onLine', { configurable: true, value })
      window.dispatchEvent(new Event(value ? 'online' : 'offline'))
    }, online)
    await ready.waitFor()
    await page.clock.pauseAt(new Date(await page.evaluate(() => Date.now() + 10000)))
    let status = 503
    let hold, started
    await page.route('**/api/auth/me', async route => {
      probes.push(route.request().method())
      if (hold) {
        started()
        await hold
      }
      await route.fulfill({ status, json: {} })
    })
    async function disconnect(delay) {
      await sockets.at(-1).close()
      await main.getByText('Console disconnected. Trying to reconnect after ' + delay + ' seconds.', { exact: true }).waitFor()
    }
    for (const delay of [2, 4, 8, 16, 30, 30]) {
      const count = sockets.length
      await disconnect(delay)
      await page.clock.fastForward(delay * 1000 - 1)
      assert.equal(sockets.length, count)
      assert.equal(probes.length, count)
      await page.clock.fastForward(1)
      await ready.waitFor()
      assert.equal(sockets.length, count + 1)
    }
    await disconnect(30)
    await button('Enter fullscreen').focus()
    await page.keyboard.press('Tab')
    await retry.and(page.locator(':focus')).waitFor()
    await checkWidth(page)
    await page.keyboard.press('Enter')
    await page.keyboard.press('Enter')
    await ready.waitFor()
    await main.getByRole('group', { name: 'Console keyboard' }).and(page.locator(':focus')).waitFor()
    await page.clock.fastForward(31000)
    assert.equal(sockets.length, 8)
    await disconnect(2)
    await network(false)
    await main.getByText(/Offline.*Waiting for the network/).waitFor()
    await retry.press('Enter')
    await page.clock.fastForward(180000)
    assert.equal(sockets.length, 8)
    assert.equal(probes.length, 8)
    await network(true)
    await network(true)
    await ready.waitFor()
    assert.equal(sockets.length, 9)
    assert.equal(probes.length, 9)
    let resume
    hold = new Promise(resolve => { resume = resolve })
    const pending = new Promise(resolve => { started = resolve })
    await sockets.at(-1).close()
    await pending
    // Exact timer boundaries are covered. Let the lazy VM detail route commit
    // while the intercepted auth response is still held across navigation.
    await page.clock.resume()
    await button('Back').press('Enter')
    await page.waitForURL(origin + '/vms/vm0')
    await main.getByRole('heading', { name: 'billing-db', exact: true }).waitFor()
    resume()
    hold = null
    await page.clock.fastForward(180000)
    assert.equal(sockets.length, 9)
    assert.equal(probes.length, 10)
    // Return through history so the mocked clock and socket accounting stay in this document.
    await page.goBack()
    await ready.waitFor()
    status = 401
    await sockets.at(-1).close()
    await main.getByText(/session is no longer valid.*retries stopped/).waitFor()
    await network(false)
    await network(true)
    await page.clock.fastForward(180000)
    assert.equal(sockets.length, 10)
    assert.equal(probes.length, 11)
    assert.equal(await retry.count(), 0)
    await button('Back').press('Enter')
    await page.waitForURL(origin + '/vms/vm0')
    await main.getByRole('heading', { name: 'billing-db', exact: true }).waitFor()
    // A separate synthetic sign-in for the user-change case.
    await page.evaluate(() => localStorage.setItem('vmm_token', 'second-test-session'))
    await page.goBack()
    await ready.waitFor()
    status = 503
    await disconnect(2)
    await page.evaluate(() => {
      localStorage.setItem('vmm_token', 'other-test-user')
      window.dispatchEvent(new StorageEvent('storage', { key: 'vmm_token', newValue: 'other-test-user' }))
    })
    await main.getByText(/sign-in has changed.*retries stopped/).waitFor()
    await network(false)
    await network(true)
    await page.clock.fastForward(180000)
    assert.equal(sockets.length, 11)
    assert.equal(probes.length, 12)
    assert(probes.every(method => method === 'GET'))
    assert.equal(await retry.count(), 0)
    assert.deepEqual(inputs, [])
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(mode, width, 'bounded retry, double Enter, offline, navigation, 401 and user change')
    return
  }
  if (process.argv.includes('--console-auth')) {
    const sockets = []
    const inputs = []
    await page.routeWebSocket('**/*', socket => {
      sockets.push(socket)
      socket.onMessage(message => inputs.push(JSON.parse(message).type))
    })
    await page.addInitScript(() => {
      // Observe the first render even when the intercepted socket opens immediately.
      const observer = new MutationObserver(() => {
        if (document.querySelector('main')?.textContent.includes('Connecting to console…')) {
          window.sawConsoleConnecting = true
          observer.disconnect()
        }
      })
      observer.observe(document, { childList: true, subtree: true, characterData: true })
    })
    await visit('/vms/vm1/console')
    const main = page.locator('main')
    await page.waitForFunction(() => window.sawConsoleConnecting)
    const ready = main.locator('button:enabled').filter({ hasText: 'Capture keyboard' })
    await ready.waitFor()
    await ready.press('Enter')
    await main.locator('canvas:focus').waitFor()
    const probes = []
    await page.route('**/api/auth/me', route => {
      const req = route.request()
      probes.push([req.method(), req.headers().authorization === 'Bearer local-test'])
      return route.fulfill({ status: probes.length === 1 ? 503 : 401, json: {} })
    })
    await sockets[0].close()
    await main.getByText(/Console disconnected.*Trying to reconnect/).waitFor()
    await ready.waitFor()
    assert.equal(sockets.length, 2)
    await main.getByRole('group', { name: 'Console keyboard' }).and(page.locator(':focus')).waitFor()
    assert.equal(await main.locator('canvas:focus').count(), 0)
    await sockets[1].close()
    await main.getByRole('alert').filter({ hasText: /session is no longer valid.*retries stopped/ }).waitFor()
    await button('Enter fullscreen').focus()
    await page.keyboard.press('Tab')
    await main.getByRole('link', { name: 'Sign in again' }).and(page.locator(':focus')).waitFor()
    await checkWidth(page)
    // Observe beyond the reconnect interval to rule out an automatic third socket.
    await page.waitForTimeout(2300)
    assert.equal(sockets.length, 2)
    assert.deepEqual(probes, [['GET', true], ['GET', true]])
    await page.keyboard.press('Enter')
    await page.waitForURL(origin + '/login')
    await button('Sign In').waitFor()
    assert(await page.evaluate(() => localStorage.getItem('vmm_token') === null))
    assert.deepEqual(inputs, [])
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(mode, width, 'initial console, inconclusive disconnect, verified 401 and keyboard sign-in')
    return
  }
  if (process.argv.includes('--console-fullscreen')) {
    const inputs = []
    await page.routeWebSocket('**/*', socket => socket.onMessage(message => inputs.push(JSON.parse(message).type)))
    await page.addInitScript(() => {
      let active = null
      window.fullscreenTest = { requests: 0, exits: 0, deny: true }
      const state = window.fullscreenTest
      Object.defineProperties(document, {
        fullscreenElement: { get: () => active },
        fullscreenEnabled: { get: () => true },
      })
      state.change = element => {
        active = element
        document.dispatchEvent(new Event('fullscreenchange'))
      }
      Element.prototype.requestFullscreen = function () {
        state.requests++
        if (state.deny) return Promise.reject(new Error('Denied by fixture'))
        return new Promise(resolve => {
          state.accept = () => { state.change(this); resolve() }
        })
      }
      document.exitFullscreen = async () => {
        state.exits++
        if (state.deny) throw Error('Cannot exit')
        state.change(null)
      }
      window.addEventListener('keydown', e => {
        if (e.key === 'Escape' && !e.defaultPrevented && active) state.change(null)
      })
    })
    await visit('/vms/vm1/console')
    const enter = button('Enter fullscreen')
    const exit = button('Exit fullscreen')
    const focused = el => el.and(page.locator(':focus')).waitFor()
    const alert = text => page.locator('main').getByRole('alert').filter({ hasText: text }).waitFor()
    await button('Back').focus()
    await page.keyboard.press('Tab')
    await focused(enter)
    await page.keyboard.press('Enter')
    await alert(/Fullscreen request denied/)
    await focused(enter)
    await checkWidth(page)
    await page.evaluate(() => { window.fullscreenTest.deny = false })
    await page.keyboard.press('Enter')
    await page.waitForFunction(() => !!window.fullscreenTest.accept)
    await focused(enter)
    await page.keyboard.press('Enter')
    assert.equal(await page.evaluate(() => window.fullscreenTest.requests), 2)
    await page.evaluate(() => window.fullscreenTest.accept())
    await focused(exit)
    await page.evaluate(() => { window.fullscreenTest.deny = true })
    await page.keyboard.press('Enter')
    await alert(/Could not exit fullscreen/)
    await focused(exit)
    await button('Back').focus()
    await page.keyboard.press('Escape')
    await focused(enter)
    await page.evaluate(() => { window.fullscreenTest.deny = false })
    await page.keyboard.press('Enter')
    await page.evaluate(() => window.fullscreenTest.accept())
    await focused(exit)
    await page.keyboard.press('Enter')
    await focused(enter)
    await page.evaluate(() => window.fullscreenTest.change(document.body))
    await page.keyboard.press('Enter')
    await alert(/Exit the other fullscreen view/)
    assert.equal(await page.evaluate(() => window.fullscreenTest.exits), 2)
    await page.evaluate(() => {
      window.fullscreenTest.change(null)
      Element.prototype.requestFullscreen = undefined
    })
    await page.keyboard.press('Enter')
    await alert(/Fullscreen is unavailable/)
    await focused(enter)
    await page.keyboard.press('Shift+Tab')
    await focused(button('Back'))
    await checkWidth(page)
    assert.deepEqual(inputs, [])
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(mode, width, 'fullscreen ownership, permission, Escape, toolbar focus and unavailable API')
    return
  }
  if (process.argv.includes('--console-session')) {
    const sockets = []
    await page.routeWebSocket('**/*', socket => {
      const events = []
      sockets.push({ socket, events })
      socket.onMessage(message => events.push(JSON.parse(message)))
    })
    await page.addInitScript(() => {
      const original = window.createImageBitmap
      window.framesToDecode = []
      window.createImageBitmap = (blob, ...args) => {
        if (blob.type !== 'image/jpeg') return original(blob, ...args)
        return new Promise(resolve => {
          const buffer = new OffscreenCanvas(2, 2)
          buffer.getContext('2d').fillRect(0, 0, 2, 2)
          const bitmap = buffer.transferToImageBitmap()
          window.framesToDecode.push({ bitmap, finish: () => resolve(bitmap) })
        })
      }
    })
    const canvas = page.locator('main canvas')
    const ready = page.locator('[data-vm-id="vm1"] button:enabled').filter({ hasText: 'Capture keyboard' })
    const frame = (i, w) => sockets[i].socket.send(Buffer.from([1, w, 0, 90, 0, 1]))
    async function finish(index, width) {
      await page.waitForFunction(i => !!window.framesToDecode[i], index)
      await page.evaluate(i => window.framesToDecode[i].finish(), index)
      await page.waitForFunction(i => window.framesToDecode[i].bitmap.width === 0, index)
      assert.equal(await canvas.evaluate(el => el.width), width)
    }
    const pointer = (type, buttons) => canvas.evaluate((el, [type, buttons]) => {
      const rect = el.getBoundingClientRect()
      const EventType = type === 'wheel' ? WheelEvent : MouseEvent
      el.dispatchEvent(new EventType(type, { bubbles: true, cancelable: true, button: 0, buttons,
        clientX: rect.left + 5, clientY: rect.top + 5, deltaY: 1 }))
    }, [type, buttons])
    async function received(i, count) {
      for (let n = 0; n < 100 && sockets[i].events.length < count; n++)
        await new Promise(resolve => setTimeout(resolve, 20))
      return sockets[i].events.map(e => [e.type, e.buttons ?? e.delta])
    }
    await visit('/vms/vm1/console')
    await ready.waitFor()
    frame(0, 100)
    frame(0, 120)
    await finish(1, 120)
    await finish(0, 120)
    await pointer('mousedown', 1)
    await button('Back').dispatchEvent('mouseup', { buttons: 0 })
    await pointer('wheel', 0)
    await pointer('mousedown', 1)
    assert.deepEqual(await received(0, 7), [
      ['mouse_move', 1], ['mouse_rel', 1], ['mouse_move', 0], ['mouse_rel', 0],
      ['mouse_wheel', 1], ['mouse_move', 1], ['mouse_rel', 1],
    ])
    frame(0, 140)
    await page.waitForFunction(() => window.framesToDecode.length === 3)
    await sockets[0].socket.close()
    await page.locator('main').getByText('Disconnected', { exact: true }).waitFor()
    await pointer('wheel', 0)
    await pointer('mousemove', 1)
    await ready.waitFor()
    assert.equal(sockets.length, 2)
    frame(1, 160)
    await finish(3, 160)
    await finish(2, 160)
    await pointer('mouseup', 0)
    await pointer('mousemove', 1)
    await pointer('wheel', 0)
    assert.deepEqual(await received(1, 2), [['mouse_move', 0], ['mouse_wheel', 1]])
    await button('Enter fullscreen').focus()
    await page.keyboard.press('Tab')
    await ready.and(page.locator(':focus')).waitFor()
    await checkWidth(page)
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(mode, width, 'ordered frames, outside mouse release, reconnect and toolbar')
    return
  }
  if (process.argv.includes('--console-keys')) {
    const sockets = []
    await page.routeWebSocket('**/*', socket => {
      const session = { path: new URL(socket.url()).pathname, keys: [] }
      sockets.push(session)
      socket.onMessage(message => {
        const input = JSON.parse(message)
        if (input.type === 'key') session.keys.push([input.code, input.pressed])
        else errors.push(input.type)
      })
    })
    const canvas = page.locator('main canvas')
    const bar = page.getByRole('group', { name: 'Console keyboard' })
    const capture = button('Capture keyboard')
    const focused = locator => locator.and(page.locator(':focus')).waitFor()
    async function enterGuest() {
      await page.keyboard.press('Enter')
      await focused(canvas)
      await bar.getByText(/Keyboard captured.*Tab goes to the guest/).waitFor()
      await bar.getByText('Ctrl+Alt+G').waitFor()
      assert(await bar.evaluate(el => el.scrollWidth <= el.clientWidth && el.getBoundingClientRect().top >= 0))
      await checkWidth(page)
    }
    await visit('/vms/vm1/console')
    await page.locator('[data-vm-id="vm1"] button:enabled').filter({ hasText: 'Capture keyboard' }).waitFor()
    await button('Enter fullscreen').focus()
    await page.keyboard.press('Tab')
    await focused(capture)
    await page.keyboard.press('Tab')
    await focused(button('Ctrl+Alt+Del'))
    await page.keyboard.press('Shift+Tab')
    await focused(capture)
    await enterGuest()
    await page.keyboard.press('Tab')
    await page.keyboard.press('Control+Alt+g')
    await focused(capture)
    await page.keyboard.press('Shift+Tab')
    await focused(button('Enter fullscreen'))
    await page.keyboard.press('Tab')
    await enterGuest()
    await page.keyboard.down('Shift')
    await button('Back').focus()
    await page.keyboard.up('Shift')
    await capture.focus()
    await enterGuest()
    await page.keyboard.down('Alt')
    await page.evaluate(() => window.dispatchEvent(new Event('blur')))
    await capture.waitFor()
    await page.keyboard.up('Alt')
    await capture.focus()
    await enterGuest()
    await page.keyboard.down('Shift')
    // Change the real router parameter while Shift is still physically held.
    await page.evaluate(() => {
      history.pushState({}, '', '/vms/vm2/console')
      dispatchEvent(new PopStateEvent('popstate'))
    })
    await page.locator('[data-vm-id="vm2"] button:enabled').filter({ hasText: 'Capture keyboard' }).waitFor()
    await capture.focus()
    await enterGuest()
    await page.keyboard.up('Shift')
    await page.keyboard.press('Tab')
    await page.keyboard.press('Control+Alt+g')
    await focused(capture)
    const tab = [[15, true], [15, false]]
    const release = [[29, true], [56, true], [56, false], [29, false]]
    const expected = [
      { path: '/ws/console/vm1', keys: [...tab, ...release, [42, true], [42, false], [56, true], [56, false], [42, true], [42, false]] },
      { path: '/ws/console/vm2', keys: [...tab, ...release] },
    ]
    for (let i = 0; i < 100 && expected.some((s, j) => (sockets[j]?.keys.length ?? 0) < s.keys.length); i++)
      await new Promise(resolve => setTimeout(resolve, 20))
    assert.deepEqual(sockets, expected)
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(mode, width, 'local Tab, captured Tab, keyboard release, blur and VM switch')
    return
  }
  if (process.argv.includes('--lazy-console')) {
    const main = page.locator('main')
    const keys = []
    const sockets = []
    await page.routeWebSocket('**/*', socket => {
      sockets.push(new URL(socket.url()).pathname)
      socket.onMessage(message => keys.push(JSON.parse(message).type))
    })
    let release
    const gate = new Promise(resolve => { release = resolve })
    let requests = 0
    const chunk = /\/assets\/VmConsole-[^/]+\.js$/
    await page.route(chunk, async route => {
      requests++
      await gate
      await route.fulfill({ status: 404, body: 'Old asset removed' })
    })
    await visit('/machines/list')
    const consoleLink = main.getByRole('link', { name: 'Console for billing-db', exact: true })
    await consoleLink.waitFor()
    assert.equal(requests, 0)
    await consoleLink.press('Enter')
    await main.getByText('Loading page…').waitFor()
    await page.waitForURL(origin + '/vms/vm0/console')
    if (width < 1024) await navigationChecks(page, button)
    else await page.locator('aside').waitFor()
    await checkWidth(page)
    release()
    await main.getByRole('alert').filter({ hasText: /portal may have been updated/ }).waitFor()
    assert(requests > 0)
    assert.deepEqual(sockets, [])
    await checkWidth(page)
    await page.unroute(chunk)
    await button('Reload this page').press('Enter')
    await main.locator('canvas').waitFor()
    assert.equal(page.url(), origin + '/vms/vm0/console')
    await main.getByText('Disconnected', { exact: true }).waitFor({ state: 'hidden' })
    assert.deepEqual(sockets, ['/ws/console/vm0'])
    await button('Back').focus()
    await page.keyboard.press('Tab')
    await button('Enter fullscreen').and(page.locator(':focus')).waitFor()
    await page.keyboard.press('Shift+Tab')
    await button('Back').and(page.locator(':focus')).waitFor()
    await page.keyboard.press('Enter')
    await page.waitForURL(origin + '/vms/vm0')
    await main.getByText('billing-db', { exact: true }).first().waitFor()
    assert.deepEqual(keys, [])
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    await checkWidth(page)
    console.log(mode, width, 'lazy console, visible navigation, stale module, direct reload, keyboard and isolated socket')
    return
  }
  if (process.argv.includes('--close-history') || process.argv.includes('--close-refresh')) {
    const gap = { role: 'source', code: 'verify_coresan_flush_and_close', host_id: 'h0' }
    overrides.set('vms/vm0/ha', [{ ...policy, missing_evidence: [gap], ram_mirror: { ...policy.ram_mirror, missing_evidence: [gap] } }])
    const task = { ...datasets.tasks[0], id: 'transfer', status: 'completed', progress_pct: 100 }
    overrides.set('tasks', [[task, { ...task, id: 'other', target_id: 'vm01' }]])
    overrides.set('tasks/transfer', [task])
    overrides.set('vms/vm0/migration/status', [completedSnapshot(installedSnapshot())])
    overrides.set('events', [[{ id: 8, severity: 'info', target_type: 'vm', target_id: 'vm0',
      message: 'Migration completed', created_at: '2026-03-01T10:01:01Z' }]])
    overrides.set('drs/recommendations', [[{ id: 1, vm_id: 'vm0', status: 'pending' }]])
    const main = page.locator('main')
    const link = main.getByRole('link', { name: 'Review migration diagnosis for vm0', exact: true })
    const warning = main.getByText(/VM start blocked · CoreSAN CLOSE remains unverified for vm0/)
    async function openDiagnosis() {
      await warning.waitFor()
      assert.equal(await link.getAttribute('href'), '/vms/vm0?tab=migration')
      await checkWidth(page)
      await link.press('Enter')
      await page.waitForURL(origin + '/vms/vm0?tab=migration')
      await page.locator('#migration-diagnosis:focus').waitFor()
      await main.getByText(/Migration #8 · completed/).waitFor()
      await main.getByText(/CoreSAN FLUSH and CLOSE remain unverified/).waitFor()
      for (const action of ['Power On', 'Cold migrate', 'Retry']) assert.equal(await button(action).count(), 0)
    }
    await visit('/vms/vm0?tab=ha')
    await main.getByRole('region', { name: 'CoreSAN handover' }).waitFor()
    await main.getByRole('link', { name: 'Recent VM tasks' }).press('Enter')
    await warning.waitFor()
    await main.getByRole('link', { name: 'Cold migration', exact: true }).press('Enter')
    await main.getByText('Task ID transfer').waitFor()
    await warning.waitFor()
    if (process.argv.includes('--close-refresh')) {
      const key = 'vms/vm0/ha'
      const original = overrides.get(key)
      const clear = { ...policy, missing_evidence: [], ram_mirror: { ...policy.ram_mirror, missing_evidence: [] } }
      const refresh = button('Recheck HA for vm0')
      async function recheck(focus) {
        overrides.set(key, [clear])
        await link.focus()
        await page.keyboard.press('Tab')
        await refresh.and(page.locator(':focus')).waitFor()
        await page.keyboard.press('Enter')
        await page.locator('#' + focus + ':focus').waitFor()
        await warning.waitFor({ state: 'hidden' })
        assert.equal(await link.count(), 0)
        await checkWidth(page)
      }
      overrides.set(key, [{ ...clear, vm_id: 'vm01' }])
      await refresh.press('Enter')
      await main.getByText(/CLOSE remains unverified. Review the current HA policy/).waitFor()
      await warning.waitFor()
      await recheck('migration-diagnosis')
      await main.getByText(/CoreSAN FLUSH and CLOSE remain unverified/).waitFor({ state: 'hidden' })
      overrides.set(key, original)
      await visit('/vms/vm0?tab=ha')
      await main.getByRole('region', { name: 'CoreSAN handover' }).waitFor()
      await page.locator('header a[href="/"]').press('Enter')
      await warning.waitFor()
      let release
      overrides.set(key, new Promise(resolve => { release = resolve }))
      const aborted = page.waitForEvent('requestfailed', req => req.url() === origin + '/api/' + key)
      await refresh.press('Enter')
      await main.getByText('Checking current HA status…').waitFor()
      await link.press('Enter')
      await page.locator('#migration-diagnosis:focus').waitFor()
      await aborted
      release([clear])
      await main.getByText(/CoreSAN FLUSH and CLOSE remain unverified/).waitFor()
      await page.goBack()
      await warning.waitFor()
      overrides.set(key, [{}, 503])
      await refresh.press('Enter')
      await main.getByText(/Cannot read HA status/).waitFor()
      await warning.waitFor()
      await recheck('cluster-overview')
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'CLOSE recheck, wrong VM, aborted and failed reads, task and dashboard focus')
      return
    }
    await button('Show all recent tasks').press('Enter')
    await main.getByRole('link', { name: 'VM · vm01', exact: true }).waitFor()
    assert.equal(await main.locator('tbody tr').filter({ hasText: 'VM start blocked' }).count(), 1)
    await main.locator('tbody tr').filter({ hasText: 'VM start blocked' }).getByText('completed', { exact: true }).waitFor()
    await openDiagnosis()
    await page.locator('header a[href="/"]').press('Enter')
    await main.getByText('Migration completed', { exact: true }).waitFor()
    await main.getByText(/Proposed moves only/).waitFor()
    await openDiagnosis()
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'completed task and separate CLOSE hold, exact VM, dashboard and task links, read only')
    return
  }
  if (cluster && process.argv.includes('--cold-source')) {
    await page.clock.install()
    const inputs = []
    await page.routeWebSocket('**/*', socket => socket.onMessage(msg => inputs.push(JSON.parse(msg).type)))
    const key = 'vms/vm0'
    const status = key + '/migration/status'
    const dialog = page.getByRole('dialog', { name: 'Cold migration' })
    const approval = dialog.getByRole('checkbox')
    const start = button('Start cold migration')
    const select = dialog.getByLabel('Destination host')
    const diagnosis = dialog.getByRole('link', { name: 'Migration diagnosis' })
    function machine(change = {}) {
      const vm = { ...vms[0], ...change }
      overrides.set(key, [{ vm, config: { ...vm, disk_images: ['/vmm/san/archive/billing.raw'] } }])
    }
    async function open(state) {
      machine({ state })
      await visit('/vms/vm0')
      await button('Cold migrate').press('Enter')
      await dialog.getByText(/Remote cold migration requires a confirmed stopped source/).waitFor()
    }
    async function approve(expert) {
      await open('stopped')
      if (expert) await button('Expert mode').press('Enter')
      await select.selectOption('h1')
      if (!expert) await button('Next').press('Enter')
      await approval.press('Space')
      assert(await start.isEnabled())
    }
    async function poll(change) {
      machine(change)
      const refreshed = page.waitForResponse(res => res.url() === origin + '/api/' + key)
      await page.clock.fastForward(3500)
      await refreshed
    }
    for (const state of ['running', 'paused', 'unknown']) {
      await open(state)
      await dialog.getByText('Source state · ' + state, { exact: false }).waitFor()
      if (state !== 'unknown') {
        await select.selectOption('h1')
        await dialog.getByRole('button', { name: 'Check CPU profile' }).waitFor()
      }
      assert(await button('Next').isDisabled())
      await button('Expert mode').press('Enter')
      assert(await start.isDisabled())
      assert.equal(await approval.count(), 0)
      await checkWidth(page)
      await page.keyboard.press('Tab')
      await diagnosis.and(page.locator(':focus')).waitFor()
      await page.keyboard.press('Enter')
      await page.locator('#migration-diagnosis:focus').waitFor()
      await page.getByText('No cold migration found for this VM.').waitFor()
    }
    await approve(false)
    await poll({ host_id: 'h1' })
    await diagnosis.and(page.locator(':focus')).waitFor()
    await poll({})
    await dialog.getByText(/source changed or could not be verified/).waitFor()
    assert.equal(await approval.count(), 0)
    assert(await start.isDisabled())
    await page.keyboard.press('Escape')

    await approve(true)
    let release
    overrides.set(status, new Promise(resolve => { release = resolve }))
    const pending = page.waitForRequest(req => req.url() === origin + '/api/' + status)
    await start.press('Enter')
    await pending
    await poll({ state: 'paused' })
    await diagnosis.and(page.locator(':focus')).waitFor()
    release(noMigration)
    overrides.set(status, noMigration)
    assert(await start.isDisabled())
    assert.equal(await approval.count(), 0)
    await page.keyboard.press('Escape')

    // The source can change between inventory polls, after the last approval.
    await approve(false)
    await page.clock.pauseAt(new Date(await page.evaluate(() => Date.now() + 1000)))
    await page.route(origin + '/api/' + key, route => {
      if (route.request().method() !== 'GET' || route.request().headers()['cache-control'] !== 'no-cache') return route.fallback()
      return route.fulfill({ json: { vm: { ...vms[0], state: 'running' }, config: overrides.get(key)[0].config } })
    })
    await start.press('Enter')
    await dialog.getByText(/Cannot confirm a stopped VM.*No migration was requested/).waitFor()
    await diagnosis.and(page.locator(':focus')).waitFor()
    assert.equal(await start.count(), 0)
    await checkWidth(page)
    assert.deepEqual(inputs, [])
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'stopped source required, read-only CPU, changed owner, aborted check and fresh inventory veto')
    return
  }
  if (cluster && process.argv.includes('--cold-guidance')) {
    const main = page.locator('main')
    const dialog = page.getByRole('dialog', { name: 'Maintenance impact' })
    overrides.set('vms', [['running', 'paused', 'unknown', 'stopped'].map((state, i) => ({ ...vms[i], state, host_id: 'h0' }))])
    await visit('/cluster/hosts/h0')
    await button('Enter Maintenance').press('Enter')
    const cold = dialog.getByRole('radio', { name: 'Cold migration' })
    const shutdown = dialog.getByRole('radio', { name: 'Shut down running VMs' })
    await dialog.getByText(/Running, paused or unverified VMs can remain/).waitFor()
    assert(await cold.isChecked())
    await dialog.getByRole('checkbox').press('Space')
    await shutdown.press('Space')
    await dialog.getByText(/Only running VMs receive a stop request/).waitFor()
    assert(await button('Confirm maintenance').isDisabled())
    await cold.press('Space')
    assert(await button('Confirm maintenance').isDisabled())
    await checkWidth(page)
    await page.keyboard.press('Escape')
    overrides.set('drs/recommendations', [[{ id: 1, cluster_id: 'c1', vm_id: 'vm0', vm_name: 'billing-db',
      source_host_id: 'h0', source_host_name: 'source', target_host_id: 'h1', target_host_name: 'backup',
      priority: 'high', reason: 'Load', status: 'pending', created_at: '2026-04-04' }]])
    overrides.set('vms/vm0/ha', [{ ...policy, missing_evidence: [], ram_mirror: { ...policy.ram_mirror, missing_evidence: [] } }])
    overrides.set('vms/vm0', [{ vm: { ...vms[0], state: 'paused' }, config: { ...vms[0], disk_images: ['/vmm/san/archive/a.raw'] } }])
    await visit('/')
    await main.getByText(/Proposed moves only.*confirmed stopped source/).waitFor()
    await main.getByRole('link', { name: /DRS Recommendations/ }).press('Enter')
    const row = main.getByRole('article', { name: 'Recommendation 1' })
    await row.getByText(/Apply requires a confirmed stopped source/).waitFor()
    await row.getByText(/Checking VM recovery/).waitFor({ state: 'hidden' })
    await row.getByRole('button', { name: 'Apply' }).press('Enter')
    await row.getByText(/Cannot confirm a stopped VM/).waitFor()
    await row.getByRole('link', { name: 'Migration diagnosis' }).and(page.locator(':focus')).waitFor()
    await checkWidth(page)
    await page.keyboard.press('Enter')
    await page.locator('#migration-diagnosis:focus').waitFor()
    await main.getByText(/A stopped state alone does not authorize/).waitFor()
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'separate maintenance modes, stopped-only DRS, dashboard and keyboard diagnosis')
    return
  }
  if (cluster && process.argv.includes('--source-generation')) {
    const key = 'vms/vm0/migration/status'
    const data = installedSnapshot()
    const main = page.locator('main')
    const refresh = button('Refresh diagnosis')
    function status(code, runtime, host_id = 'h0') {
      const side = (node, defined) => ({ host_id: node, local_start: defined ? 'active' : 'undefined', error: null,
        fence_matches_task: null, observation: { node, vm: 'vm0', defined, runtime: defined ? runtime : 'absent',
          fence: { state: 'clear' }, writer_handoff_pending: false } })
      const journal = code === 'invalid_source_start_generation'
        ? { last_confirmed_step: null, pending_step: null, stop_checkpoint: null,
            task: { ...data.task, target_vm_start_id: null }, ack_journal: { format: 'unavailable' } }
        : { last_confirmed_step: 'target_checked', pending_step: 'check_source',
            ack_journal: { format: 'v1', entries: data.ack_journal.entries.slice(0, 5) } }
      overrides.set(key, [{ ...data, ...journal,
        source: side('h0', true), target: side('h1', false), recovery: { cluster_start_blocked: true,
          ha_blocked: false, target_start: null, next_checks: [{ code, host_id }] } }])
    }
    status('source_start_generation_changed', 'running')
    await visit('/vms/vm0?tab=migration')
    const changed = main.getByText(/active source instance has changed since CheckSource/)
    await changed.waitFor()
    await main.getByText(/Handover is unverified/).waitFor()
    await checkWidth(page)
    status('missing_source_start_generation', 'paused')
    await refresh.press('Enter')
    await main.getByText(/source instance cannot be identified reliably.*Shutdown is unconfirmed/).waitFor()
    assert.equal(await changed.count(), 0)
    assert.equal(await main.getByText(/current destination start ID/).count(), 0)
    assert.equal(await main.getByRole('button', { name: /retry|start|power on/i }).count(), 0)
    await checkWidth(page)
    status('invalid_source_start_generation', 'paused')
    await refresh.press('Enter')
    const damaged = main.getByRole('listitem').filter({ hasText: /source start record is damaged, unreadable or bound to the wrong migration.*Shutdown is unconfirmed/ })
    await damaged.waitFor()
    await damaged.filter({ hasText: /berlin-01 \(h0\)/ }).waitFor()
    assert.equal(await main.getByText(/source instance cannot be identified reliably/).count(), 0)
    await main.getByRole('alert').getByText(await journalTitle(page), { exact: true }).waitFor()
    await main.getByText('Destination start · Status unknown', { exact: true }).waitFor()
    await main.getByRole('region', { name: 'Historical destination start' }).getByText(/Unknown. No matching start receipt/).waitFor()
    assert.equal(await main.getByRole('region', { name: 'CoreSAN stop checkpoint' }).count(), 0)
    assert.doesNotMatch(await main.innerText(), /[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}/i)
    assert.equal(await main.getByRole('button', { name: /retry|start|power on/i }).count(), 0)
    await checkWidth(page)
    for (const code of ['invalid_source_start_generation', 'source_start_generation_changed']) {
      status(code, 'running', 'h1')
      const response = page.waitForResponse(r => r.url().endsWith('/api/' + key))
      await refresh.press('Enter')
      await response
      await main.getByText(/Controller checks unavailable or inconsistent/).waitFor()
      assert.equal(await changed.count(), 0)
      assert.equal(await damaged.count(), 0)
    }
    assert(await refresh.evaluate(el => el === document.activeElement))
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'source generation changed, missing, damaged and wrong host without restart or migration request')
    return
  }
  if (process.argv.includes('--migration-session')) {
    const status = 'vms/vm0/migration/status'
    const dialog = page.getByRole('dialog', { name: 'Cold migration' })
    const posts = []
    const sessions = []
    await page.route(origin + '/api/vms/vm0/migrate', route => {
      posts.push([route.request().method(), route.request().postDataJSON()])
      overrides.set(status, [installedSnapshot()])
      return route.abort('connectionreset')
    })
    await page.route(origin + '/api/auth/login', route => {
      sessions.push(route.request().method())
      return route.fulfill({ json: { access_token: 'fixture-second', user: { username: 'second', role: 'admin' } } })
    })
    async function submit(expert) {
      await button('Cold migrate').press('Enter')
      if (expert) await button('Expert mode').press('Enter')
      await dialog.getByLabel('Destination host').selectOption('h1')
      if (!expert) await button('Next').press('Enter')
      await dialog.getByRole('checkbox').press('Space')
      await button('Start cold migration').press('Enter')
      await dialog.getByRole('link', { name: 'Migration diagnosis' }).and(page.locator(':focus')).waitFor()
      await checkWidth(page)
    }
    await visit('/vms/vm0')
    await submit(false)
    await dialog.getByText(/Migration request unconfirmed/).waitFor()
    await page.reload()
    await submit(true)
    await dialog.getByRole('alert').filter({ hasText: /earlier migration.*No migration was requested/ }).waitFor()
    assert.equal(await button('Start cold migration').count(), 0)
    await page.keyboard.press('Escape')
    await page.getByTitle('Sign out').press('Enter')
    await page.getByPlaceholder('admin').fill('second')
    // The local login fixture accepts an empty password.
    await button('Sign In').press('Enter')
    await page.locator('header').getByText('second').waitFor({ state: 'attached' })
    if (width < 1024) await button('Open navigation').press('Enter')
    if (await button('Inventory').getAttribute('aria-pressed') === 'false') await button('Inventory').press('Enter')
    await expandClusterInventory(page)
    await page.locator('aside a[href="/vms/vm0"]').first().press('Enter')
    await submit(false)
    await dialog.getByRole('alert').filter({ hasText: /earlier migration.*No migration was requested/ }).waitFor()
    await page.keyboard.press('Enter')
    await page.locator('#migration-diagnosis:focus').waitFor()
    await page.getByText(/Migration #8 · Manual review required/).waitFor()
    overrides.set('drs/recommendations', [[{ id: 1, cluster_id: 'c1', vm_id: 'vm0', vm_name: 'billing-db',
      source_host_id: 'h0', source_host_name: 'source', target_host_id: 'h1', target_host_name: 'backup',
      priority: 'high', reason: 'Load', status: 'pending', created_at: '2026-04-04' }]])
    overrides.set('vms/vm0/ha', [{ ...policy, missing_evidence: [], ram_mirror: { ...policy.ram_mirror, missing_evidence: [] } }])
    await visit('/cluster/drs')
    const row = page.getByRole('article', { name: 'Recommendation 1' })
    await row.waitFor()
    await row.getByText(/Checking VM recovery/).waitFor({ state: 'hidden' })
    await button('Apply').press('Enter')
    await row.getByRole('link', { name: 'Migration diagnosis' }).and(page.locator(':focus')).waitFor()
    await row.getByText(/earlier migration.*No migration was requested/).waitFor()
    assert(await button('Apply').isDisabled())
    assert.deepEqual(posts, [['POST', { target_host_id: 'h1' }]])
    assert.deepEqual(sessions, ['POST'])
    assert.deepEqual(diagnoses, Array(5).fill(['admin', status, 'GET']))
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    await checkWidth(page)
    console.log(width, 'lost POST, full reload, new account and DRS blocked by live VM diagnosis')
    return
  }
  if (process.argv.includes('--migration-identity')) {
    const first = '029acb37-8b2c-4c62-9b5b-319a948a4f01'
    const second = '029acb37-8b2c-4c62-9b5b-319a948a4f02'
    const target = 'af73bfcd-62db-423b-bb30-29d02c42aa83'
    const twins = [first, second].map(id => ({ ...vms[0], id }))
    const detail = vm => [{ vm, config: { ...vm, disk_images: ['/vmm/san/archive/' + vm.id + '.raw'] } }]
    overrides.set('hosts', [[hosts[0], { ...hosts[1], id: target }]])
    overrides.set('vms', [twins])
    overrides.set('vms/' + first, detail(twins[0]))
    let release
    overrides.set('vms/' + second, new Promise(resolve => { release = resolve }))
    const status = id => 'vms/' + id + '/migration/status'
    overrides.set(status(first), noMigration)
    overrides.set(status(second), [{}, 403])
    const posts = []
    await page.route(origin + '/api/vms/' + first + '/migrate', route => {
      const req = route.request()
      if (req.method() !== 'POST') return route.fallback()
      posts.push(req.postDataJSON())
      const invalid = width === 320 ? {} : width === 390
        ? { task_id: 'foreign-task', target_host_id: 'h0' } : { task_id: 'foreign-task', vm_id: second }
      return route.fulfill({ json: { ok: true, action: 'migration_started', migration_type: 'cold', ...invalid } })
    })
    await visit('/vms/' + first)
    const main = page.locator('main')
    const dialog = page.getByRole('dialog', { name: 'Cold migration' })
    await button('Cold migrate').press('Enter')
    await dialog.getByLabel('Destination host').selectOption(target)
    await button('Next').press('Enter')
    await dialog.getByRole('checkbox').press('Space')
    await button('Start cold migration').press('Enter')
    const link = dialog.getByRole('link', { name: 'Migration diagnosis' })
    await link.and(page.locator(':focus')).waitFor()
    await dialog.getByText('VM ID · ' + first, { exact: true }).waitFor()
    await dialog.getByText('Requested destination · ' + target, { exact: true }).waitFor()
    assert.equal(await dialog.getByRole('link').count(), 1)
    assert.equal(await link.getAttribute('href'), '/vms/' + first + '?tab=migration')
    assert.equal(await button('Start cold migration').count(), 0)
    await checkWidth(page)
    await page.keyboard.press('Enter')
    await main.getByText('No cold migration found for this VM.').waitFor()
    await main.getByText('VM ID · ' + first, { exact: true }).waitFor()
    await button('General').press('Enter')
    await (await migrationNotice(page, first, target)).review.waitFor()
    await checkWidth(page)
    assert.equal(await button('Power On').count(), 0)
    assert.equal(await button('Cold migrate').count(), 0)
    if (width < 1024) await button('Open navigation').press('Enter')
    if (await button('Inventory').getAttribute('aria-pressed') === 'false') await button('Inventory').press('Enter')
    await expandClusterInventory(page)
    await page.locator('aside').getByRole('link', { name: twins[1].name + ' · ' + second, exact: true }).press('Enter')
    await main.getByText('Loading machine…').waitFor()
    assert.equal(await button('Power On').count(), 0)
    release(detail(twins[1]))
    await button('Power On').waitFor()
    await button('Cold migrate').press('Enter')
    await dialog.getByLabel('Destination host').waitFor()
    assert.equal(await dialog.getByLabel('Destination host').inputValue(), '')
    await page.keyboard.press('Escape')
    await button('Migration diagnosis').press('Enter')
    await main.getByText('Operator access is required.').waitFor()
    await main.getByText('VM ID · ' + second, { exact: true }).waitFor()
    assert.equal(await main.getByText(first, { exact: false }).count(), 0)
    assert.deepEqual(diagnoses, [first, first, second].map(id => ['admin', status(id), 'GET']))
    assert.deepEqual(posts, [{ target_host_id: target }])
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    await checkWidth(page)
    console.log(width, 'unconfirmed receipt, long IDs, tab and inventory switch to a same-name VM')
    return
  }
  if (process.argv.includes('--migration-review')) {
    await page.clock.install()
    const disk = '/vmm/san/archive/billing.raw'
    const config = { ...vms[0], disk_images: [disk], iso_image: '' }
    function machine(change) {
      overrides.set('vms/vm0', [{ vm: vms[0], config: { ...config, ...change } }])
    }
    const dialog = page.getByRole('dialog', { name: 'Cold migration' })
    const approval = dialog.getByRole('checkbox')
    const start = button('Start cold migration')
    const focused = item => item.and(page.locator(':focus')).waitFor()
    async function approve() {
      await approval.waitFor()
      assert(!await approval.isChecked())
      assert(await start.isDisabled())
      await approval.press('Space')
      assert(await approval.isChecked())
      assert(await start.isEnabled())
    }
    machine({ disk_images: [disk, '', disk] })
    await visit('/vms/vm0')
    await button('Cold migrate').press('Enter')
    await dialog.getByRole('alert').filter({ hasText: /Disk slot 0 and Disk slot 2/ }).waitFor()
    assert(await button('Next').isDisabled())
    await checkWidth(page)
    await button('Expert mode').press('Enter')
    machine({ iso_image: disk })
    await page.clock.fastForward(3500)
    await dialog.getByRole('alert').filter({ hasText: /Disk slot 0 and ISO slot/ }).waitFor()
    assert(await start.isDisabled())
    assert.equal(await approval.count(), 0)
    await checkWidth(page)
    machine({})
    await page.clock.fastForward(3500)
    await button('Guided setup').press('Enter')
    await dialog.getByLabel('Destination host').selectOption('h1')
    await button('Next').press('Enter')
    await approve()
    for (const [change, text] of [
      [{ cpu_cores: 4 }, '4 vCPU · 4.0 GB'],
      [{ cpu_cores: 4, ram_mb: 8192 }, '4 vCPU · 8.0 GB'],
    ]) {
      machine(change)
      await page.clock.fastForward(3500)
      await dialog.getByText(text, { exact: true }).waitFor()
      await dialog.getByText(/then confirm again/).waitFor()
      await approve()
    }
    overrides.set('hosts', [[hosts[0], { ...hosts[1], free_ram_mb: 1024 }]])
    await page.clock.fastForward(11000)
    await dialog.getByText(/No eligible target/).waitFor()
    assert.equal(await approval.count(), 0)
    assert(await start.isDisabled())
    overrides.set('hosts', [hosts])
    await page.clock.fastForward(11000)
    await dialog.getByText(/then confirm again/).waitFor()
    await checkWidth(page)
    await approve()
    await page.keyboard.press('Escape')
    await focused(button('Cold migrate'))
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'exact duplicate slots, CPU and RAM changes, fresh keyboard consent after destination recovery')
    return
  }
  if (process.argv.includes('--migration-hold')) {
    const language = width === 390 ? 'en' : 'de'
    await page.addInitScript(value => Object.defineProperty(navigator, 'language', { value }), language === 'de' ? 'de-DE' : 'en-US')
    const posts = []
    await page.route(origin + '/api/vms/vm0/migrate', route => {
      posts.push([route.request().method(), route.request().postDataJSON()])
      return route.abort('connectionreset')
    })
    const status = 'vms/vm0/migration/status'
    overrides.set(status, noMigration)
    await visit('/vms/vm0')
    const dialog = page.getByRole('dialog', { name: 'Cold migration' })
    const { warning, review } = await migrationNotice(page)
    await button('Cold migrate').press('Enter')
    await dialog.getByLabel('Destination host').selectOption('h1')
    await button('Next').press('Enter')
    await dialog.getByRole('checkbox').press('Space')
    await button('Start cold migration').press('Enter')
    await dialog.getByRole('link', { name: 'Migration diagnosis' }).and(page.locator(':focus')).waitFor()
    await page.keyboard.press('Tab')
    await button('Close').and(page.locator(':focus')).waitFor()
    await page.keyboard.press('Enter')
    await review.and(page.locator(':focus')).waitFor()
    assert.equal(await warning.getAttribute('lang'), language)
    assert.equal(await warning.count(), 1)
    assert.equal(await review.getAttribute('href'), '/vms/vm0?tab=migration')
    assert.equal(await button('Cold migrate').count(), 0)
    await checkWidth(page)
    await page.keyboard.press('Enter')
    await page.locator('#migration-diagnosis:focus').waitFor()
    await page.getByText('No cold migration found for this VM.').waitFor()
    assert.equal(await warning.count(), 1)
    assert.equal(await review.count(), 0)
    await button('General').press('Enter')
    await review.waitFor()
    assert.equal(await button('Cold migrate').count(), 0)
    const completed = completedSnapshot(installedSnapshot())
    overrides.set(status, [completed])
    await review.press('Enter')
    await page.getByText(/Migration #8 · completed/).waitFor()
    await warning.waitFor()
    // The latest record alone cannot clear the warning while inventory still says h0.
    overrides.set('vms/vm0', [{ vm: { ...vms[0], host_id: 'h1', state: 'running' },
      config: { ...vms[0], disk_images: ['/vmm/san/archive/billing.raw'] } }])
    await button('Refresh diagnosis').press('Enter')
    await warning.waitFor({ state: 'hidden' })
    await button('General').press('Enter')
    await button('Cold migrate').waitFor()
    assert.deepEqual(posts, [['POST', { target_host_id: 'h1' }]])
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    await checkWidth(page)
    console.log(width, 'unconfirmed manual move, close focus, empty diagnosis and verified placement')
    return
  }
  if (process.argv.includes('--ha-disks')) {
    const main = page.locator('main')
    const path = '/vmm/san/archive/' + 'billing'.repeat(22) + '.raw'
    const vm = { ...vms[0], name: 'billing-db'.repeat(12) }
    const foreign = 'Disk(2): disk assigned to another VM'
    const missing = 'Disk inventory: assigned disk missing from the VM slots'
    if (process.argv.includes('--ha-inventory-retry')) {
      const de = width === 320
      await page.addInitScript(lang => Object.defineProperty(navigator, 'language', { value: lang }), de ? 'de-DE' : 'en-US')
      const key = 'vms/vm0/ha'
      overrides.set(key, [{ error: 'HA policy database unavailable' }, 500])
      await visit('/vms/vm0?tab=ha')
      const refresh = button('Refresh HA')
      const error = main.getByText(de ? /Controller konnte die HA-Daten/ : /Cannot read HA policy from the controller/)
      await error.waitFor()
      assert.doesNotMatch(await main.innerText(), /Check administrator access|An assigned disk is missing/)
      await main.locator('#ha-heading:focus').waitFor()
      await page.keyboard.press('Tab')
      const unreadable = main.getByText(de ? /CoreSAN-Inventar ist nicht lesbar/ : /Cannot read the CoreSAN inventory/)
      const absent = main.getByText(/An assigned disk is missing/)
      for (const reason of ['Disk inventory unavailable', missing]) {
        overrides.set(key, [{ ...policy, mode: 'restart', blockers: [reason], missing_evidence: [],
          ram_mirror: { available: false, blockers: [reason], missing_evidence: [] } }])
        await refresh.and(page.locator(':focus')).waitFor()
        await page.keyboard.press('Enter')
        const unavailable = reason !== missing
        await (unavailable ? unreadable : absent).waitFor()
        assert.equal(await (unavailable ? absent : unreadable).count(), 0)
        assert.equal(await error.count(), 0)
        assert.equal(await main.getByText('Disk inventory unavailable', { exact: true }).count(), 0)
        assert(await refresh.evaluate(el => document.activeElement === el))
        assert(await button('Save policy').isDisabled())
        await checkWidth(page)
      }
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'HA read failure, unavailable inventory and missing slot via keyboard refresh')
      return
    }
    const format = 'Disk(0): only raw CoreSAN images have a verified direct UDS backend'
    overrides.set('vms/vm0', [{ vm, config: { ...vm, disk_images: [path, '', '/vmm/san/archive/data.raw'] } }])
    overrides.set('vms/vm0/ha', [{ ...policy, mode: 'restart', missing_evidence: [],
      blockers: [foreign, missing, 'Source check pending'],
      ram_mirror: { available: false, missing_evidence: [], blockers: [foreign, missing, format, 'RAM check pending'] } }])
    await visit('/vms/vm0?tab=ha')
    const link = main.getByRole('link', { name: 'Review attached disks' })
    await link.waitFor()
    await main.getByText('RAM mirroring prerequisites', { exact: true }).press('Enter')
    await main.getByText('RAM check pending', { exact: true }).waitFor()
    await main.getByText('Source check pending', { exact: true }).waitFor()
    const diskRegion = main.getByRole('region', { name: 'CoreSAN disk assignments' })
    assert.equal(await diskRegion.getByText('Restart and RAM mirroring', { exact: true }).count(), 2)
    for (const reason of [foreign, missing, format]) assert.equal(await main.getByText(reason, { exact: true }).count(), 0)
    for (const help of [/Disk\(2\) · Disk assigned to another VM/, /An assigned disk is missing/, /Disk\(0\) · Raw image required/]) {
      assert.equal(await main.getByText(help).count(), 1)
    }
    await checkWidth(page)
    await link.press('Enter')
    await page.waitForURL(origin + '/vms/vm0?tab=storage')
    await page.locator('#vm-disks:focus').waitFor()
    await main.getByText(path, { exact: true }).waitFor()
    const slot = main.getByText('Disk(2)', { exact: true })
    await slot.waitFor()
    await slot.locator('..').getByText('/vmm/san/archive/data.raw', { exact: true }).waitFor()
    await checkWidth(page)
    // The controller copies the RAM blockers into the policy list in this mode.
    const mirror = [foreign, missing, format]
    for (const mode of ['ram_mirror', 'off']) {
      overrides.set('vms/vm0/ha', [{ ...policy, mode, missing_evidence: [], blockers: mode === 'ram_mirror' ? mirror : [],
        ram_mirror: { available: false, missing_evidence: [], blockers: mirror } }])
      await visit('/vms/vm0?tab=ha')
      await link.waitFor()
      assert.equal(await diskRegion.getByRole('listitem').count(), 3)
      assert.equal(await diskRegion.getByText('RAM mirroring', { exact: true }).count(), 3)
      assert.equal(await diskRegion.getByText(/Restart/).count(), 0)
      await checkWidth(page)
    }
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'HA disk conflicts, distinct RAM and restart checks, keyboard to attached disks')
    return
  }
  // Deliberately different wording proves that the code drives localization.
  const slotRefusal = { code: 'coresan_slot_proof_required', error: 'Slot evidence unavailable', vm_id: 'vm0', target_host_id: 'h1' }
  async function checkChangedPlacement(change) {
    const main = page.locator('main')
    const note = main.getByText(/vor dem Anlegen einer Aufgabe|before creating a task/)
    const disks = main.getByRole('link', { name: /Datenträger dieser VM prüfen|Review attached disks/ })
    await note.waitFor()
    await disks.waitFor()
    for (const [name, placement] of [['Moved VM', change], ['Returned VM', {}]]) {
      const vm = { ...vms[0], ...placement, name }
      overrides.set('vms/vm0', [{ vm, config: { ...vm, disk_images: ['/vmm/san/archive/billing.raw'] } }])
      await main.getByRole('heading', { name, exact: true }).waitFor()
      await main.getByText('No cold migration found for this VM.').waitFor()
      assert.equal(await note.count(), 0)
      assert.equal(await disks.count(), 0)
    }
  }
  async function checkRefusedDiagnosis(german) {
    const main = page.locator('main')
    const note = main.getByText(german ? /Migration nach h1 vor dem Anlegen einer Aufgabe/ : /migration to h1 before creating a task/)
    const disks = main.getByRole('link', { name: german ? 'Datenträger dieser VM prüfen' : 'Review attached disks' })
    await note.waitFor()
    await checkWidth(page)
    await disks.press('Enter')
    await page.waitForURL(origin + '/vms/vm0?tab=storage')
    await page.locator('#vm-disks:focus').waitFor()
    await button('Migration diagnosis').press('Enter')
    await main.getByText('No cold migration found for this VM.').waitFor()
    assert.equal(await note.count(), 0)
    assert.equal(await disks.count(), 0)
  }
  if (process.argv.includes('--migration-proof-code') || process.argv.includes('--migration-lost') || process.argv.includes('--migration-proof') || process.argv.includes('--migration-proof-ids')) {
    const scoped = process.argv.includes('--migration-proof-ids')
    const coded = process.argv.includes('--migration-proof-code')
    const proof = scoped || coded || process.argv.includes('--migration-proof')
    let context = coded ? slotRefusal : {}
    const refusal = proof ? 'CoreSAN UDS proof and verified target receipt are required for every slot' : 'Destination unavailable'
    if (proof) await page.addInitScript(() => Object.defineProperty(navigator, 'language', { value: 'de-DE' }))
    const posts = []
    let release
    const held = new Promise(resolve => { release = resolve })
    await page.route(origin + '/api/vms/vm0/migrate', async route => {
      const req = route.request()
      if (req.method() !== 'POST') return route.fallback()
      posts.push(req.postDataJSON())
      if (posts.length === 1 || proof) return route.fulfill({ status: 409, json: { error: refusal, ...context } })
      await held
      return route.abort('connectionreset')
    })
    overrides.set('vms/vm0/migration/status', noMigration)
    await visit('/vms/vm0')
    const dialog = page.getByRole('dialog', { name: 'Cold migration' })
    const approval = dialog.getByRole('checkbox')
    const start = button('Start cold migration')
    const focused = item => item.and(page.locator(':focus')).waitFor()
    const key = value => page.keyboard.press(value)
    async function submit(expert) {
      await button('Cold migrate').press('Enter')
      if (expert) await button('Expert mode').press('Enter')
      await dialog.getByLabel('Destination host').selectOption('h1')
      if (!expert) await button('Next').press('Enter')
      await approval.press('Space')
      await start.press('Enter')
    }
    if (scoped) {
      const main = page.locator('main')
      const expected = { vm_id: 'vm0', target_host_id: 'h1' }
      const rejected = /Migration abgelehnt.*CoreSAN.*Empfangsbestätigung.*ISO/
      const mismatch = /VM- oder Ziel-ID.*Ausgang ist ungewiss/
      overrides.set('drs/recommendations', [[1, 2].map(id => ({
        id, cluster_id: 'c1', vm_id: 'vm0', vm_name: 'billing-db', source_host_id: 'h0', source_host_name: 'source',
        target_host_id: 'h' + id, target_host_name: 'backup', priority: 'high', reason: 'Load', status: 'pending', created_at: '2026-04-04',
      }))])
      overrides.set('vms/vm0/ha', [{ ...policy, missing_evidence: [], ram_mirror: { ...policy.ram_mirror, missing_evidence: [] } }])
      async function expertConflict(reply, foreign) {
        context = reply
        await submit(true)
        const diagnosis = dialog.getByRole('link', { name: 'Migration diagnosis' })
        await focused(diagnosis)
        await dialog.getByRole('alert').filter({ hasText: foreign ? mismatch : rejected }).waitFor()
        assert.equal(await dialog.getByText(foreign ? rejected : mismatch).count(), 0)
        assert.equal(await start.count(), 0)
        assert.equal(await approval.count(), 0)
        if (foreign) {
          await dialog.getByText('VM ID · vm0', { exact: true }).waitFor()
          await dialog.getByText('Requested destination · h1', { exact: true }).waitFor()
        }
        await checkWidth(page)
        await key('Enter')
        await page.waitForURL(origin + '/vms/vm0?tab=migration')
        await focused(page.locator('#migration-diagnosis'))
        await main.getByText('No cold migration found for this VM.').waitFor()
        if (!foreign) await checkRefusedDiagnosis(true)
        if (foreign) {
          assert.equal(await main.getByText(/vor dem Anlegen einer Aufgabe/).count(), 0)
          await button('General').press('Enter')
          await (await migrationNotice(page)).review.waitFor()
          assert.equal(await button('Cold migrate').count(), 0)
          assert.equal(await button('Power On').count(), 0)
          // Stay in the same SPA session so DRS must observe the manual hold.
          if (width < 1024) await button('Open navigation').press('Enter')
          await button('Manage').press('Enter')
          const clusterMenu = page.locator('aside').getByRole('button', { name: 'Cluster', exact: true })
          if (await clusterMenu.getAttribute('aria-expanded') === 'false') await clusterMenu.press('Enter')
          await page.locator('aside a[href="/cluster/drs"]').press('Enter')
          for (const id of [1, 2]) {
            const row = main.getByRole('article', { name: 'Recommendation ' + id, exact: true })
            await row.getByText(/VM- oder Ziel-ID.*ungewiss.*VM vm0.*Ziel h1/).waitFor()
            await row.getByText(/Checking VM recovery/).waitFor({ state: 'hidden' })
            assert(await row.getByRole('button', { name: 'Apply' }).isDisabled())
          }
          await checkWidth(page)
        }
        assert.deepEqual(posts.splice(0), [{ target_host_id: 'h1' }])
        assert.deepEqual(writes, [])
        assert.deepEqual(errors, [])
      }
      await expertConflict(expected, false)
      await visit('/vms/vm0')
      await expertConflict({ ...expected, vm_id: 'vm1' }, true)
      await visit('/vms/vm0')
      await expertConflict({ ...expected, target_host_id: 'h2' }, true)
      console.log(width, 'manual expert 409, German guidance, foreign VM and destination keep both DRS proposals locked')
      return
    }
    if (proof) {
      await submit(false)
      const diagnosis = dialog.getByRole('link', { name: 'Migration diagnosis' })
      await focused(diagnosis)
      await dialog.getByRole('alert').filter({ hasText: /Migration abgelehnt.*CoreSAN.*Empfangsbestätigung.*ISO/ }).waitFor()
      assert.equal(await dialog.getByText(/Migration request unconfirmed/).count(), 0)
      assert.equal(await start.count(), 0)
      assert.equal(await approval.count(), 0)
      await checkWidth(page)
      await key('Enter')
      await page.waitForURL(origin + '/vms/vm0?tab=migration')
      await focused(page.locator('#migration-diagnosis'))
      await page.getByText('No cold migration found for this VM.').waitFor()
      if (coded) await checkRefusedDiagnosis(true)
      else await checkChangedPlacement({ host_id: 'h2' })
      assert.deepEqual(posts, [{ target_host_id: 'h1' }])
      assert.deepEqual(diagnoses, Array(coded ? 3 : 2).fill(['admin', 'vms/vm0/migration/status', 'GET']))
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      await checkWidth(page)
      console.log(width, 'CoreSAN per-slot proof rejection, keyboard to same VM diagnosis, one intercepted POST')
      return
    }
    // A definite refusal resets consent but leaves the draft editable.
    await submit(true)
    await focused(dialog.getByRole('alert').filter({ hasText: /Controller rejected the request.*Destination unavailable/ }))
    assert(!await approval.isChecked())
    assert(await start.isDisabled())
    await checkWidth(page)
    await button('Cancel').press('Enter')
    await focused(button('Cold migrate'))
    assert.deepEqual(posts, [{ target_host_id: 'h1' }])

    // A fresh dialog loses its only POST response. No action may resend it.
    const pending = page.waitForRequest(req => req.url() === origin + '/api/vms/vm0/migrate')
    await submit(false)
    await pending
    await key('Enter')
    release()
    const link = dialog.getByRole('link', { name: 'Migration diagnosis' })
    await focused(link)
    await dialog.getByRole('alert').filter({ hasText: /Migration request unconfirmed/ }).waitFor()
    await dialog.getByText('VM ID · vm0', { exact: true }).waitFor()
    await dialog.getByText('Requested destination · h1', { exact: true }).waitFor()
    assert.equal(await link.getAttribute('href'), '/vms/vm0?tab=migration')
    assert.equal(await approval.count(), 0)
    assert.equal(await start.count(), 0)
    assert.deepEqual(await dialog.getByRole('button').allTextContents(), ['Close'])
    await checkWidth(page)
    await key('Tab')
    await focused(button('Close'))
    await key('Shift+Tab')
    await focused(link)
    await key('Enter')
    await page.waitForURL(origin + '/vms/vm0?tab=migration')
    await dialog.waitFor({ state: 'hidden' })
    await focused(page.locator('#migration-diagnosis'))
    await page.getByText('No cold migration found for this VM.').waitFor()
    assert.equal(await button('Cold migrate').count(), 0)
    assert.equal(await button('Power On').count(), 0)
    assert.deepEqual(diagnoses, Array(3).fill(['admin', 'vms/vm0/migration/status', 'GET']))
    assert.deepEqual(posts, [{ target_host_id: 'h1' }, { target_host_id: 'h1' }])
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    await checkWidth(page)
    console.log(width, 'cold migration refusal, lost response locked, keyboard to same-VM diagnosis without another write')
    return
  }
  if (process.argv.includes('--san-stop') || process.argv.includes('--san-recheck')) {
    await sanStopChecks(page, visit, button, overrides)
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    return
  }
  if (process.argv.includes('--san-write')) {
    await sanWriteChecks(page, visit, button, overrides)
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    return
  }
  if (process.argv.includes('--san-delete')) {
    await sanDeleteChecks(page, visit, button, overrides)
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    return
  }
  if (process.argv.includes('--san-paths')) {
    await sanPathChecks(page, visit, button, overrides)
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    return
  }
  if (process.argv.includes('--picker-retry')) {
    await pickerRetryChecks(page, visit, button, overrides, cluster)
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    return
  }
  if (process.argv.includes('--vm-edit')) {
    overrides.set('vms/vm0', [{ vm: { ...vms[0], host_id: 'h0', cluster_id: 'c1' },
      config: { name: vms[0].name, bios_type: 'uefi', boot_order: 'cdfirst', guest_os: 'debian',
        cpu_cores: 2, ram_mb: 2048, disk_images: [], iso_image: '/vmm/san/archive/install.iso' } }])
    await visit('/vms/vm0/settings')
    const main = page.locator('main')
    await main.getByRole('heading', { name: 'VM Settings' }).waitFor()
    const detail = text => main.locator('summary').filter({ hasText: text })
    assert.equal(await main.locator('details[open]').count(), 0)
    assert.match(await detail('Boot options').innerText(), /install.iso/)
    assert.ok(await main.evaluate(el => el.scrollWidth <= el.clientWidth))
    if (process.env.PORTAL_CAPTURE) await page.screenshot({ path: process.env.PORTAL_CAPTURE + '/settings-' + mode + '-' + width + '.png' })
    await detail('Firmware').press('Enter')
    assert.equal(await main.getByLabel('BIOS Type').inputValue(), 'uefi')
    await main.getByLabel('BIOS Type').selectOption('seabios')
    await button('Hardware').press('Enter')
    await detail('Display and peripherals').press('Space')
    await main.getByLabel('Video RAM (MB)').fill('7')
    await button('General').press('Enter')
    assert.match(await detail('Firmware').innerText(), /SeaBIOS/)
    await button('Save Configuration').press('Enter')
    await main.getByRole('alert').filter({ hasText: 'video memory' }).waitFor()
    await main.getByLabel('Video RAM (MB)').waitFor()
    assert.equal(await main.getByLabel('Video RAM (MB)').inputValue(), '7')
    await button('Network').press('Enter')
    await detail('MAC address').press('Enter')
    await main.getByLabel('MAC mode').waitFor()
    await main.getByRole('button', { name: 'Storage', exact: true }).press('Enter')
    await detail('Disk cache').press('Enter')
    await main.getByLabel('Cache Mode').waitFor()
    assert.ok(await main.evaluate(el => el.scrollWidth <= el.clientWidth))
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    console.log(mode, width, 'VM settings, draft, hidden validation and keyboard details')
    return
  }
  if (process.argv.includes('--drs-settings')) {
    if (!cluster) return
    const de = width === 320
    await page.addInitScript(lang => Object.defineProperty(navigator, 'language', { value: lang }), de ? 'de-DE' : 'en-US')
    const t = (a,b) => de ? a : b
    const key = 'vms/vm0/drs'
    const rule = { mode: 'manual', cpu_threshold_pct: 80, ram_threshold_pct: 85, cooldown_secs: 900, allowed_host_ids: [] }
    const report = { last_reason: 'CPU load', last_blocker: null, last_evaluated_at: '2026-12-27T05:30:00Z' }
    const group = { ...datasets.clusters[0], drs_enabled: false }
    overrides.set('clusters', [[group]])
    overrides.set(key, [{ ...rule, ...report }])
    const calls = []
    await page.route(/\/api\/(vms\/vm0\/drs|clusters\/c1)$/, route => {
      const req = route.request()
      if (req.method() === 'GET') return route.fallback()
      calls.push([req.method(), new URL(req.url()).pathname, req.postDataJSON()])
      if (req.url().endsWith('/clusters/c1')) {
        group.drs_enabled = true
        return route.fulfill({ json: { ok: true } })
      }
      return route.fulfill({ json: { ...req.postDataJSON(), ...report } })
    })
    const main = page.locator('main')
    const open = main.locator('summary').filter({ hasText: '(DRS)' })
    const saved = main.getByText(t('Einstellungen gespeichert.', 'Settings saved.'))
    await visit('/vms/vm0')
    await open.press('Enter')
    const mode = main.getByLabel(t('Modus für diese VM', 'Mode for this VM'))
    await mode.selectOption('automatic')
    await main.getByText(/CoreSAN.*(Migration|migration)/).waitFor()
    await main.locator('summary').filter({ hasText: t('Regeln und Zielhosts', 'Rules and destinations') }).press('Space')
    const save = button(t('Regel speichern', 'Save rule'))
    const cpu = main.getByLabel('CPU (%)')
    await cpu.fill('101')
    assert(await save.isDisabled())
    await cpu.fill('70')
    await main.getByRole('checkbox', { name: 'berlin-02' }).press('Space')
    await save.press('Enter')
    await saved.waitFor()
    assert.deepEqual(calls, [['PUT', '/api/' + key, { ...rule, mode: 'automatic', cpu_threshold_pct: 70, allowed_host_ids: ['h1'] }]])
    await checkWidth(page)
    await main.getByRole('link', { name: /Cluster öffnen|Open cluster/ }).press('Enter')
    await page.waitForURL('**/cluster/detail/c1')
    await main.getByRole('heading', { name: group.name, exact: true }).waitFor()
    await open.press('Enter')
    await button(t('DRS einschalten', 'Turn on DRS')).press('Enter')
    await saved.waitFor()
    assert.equal(calls.length, 2)
    assert.deepEqual(calls[1], ['PUT', '/api/clusters/c1', { drs_enabled: true }])
    await checkWidth(page)
    overrides.set(key, [{}, 403])
    await visit('/vms/vm0')
    await open.press('Enter')
    await main.getByRole('alert').filter({ hasText: /Berechtigung|cannot access/ }).waitFor()
    assert.equal(await save.count(), 0)
    role = 'viewer'
    await visit('/vms/vm0')
    await main.locator('h1').waitFor()
    assert.equal(await open.count(), 0)
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    console.log(width, 'DRS VM and cluster controls, validation and access')
    return
  }
  if (process.argv.includes('--navigation')) {
    await visit('/vms/create')
    await page.getByLabel('Machine Name').waitFor()
    await navigationChecks(page, button)
    assert.deepEqual(errors, [])
    console.log(mode, width, 'navigation on VM creation')
    return
  }
  if (process.argv.includes('--vgpu-guide-edge') || process.argv.includes('--vgpu-retry')) {
    await vgpuGuideEdgeChecks(page, visit, button, overrides, gpuPath, gpuKey)
    assert.equal(gpuRequests.filter(([, method]) => method !== 'GET').length, width === 390 ? 3 : 0)
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    return
  }
  if (process.argv.includes('--vgpu-guide')) {
    await vgpuGuideChecks(page, visit, button, overrides, gpuPath, gpuKey)
    assert.deepEqual(gpuRequests.filter(([, method]) => method !== 'GET'), [[gpuKey + '/check', 'POST']])
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(mode, width, 'vGPU guide, two overbooked limits, guided and direct focus, one POST, same-model switch and refresh warning')
    return
  }
  if (process.argv.includes('--calm-ui')) {
    await page.addInitScript(theme => { if (!localStorage.getItem('vmm_ui')) localStorage.setItem('vmm_ui', JSON.stringify({ theme })) }, width === 390 ? 'dark' : 'light')
    await visit('/')
    const main = page.locator('main')
    await main.getByText(cluster ? 'berlin-01' : 'billing-db', { exact: true }).first().waitFor()
    await main.locator('.overview-stats').waitFor()
    assert.ok(await main.evaluate(el => el.scrollWidth <= el.clientWidth))
    const capture = async suffix => {
      if (process.env.PORTAL_CAPTURE) await page.screenshot({ path: process.env.PORTAL_CAPTURE + '/' + mode + '-' + width + suffix + '.png' })
    }
    await capture('')
    const expert = main.locator('summary').filter({ hasText: cluster ? 'CPU profile guidance' : 'System Journal' })
    await expert.press('Enter')
    assert.ok(await expert.evaluate(el => el.parentElement.open))
    await expert.press('Space')
    if (width < 1024) await button('Open navigation').press('Enter')
    await button('Manage').press('Enter')
    const settings = page.locator('aside').getByRole('button', { name: 'Settings', exact: true })
    await settings.press('Enter')
    await page.keyboard.press('Tab')
    assert.ok(await page.locator('aside a:focus').count())
    const checkMode = async active => {
      for (const name of ['Manage', 'Inventory']) {
        const tab = button(name)
        assert.equal(await tab.getAttribute('aria-pressed'), String(name === active))
        const background = await tab.evaluate(el => getComputedStyle(el).backgroundColor)
        assert.equal(background, name === active ? (width === 390 ? 'rgb(35, 35, 38)' : 'rgb(255, 255, 255)') : 'rgba(0, 0, 0, 0)')
      }
    }
    await checkMode('Manage')
    await capture('-menu')
    await button('Inventory').press('Enter')
    await checkMode('Inventory')
    if (cluster) {
      const nav = page.getByRole('navigation', { name: 'Workspace' })
      assert.equal(await nav.locator('a[href="/cluster/datastores"]').count(), 0)
      const storage = nav.getByRole('button', { name: 'Storage', exact: true })
      await storage.press('Enter')
      await page.keyboard.press('Tab')
      assert.equal(await page.locator(':focus').getAttribute('href'), '/storage/overview')
      await page.keyboard.press('Tab')
      assert.equal(await page.locator(':focus').getAttribute('href'), '/cluster/datastores')
      await page.keyboard.press('Tab')
      assert.equal(await page.locator(':focus').getAttribute('href'), '/storage/coresan')
      await storage.press('Space')
      const tree = page.locator('aside button[title="Berlin"]')
      assert.equal(await tree.getAttribute('aria-expanded'), 'false')
      await capture('-compact')
      await expandClusterInventory(page)
      await page.locator('aside a[href="/vms/vm0"]').waitFor()
      await visit('/')
      if (width < 1024) await button('Open navigation').press('Enter')
      await page.locator('aside a[href="/vms/vm0"]').waitFor()
      await tree.press('Space')
      assert.equal(await tree.getAttribute('aria-expanded'), 'false')
    }
    if (width < 1024) {
      await page.keyboard.press('Escape')
      await button('Close navigation').waitFor({ state: 'hidden' })
      await page.waitForFunction(() => document.activeElement === document.querySelector('header button[aria-label="Open navigation"]'))
    }
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    console.log(mode, width, 'overview, expert details and keyboard navigation')
    return
  }
  if (process.argv.includes('--operations-overview')) {
    if (!cluster) return
    const de = width === 320
    await page.addInitScript(lang => Object.defineProperty(navigator, 'language', { value: lang }), de ? 'de-DE' : 'en-US')
    const t = (a,b) => de ? a : b
    await page.clock.install()
    let reads = 0
    const history = []
    page.on('request', req => {
      if (req.url() === origin + '/api/operations') reads++
      if (req.url().includes('/api/operations/history')) history.push([req.method(), req.url()])
    })
    const now = 1798331460
    const row = { id: 1, scope: 'host', target_id: 'berlin-01', metric: 'ram_used_pct', unit: '%',
      samples: 20, missing: 2, status: 'forecast', value: 87, last_ts: now - 7, age_s: 7,
      baseline: { lower: 60, median: 74, upper: 90, mad: 4 },
      forecast: { limit: 100, slope_per_hour: 13, lead_s: 3600, earliest_s: 2700, latest_s: null, method: 'trend' },
      alarm: { id: 9, triggered: true, acknowledged: false, reason: 'Memory pressure' } }
    const emptyRow = { ...row, id: 2, scope: 'corenet', metric: 'link_used_pct', value: null, samples: 0,
      status: 'missing', forecast: null, baseline: null, alarm: null, last_ts: null, age_s: null }
    overrides.set('operations', [{ now, min_samples: 12, stale_after_s: 30,
      series: [row, emptyRow,
        { ...row, id: 4, metric: 'cpu_usage_pct', value: 0, status: 'normal', missing: 0, forecast: null, baseline: null, alarm: null },
        { ...emptyRow, id: 5, scope: 'host', metric: 'cpu_usage_pct', target_id: 'berlin-02' },
        { ...row, id: 3, target_id: 'berlin-02', age_s: 90, last_ts: now - 90, status: 'stale', alarm: null, forecast: null }],
      sources: [{ scope: 'host', available: true, reason: null }, { scope: 'corenet', available: false, reason: 'no measured link samples' }] }])
    overrides.set('operations/history', [{ id: 1, bucket_s: 300, points: [
      { ts: now - 1260, min: 67, max: 72, avg: 69, count: 3 },
      { ts: now - 960, min: 70, max: 84, avg: 76, count: 3 },
      { ts: now - 360, min: 78, max: 87, avg: 80.125, count: 8 },
    ] }])
    role = 'viewer'
    await visit('/operations/overview')
    const main = page.locator('main')
    const sources = main.locator('summary').filter({ hasText: t('Datenquellen', 'Data sources') })
    const linkReason = main.getByText(t('CoreNET · Noch keine Messwerte für die Verbindung', 'CoreNET · No link measurements yet'), { exact: true })
    await sources.waitFor()
    assert.equal(await linkReason.isVisible(), false)
    await sources.press('Space')
    await linkReason.waitFor()
    await sources.press('Enter')
    const cpu = t('CPU-Auslastung', 'CPU usage')
    for (const [id, host, value] of [[4, 'berlin-01', '0 %'], [5, 'berlin-02', '—']]) {
      const summary = main.locator('#series-' + id + ' > summary')
      for (const part of [cpu, host, value]) await summary.getByText(part, {exact:true}).waitFor()
    }
    await main.locator('#series-5 > summary').getByText(/Messwert fehlt|Missing value/).waitFor()
    await main.locator('#series-2 > summary').getByText(/Messwert fehlt|Missing value/).waitFor()
    await main.locator('#series-3 > summary').getByText(/Veraltet|Stale/).waitFor()
    await main.getByRole('button', { name: /Alarm.*berlin-01/ }).press('Enter')
    await main.locator('#series-1 > summary:focus').waitFor()
    await main.locator('#series-1').getByText(/Geringe Aussagekraft|Low confidence/).waitFor()
    await main.getByText(/Obergrenze offen|No upper bound/).waitFor()
    assert.deepEqual(history, [])
    await button(t('Zeitverlauf', 'History')).press('Space')
    const slider = main.getByRole('slider', { name: t('Messintervall', 'Sample interval') })
    await slider.waitFor()
    assert.match(await slider.getAttribute('aria-valuetext'), /80[,.]125 %.*78 %.*87 %/)
    const chart = main.locator('svg[role="img"]')
    assert.equal(await chart.locator('circle').count(), 3)
    assert.equal(await chart.locator('line').evaluateAll(lines => lines.filter(line => line.getAttribute('x1') !== line.getAttribute('x2')).length), 1)
    await slider.press('ArrowLeft')
    assert.match(await slider.getAttribute('aria-valuetext'), /76 %.*70 %.*84 %/)
    const text = main.locator('summary').filter({ hasText: /Alle Messwerte als Text|All values as text/ })
    await text.press('Enter')
    await main.locator('ol').getByText(/Zeitlücke|Time gap/).waitFor()
    const middle = main.locator('ol li').nth(1)
    await middle.getByText(/76 %/).waitFor()
    await middle.getByText('Max 84 %').waitFor()
    await text.press('Space')
    assert.deepEqual(history, [['GET', origin + '/api/operations/history?id=1&bucket_s=300&limit=144']])
    await checkWidth(page)
    if (process.env.PORTAL_CAPTURE) await page.screenshot({ path: process.env.PORTAL_CAPTURE + '/operations-' + width + '.png' })
    const metadata = main.locator('#series-1 > details > summary')
    await metadata.press('Enter')
    await main.locator('#series-1').getByText(t('Üblicher Bereich', 'Typical range')).waitFor()
    const toggle = main.getByRole('checkbox', { name: t('Alle 15 Sekunden', 'Every 15 seconds') })
    const refresh = button(t('Aktualisieren', 'Refresh'))
    assert.equal(await toggle.isChecked(), false)
    const snapshot = overrides.get('operations')[0]
    let release
    overrides.set('operations', new Promise(resolve => { release = resolve }))
    await toggle.press('Space')
    const plot = main.getByRole('region', { name: t('Zeitverlauf', 'History') })
    await plot.focus()
    const position = await plot.evaluate(el => el.getBoundingClientRect().top)
    const request = page.waitForRequest(req => req.url() === origin + '/api/operations')
    await page.clock.fastForward(15100)
    await request
    await refresh.evaluate(el => el.click())
    assert.equal(await refresh.getAttribute('aria-disabled'), 'true')
    release([{}, 503])
    await main.getByRole('alert').filter({ hasText: /Stand veraltet|snapshot is stale/ }).waitFor()
    await main.locator('#series-1').getByText(/Keine aktuelle Prognose|No current forecast/).waitFor()
    assert.equal(await main.getByText(/Obergrenze offen|No upper bound/).count(), 0)
    await plot.and(page.locator(':focus')).waitFor()
    assert.ok(Math.abs((await plot.evaluate(el => el.getBoundingClientRect().top)) - position) < 2)
    assert.equal(reads, 2)
    overrides.set('operations', [{ ...snapshot, now: now + 30, series: [{ ...row, value: 88 }, ...snapshot.series.slice(1)] }])
    await page.clock.fastForward(15100)
    await main.locator('#series-1 > summary').getByText(/88 %/).waitFor()
    await plot.and(page.locator(':focus')).waitFor()
    assert.equal(history.length, 1)
    assert.equal(await slider.inputValue(), '1')
    await toggle.press('Space')
    await page.clock.fastForward(31000)
    assert.equal(reads, 3)
    overrides.set('operations', [{}, 403])
    await refresh.press('Enter')
    await main.getByRole('alert').waitFor()
    assert.equal(await main.locator('#series-1').count(), 0)

    // Captured router responses from the controlled qa-0715 run.
    overrides.set('operations', [require('./fixtures/qa-0715-contract-overview.json')])
    overrides.set('operations/history', [require('./fixtures/qa-0715-contract-history.json')])
    await refresh.press('Enter')
    const alarm = main.getByRole('button', { name: /Alarm.*lab-01/ })
    await alarm.waitFor()
    assert.ok(await alarm.evaluate(el => el.getBoundingClientRect().top < document.querySelector('main details summary').getBoundingClientRect().top))
    assert.equal(await main.locator('.text-vmm-warning:visible').count(), 0)
    assert.equal(await linkReason.isVisible(), false)
    await sources.press('Enter')
    await linkReason.waitFor()
    const sourceList = sources.locator('..')
    assert.equal(await sourceList.locator('li').count(), 6)
    assert.equal(await sourceList.getByText(t('Keine aktuellen Messwerte', 'No recent measurements')).count(), 3)
    await sourceList.getByText(t('vGPU · Nur für Administratoren sichtbar', 'vGPU · Visible to administrators only'), { exact: true }).waitFor()
    assert.equal(await sourceList.locator('[role="alert"], .text-vmm-warning').count(), 0)
    await checkWidth(page)
    await sources.press('Space')
    await alarm.press('Enter')
    await main.locator('#series-1 > summary:focus').waitFor()
    const reading = main.locator('#series-1')
    const explanation = reading.getByText(t('Arbeitsspeicher könnte den Grenzwert erreichen', 'Memory may reach its limit'))
    await explanation.waitFor()
    assert.ok(await explanation.evaluate(el => {
      const box = el.getBoundingClientRect()
      return document.elementFromPoint(box.left + 2, box.bottom - 2) === el
    }))
    assert.equal((await reading.innerText()).split(t('14,17 min', '14.17 min')).length, 2)
    assert.doesNotMatch(await main.textContent(), /ram_used_pct|no fresh measurements|admin required|no measured link samples/)
    assert.equal(history.length, 1)
    await checkWidth(page)
    if (process.env.PORTAL_CAPTURE) await page.screenshot({ path: process.env.PORTAL_CAPTURE + '/contract-' + width + '.png' })
    await button(t('Zeitverlauf', 'History')).press('Space')
    await slider.waitFor()
    assert.match(await slider.getAttribute('aria-valuetext'), /77[,.]375 %.*76 %.*78[,.]75 %.*12 /)
    await slider.press('ArrowLeft')
    assert.match(await slider.getAttribute('aria-valuetext'), /72[,.]875 %.*70 %.*75[,.]75 %.*24 /)
    assert.deepEqual(history, [history[0], history[0]])
    await checkWidth(page)

    const contract = require('./fixtures/qa-0715-contract-overview.json')
    const original = contract.series[0]
    async function transition(status, value, current_condition, expected, triggered = true, changes = {}) {
      const updated = { ...original, ...changes, status, value, forecast: null,
        alarm: { ...original.alarm, acknowledged: true, triggered, current_condition } }
      overrides.set('operations', [{ ...contract, series: [updated] }])
      await refresh.press('Enter')
      await reading.locator(':scope > summary').getByText(expected).waitFor()
      await reading.locator(':scope > summary strong').getByText(value + ' %', {exact:true}).waitFor()
      assert.doesNotMatch(await reading.innerText(), /ram_used_pct|könnte|may reach|14[,.]17 min/)
      assert.equal(await reading.evaluate(el => el.open), true)
    }
    await transition('anomaly', 95, 'anomaly', /Abweichung|Anomaly/)
    const full = t('Voll ausgelastet', 'At full capacity')
    await transition('anomaly', 100, 'saturation', full)
    await alarm.press('Enter')
    await reading.locator('summary:focus').waitFor()
    await reading.getByText(t('Arbeitsspeicher ist voll ausgelastet.', 'Memory is at full capacity.')).waitFor()
    await reading.getByText(t('Alarm quittiert', 'Alarm acknowledged'), {exact:true}).waitFor()
    await checkWidth(page)
    overrides.set('operations', [{}, 503])
    await refresh.press('Space')
    await main.getByRole('alert').waitFor()
    assert.doesNotMatch(await main.innerText(), /voll ausgelastet|full capacity|recovering|erholt sich/i)
    await transition('warming', 55, 'warming', /Zu wenige Messwerte|Warming up/)
    await transition('normal', 55, 'recovering', t('Erholt sich', 'Recovering'))
    await alarm.press('Space')
    await reading.locator('summary:focus').waitFor()
    const relief = reading.getByText(t(
      'Die RAM-Auslastung ist unter den üblichen Bereich gesunken. Der Alarm bleibt offen, bis weitere Messungen die Entlastung bestätigen.',
      'Memory usage has fallen below the usual range. The alarm stays open until more readings confirm the drop.'), { exact: true })
    await relief.waitFor()
    assert.doesNotMatch(await reading.innerText(), /wieder normal|Normalbereich|back to normal|within the normal range/i)
    await page.keyboard.press('Tab')
    await metadata.and(page.locator(':focus')).waitFor()
    await page.keyboard.press('Space')
    await reading.getByText(t('59,24 % – 89,26 %', '59.24 % – 89.26 %'), { exact: true }).waitFor()
    await metadata.press('Space')
    await checkWidth(page)
    if (process.env.PORTAL_CAPTURE) await page.screenshot({path: process.env.PORTAL_CAPTURE + '/recovery-' + width + '.png'})
    await transition('normal', 54, undefined, t('Alarm noch offen', 'Alarm still open'))
    await relief.waitFor()
    await transition('normal', 53, 'recovering', t('Veraltet', 'Stale'), true, { age_s: 90 })
    assert.equal(await relief.count(), 0)
    const normal = reading.getByText(t('Der Wert ist wieder normal.', 'The reading is back to normal.'))
    await transition('normal', 52, 'recovering', t('Erholt sich', 'Recovering'), true, { metric: 'cpu_usage_pct' })
    await normal.waitFor()
    await transition('normal', 51, 'recovering', t('Erholt sich', 'Recovering'), true, { baseline: null })
    await normal.waitFor()
    await transition('normal', 50, 'recovering', t('Erholt sich', 'Recovering'), true, { baseline: { ...original.baseline, lower: 50 } })
    await normal.waitFor()
    await transition('normal', 55, null, t('Unauffällig', 'Normal'), false)
    assert.equal(await relief.count(), 0)
    assert.equal(await alarm.count(), 0)
    await transition('anomaly', 100, undefined, full)
    await transition('normal', 60, undefined, t('Alarm noch offen', 'Alarm still open'))
    assert.equal(history.length, 2)

    const period = main.getByRole('combobox', { name: t('Zeitraum', 'Period') })
    const hour = Math.floor(contract.now / 3600) * 3600
    const hourly = offsets => [{ id: 1, bucket_s: 3600, points: offsets.map(offset => ({
      ts: hour - offset * 3600, min: 45, max: 65, avg: 55, count: 8,
    })) }]
    let late
    overrides.set('operations/history', new Promise(resolve => { late = resolve }))
    const pending = page.waitForRequest(req => req.url().endsWith('history?id=1&bucket_s=3600&limit=24'))
    await period.press('ArrowDown')
    await pending
    await main.getByRole('status').filter({ hasText: /Loading|Lädt/ }).waitFor()
    assert.equal(await slider.count(), 0)
    overrides.set('operations/history', hourly([168, 167, 1, 0]))
    await period.press('ArrowDown')
    await slider.waitFor()
    late(hourly([1, 0]))
    assert.equal(await period.evaluate(el => document.activeElement === el), true)
    assert.equal(await slider.getAttribute('max'), '2')
    assert.equal(await chart.locator('circle').count(), 3)
    await slider.press('ArrowLeft')
    await plot.locator('span').filter({ hasText: /Zeitlücke|Time gap/ }).waitFor()
    assert.ok((await slider.getAttribute('aria-valuetext')).startsWith(t('Zeitlücke, ', 'Time gap, ')))
    await checkWidth(page)
    overrides.set('operations/history', hourly([24, 1, 0]))
    await period.press('ArrowUp')
    await plot.getByText(t('Stunden mit Messwerten (2)', 'Hours with readings (2)')).waitFor()
    assert.equal(await slider.getAttribute('max'), '1')
    for (const [prefix, ts] of [[t('Erstes Intervall', 'First interval'), hour - 3600], [t('Letztes Intervall', 'Last interval'), hour]]) {
      const stamp = await page.evaluate(ts => new Date(ts * 1000).toLocaleString(navigator.language), ts)
      await plot.locator('p').filter({hasText:prefix}).getByText(stamp, {exact:true}).waitFor()
    }
    assert.deepEqual(history.slice(2), [24,168,24].map(limit => ['GET', origin + '/api/operations/history?id=1&bucket_s=3600&limit=' + limit]))
    await checkWidth(page)
    if (process.env.PORTAL_CAPTURE) await page.screenshot({path: process.env.PORTAL_CAPTURE + '/hours-' + width + '.png'})

    const longName = 'lab-' + 'longname'.repeat(12) + '-01'
    const longSeries = { ...original, target_id: longName }
    overrides.set('operations', [{...contract, series: [longSeries]}])
    await refresh.press('Enter')
    const jump = main.getByRole('button', {name: new RegExp('Alarm.*' + longName)})
    await jump.press('Enter')
    const heading = main.locator('#series-1 > summary:focus')
    await heading.waitFor()
    assert.ok((await heading.ariaSnapshot()).includes(longName))
    assert.ok((await heading.ariaSnapshot()).includes(t('78,75 %', '78.75 %')))
    await page.keyboard.press('Tab')
    await metadata.and(page.locator(':focus')).waitFor()
    await page.keyboard.press('Space')
    await reading.getByText(t('Üblicher Bereich', 'Typical range')).waitFor()
    await checkWidth(page)
    await toggle.press('Space')
    await period.focus()
    overrides.set('operations', [{}, 503])
    await page.clock.fastForward(15100)
    await main.getByRole('alert').waitFor()
    await period.and(page.locator(':focus')).waitFor()
    await reading.getByText(t('Keine aktuelle Prognose', 'No current forecast')).waitFor()
    overrides.set('operations', [{...contract, series: [longSeries]}])
    await page.clock.fastForward(15100)
    await explanation.waitFor()
    await period.and(page.locator(':focus')).waitFor()
    assert.equal(await period.inputValue(), '24')
    await reading.getByText(t('Üblicher Bereich', 'Typical range')).waitFor()
    assert.doesNotMatch(await reading.innerText(), /·|[.] +[.]/)
    await checkWidth(page)
    await toggle.press('Space')
    await jump.press('Enter')
    if (process.env.PORTAL_CAPTURE) await page.screenshot({path: process.env.PORTAL_CAPTURE + '/long-' + width + '.png'})

    const fleet = Array.from({length: 500}, (_, i) => ({
      ...contract.series[1], metric: 'uptime_s', unit: 's', baseline: null, scope: 'vm', id: 1000 + i, target_id: 'guest-' + (1000 + i),
    }))
    overrides.set('operations', [{ ...contract, series: [...fleet, ...contract.series], sources: [] }])
    await refresh.press('Enter')
    await main.locator('#series-1499').waitFor()
    await alarm.waitFor()
    const rows = main.locator('details[id^="series-"]')
    assert.equal(await rows.count(), 502)
    const search = main.getByRole('searchbox', {name: t('Messreihen durchsuchen', 'Search metrics')})
    const beforeSearch = reads
    await search.focus()
    await search.pressSequentially('VM guest-149 ' + t('Laufzeit', 'Uptime'))
    await main.getByText(/10 \/ 502$/).waitFor()
    assert.equal(await rows.count(), 10)
    await main.getByText(t('Alarme außerhalb des Filters · 1', 'Alarms outside the filter · 1')).waitFor()
    await search.press('Tab')
    await button(t('Filter löschen', 'Clear filter')).and(page.locator(':focus')).waitFor()
    await page.keyboard.press('Tab')
    const hiddenLink = main.getByRole('link', {name: /Alarme außerhalb|Alarms outside/})
    await hiddenLink.and(page.locator(':focus')).waitFor()
    await page.keyboard.press('Tab')
    await main.locator('#series-1490 > summary:focus').waitFor()
    await page.keyboard.press('Enter')
    const selected = main.locator('#series-1490 > summary:focus')
    await selected.waitFor()
    assert.equal(reads, beforeSearch)
    await checkWidth(page)
    if (process.env.PORTAL_CAPTURE) await page.screenshot({path: process.env.PORTAL_CAPTURE + '/search-' + width + '.png'})
    overrides.set('operations', [{ ...contract, series: [...fleet.slice(0,490), ...fleet.slice(491), { ...fleet[490], value: 89 }] , sources: [] }])
    await toggle.press('Space')
    await main.locator('#series-1490 > summary').focus()
    await page.clock.fastForward(15100)
    await selected.getByText(/89 s/).waitFor()
    assert.equal(await main.locator('#series-1490[open]').count(), 1)
    await toggle.press('Space')
    await search.fill('guest-1498 uptime_s')
    await main.locator('#series-1498').waitFor()
    assert.equal(await rows.count(), 1)
    await search.pressSequentially(' xyz')
    await main.getByText(t('Keine passenden Messreihen.', 'No matching metrics.')).waitFor()
    assert.equal(await rows.count(), 0)
    await checkWidth(page)
    await search.press('Tab')
    await page.keyboard.press('Enter')
    await search.and(page.locator(':focus')).waitFor()
    assert.equal(await rows.count(), 500)
    assert.equal(reads, beforeSearch + 1)
    assert.equal(history.length, 5)
    for (const empty of [false, true]) {
      const term = empty ? 'missing-vm' : 'guest-1490'
      const dataset = { ...contract, series: [...fleet, ...contract.series] }
      overrides.set('operations', [dataset])
      await refresh.press('Enter')
      await alarm.waitFor()
      await search.fill(term)
      await hiddenLink.focus()
      const top = await hiddenLink.evaluate(el => el.getBoundingClientRect().top)
      await toggle.press('Space')
      await hiddenLink.focus()
      const next = page.waitForResponse(r => r.url() === origin + '/api/operations')
      await page.clock.fastForward(15100)
      await next
      await main.locator('button[aria-disabled=false]').filter({hasText: t('Aktualisieren','Refresh')}).waitFor()
      await hiddenLink.and(page.locator(':focus')).waitFor()
      assert.ok(Math.abs((await hiddenLink.evaluate(el => el.getBoundingClientRect().top)) - top) < 2)
      overrides.set('alarms', [empty ? [] : [{id:1, triggered:true, acknowledged:false, name:'Memory', target_type:'host', target_id:'lab-01', severity:'warning', condition_type:'limit'}]])
      const listing = page.waitForResponse(r => r.url() === origin + '/api/alarms')
      await page.keyboard.press('Enter')
      await listing
      await page.waitForURL(origin + '/operations/alarms')
      await main.locator('h1:focus').waitFor()
      await main.getByText(empty ? 'No active alarms' : 'Memory', {exact:true}).waitFor()
      await checkWidth(page)
      await page.keyboard.press('Tab')
      await main.getByRole('link', {name: t('Zurück zu den gefilterten Messreihen', 'Back to filtered metrics')}).and(page.locator(':focus')).waitFor()
      if (empty) overrides.set('operations', [{ ...dataset, series: [] }])
      await page.keyboard.press('Enter')
      await search.and(page.locator(':focus')).waitFor()
      assert.equal(await search.inputValue(), term)
      assert.equal(await rows.count(), empty ? 0 : 1)
      await checkWidth(page)
      await search.press('Tab')
      await page.keyboard.press('Enter')
    }
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'operations, partial sources, forecast uncertainty, history and refresh')
    return
  }
  if (process.argv.includes('--gpu-unmeasured')) {
    const gpu = { model: 'Same GPU', vendor: '10de', device: '2b85', driver: 'nvidia', profiles: [],
      group_members: [], exclusive_blockers: [], iommu_group: null }
    const measured = '0000:01:00.0'
    const missing = '0000:02:00.0'
    overrides.set(gpuKey, [{ devices: [
      { ...gpu, bdf: measured, vram_bytes: 16 * GiB }, { ...gpu, bdf: missing, vram_bytes: null },
    ] }])
    await visit(gpuPath)
    await button('GPU diagnostics').press('Enter')
  await buttonDetails(page)
    const select = page.getByRole('combobox', { name: 'GPU for budget planning' })
    const plan = page.getByRole('form', { name: 'CoreVM vGPU budget' })
    const time = plan.getByLabel('Time limit 1 (%)', { exact: true })
    await plan.getByLabel('VM ID 1').fill('vm0')
    await time.fill('27')
    await plan.getByLabel('Video memory 1').fill('3')
    await plan.getByText(/13 GiB of reported VRAM left/).waitFor()
    await plan.getByText(/73% of scheduled time left in this plan/).waitFor()
    await select.press('ArrowDown')
    await plan.getByText('Plan balance · ' + missing).waitFor()
    await plan.getByText(/VRAM capacity unknown/).waitFor()
    assert.equal(await plan.getByText(/of reported VRAM left|Memory limit exceeded/).count(), 0)
    await time.fill('46')
    await plan.getByText(/54% of scheduled time left in this plan/).waitFor()
    assert.equal(await plan.getByText(/73% of scheduled time/).count(), 0)
    await plan.getByText(/cannot establish free capacity/).waitFor()
    await checkWidth(page)
    await select.press('ArrowUp')
    await plan.getByText('Plan balance · ' + measured).waitFor()
    await plan.getByText(/13 GiB of reported VRAM left/).waitFor()
    await plan.getByText(/54% of scheduled time left in this plan/).waitFor()
    assert.equal(await plan.getByText(/VRAM capacity unknown|73% of scheduled time/).count(), 0)
    assert(gpuRequests.every(([, method]) => method === 'GET'))
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(mode, width, 'same GPU model, missing VRAM, current draft only, no hardware action')
    return
  }
  if (process.argv.includes('--host-cpu')) {
    if (!cluster) return
    const main = page.locator('main')
    const idle = { ...hosts[1], cpu_usage_valid: true, cpu_usage_pct: 0 }
    const first = { ...hosts[0], cpu_usage_pct: 89 }
    const sample = (host, pct) => ({ ...host, cpu_usage_valid: true, cpu_usage_pct: pct })
    overrides.set('hosts', [[first, idle]])
    await visit('/')
    await main.getByText(/CPU Unavailable/).waitFor()
    await main.getByText(/CPU 0%/).waitFor()
    await visit('/cluster/hosts')
    await main.getByText('16 cores · Unavailable').waitFor()
    await main.getByText('16 cores · 0%').waitFor()
    await checkWidth(page)
    for (const host of [first, { ...first, cpu_usage_valid: false }, sample(first, null), sample(first, 101)]) {
      overrides.set('hosts', [[host, idle]])
      await visit('/cluster/detail/c1')
      await main.getByText('Unavailable', { exact: true }).waitFor()
      await main.getByText(/CPU Unavailable/).waitFor()
      assert.equal(await main.getByText(/% Avg/).count(), 0)
    }
    await visit('/cluster/hosts/h0')
    await main.getByText('CPU Usage', { exact: true }).locator('..').getByText('Unavailable').waitFor()
    await visit('/cluster/hosts/h1')
    await main.getByText('0.0%', { exact: true }).waitFor()
    overrides.set('hosts', [[sample(first, 80), idle]])
    await visit('/cluster/detail/c1')
    await main.getByText('40% Avg').waitFor()
    await checkWidth(page)
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'CPU invalid, absent, measured idle and complete cluster average')
    return
  }
  if (process.argv.includes('--gpu-switch') || process.argv.includes('--vgpu-first-error')) {
    await gpuSwitchChecks(page, visit, button, overrides, gpuPath, gpuKey)
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    return
  }
  if (process.argv.includes('--gpu-loss') || process.argv.includes('--native-start')) {
    if (process.argv.includes('--gpu-loss')) await gpuLossChecks(page, visit, button, overrides, gpuPath, gpuKey, cluster)
    else await nativeStartChecks(page, visit, button, overrides, storagePosts, cluster)
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    assert.deepEqual(storagePosts, [])
    return
  }
  if (process.argv.includes('--vm-confirm')) {
    const name = 'billing-db'
    const prefix = '12345678-9abc-4def-8123-00000000000'
    const twins = [1, 2].map(n => ({ ...vms[0], id: prefix + n, name, resource_group_id: n }))
    overrides.set('vms', [twins])
    const main = page.locator('main')
    const dialog = page.getByRole('dialog', { name: 'Delete Virtual Machine' })
    async function cancelCheck(opener, vm, other) {
      await opener.press('Enter')
      await dialog.waitFor()
      assert.equal(await dialog.locator('strong').innerText(), name)
      assert.equal(await dialog.locator('bdi').innerText(), vm.id)
      assert(!(await dialog.innerText()).includes(other.id))
      assert((await dialog.getAttribute('aria-describedby')).split(/\s+/).includes('delete-identity'))
      const cancel = dialog.getByRole('button', { name: 'Cancel', exact: true })
      assert(await cancel.evaluate(el => el === document.activeElement))
      await checkWidth(page)
      await cancel.press('Enter')
      await dialog.waitFor({ state: 'hidden' })
      assert(await opener.evaluate(el => el === document.activeElement))
      assert.deepEqual(writes, [])
    }
    await visit('/machines/list')
    const search = main.getByLabel('Search virtual machines')
    await search.fill(name)
    await main.getByText('2 of 2', { exact: true }).waitFor()
    const [first, second] = twins
    await search.fill(second.id)
    await main.getByText('1 of 2', { exact: true }).waitFor()
    await cancelCheck(button('Delete VM ' + name + ' · ' + second.id), second, first)
    assert.equal(await search.inputValue(), second.id)
    await search.fill('')
    await main.getByLabel('Resource group').selectOption('1')
    await main.getByText('1 of 1', { exact: true }).waitFor()
    await cancelCheck(button('Delete VM ' + name + ' · ' + first.id), first, second)
    overrides.set('vms/' + first.id, [cluster ? { vm: first, config: first } : { ...first, config: first }])
    await main.getByRole('link', { name: name + ' · ' + first.id, exact: true }).press('Enter')
    await page.waitForURL(origin + '/vms/' + first.id)
    await cancelCheck(button('Delete'), first, second)
    assert.deepEqual(errors, [])
    console.log(mode, width, 'same VM name, ID search, group and detail, cancelled with zero writes')
    return
  }
  if (cluster && process.argv.includes('--ram-help')) {
    overrides.set('vms/vm0/ha', [{ ...policy, mode: 'ram_mirror', missing_evidence: [],
      ram_mirror: { available: false, blockers: ['No consistent paused checkpoint'], missing_evidence: [
        { role: 'source', host_id: 'h0', code: 'consistent_checkpoint' },
      ] } }])
    await visit('/vms/vm0?tab=ha')
    const help = page.locator('main details').filter({ hasText: 'RAM mirroring prerequisites' })
    const summary = help.locator('summary')
    await summary.press('Enter')
    for (const reason of [/Missing predecessor/, /Baseline mismatch/, /Confirmation pending/, /No consistent paused checkpoint/]) {
      await help.getByText(reason).waitFor()
    }
    await page.getByText(/Live replication is unconfirmed/).waitFor()
    await checkWidth(page)
    await summary.press('Enter')
    assert(await summary.evaluate(el => el === document.activeElement && !el.parentElement.open))
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    console.log(width, 'HA RAM checkpoint help, keyboard and no readiness claim')
    return
  }
  if (cluster && process.argv.includes('--disk-host-loss')) {
    const main = page.locator('main')
    const volume = { id: datasets['storage/datastores'][0].mount_source.slice('coresan://'.length),
      name: 'archive', status: 'online', total_bytes: 100 * GiB, free_bytes: 70 * GiB }
    const nodes = hosts.map(h => ({ ...h, san_enabled: true, san_node_id: h.id }))
    overrides.set('hosts', [nodes])
    overrides.set('san/volumes:c1', [[volume]])
    overrides.set('san/volumes/' + volume.id + '/browse', [[{ name: 'already.raw', is_dir: false, size_bytes: GiB }]])
    await visit('/vms/create')
    await page.getByLabel('Machine Name').fill('keep-draft')
    await page.getByLabel('Cluster', { exact: true }).selectOption('c1')
    await page.getByLabel('Target Host').selectOption('h0')
    await button('Expert mode').press('Enter')
    await main.getByRole('button', { name: 'Storage', exact: true }).press('Enter')
    await button('Browse CoreSAN').press('Enter')
    await page.getByRole('button', { name: /^already.raw / }).press('Enter')
    const disk = main.getByText('/vmm/san/archive/already.raw', { exact: true })
    await disk.waitFor()
    const open = button('Create SAN Disk')
    const dialog = page.getByRole('dialog', { name: 'Create VM Disk' })
    const cancel = dialog.getByRole('button', { name: 'Cancel' })
    await open.press('Enter')
    await dialog.getByRole('radio').waitFor()
    await dialog.getByLabel('Disk file name').fill('old-draft.raw')
    await cancel.press('Enter')
    overrides.set('hosts', [{}, 503])
    await open.press('Enter')
    await dialog.getByText(/Cannot verify CoreSAN storage/).waitFor()
    assert(await button('Create 32 GB Disk').isDisabled())
    await cancel.press('Enter')
    await disk.waitFor()
    // The datastore registration deliberately still names the removed host.
    overrides.set('hosts', [[nodes[1]]])
    await open.press('Enter')
    await dialog.getByText(/Selected host is no longer/).waitFor()
    assert.equal(await dialog.getByRole('radio').count(), 0)
    assert.equal(await dialog.getByLabel('Disk file name').inputValue(), 'disk.raw')
    assert(await button('Create 32 GB Disk').isDisabled())
    await checkWidth(page)
    await cancel.press('Enter')
    assert(await open.evaluate(el => el === document.activeElement))
    await main.getByText(/No disks attached/).waitFor()
    assert.equal(await disk.count(), 0)
    await main.getByRole('button', { name: 'General', exact: true }).press('Enter')
    assert.equal(await page.getByLabel('Machine Name').inputValue(), 'keep-draft')
    assert.equal(await page.getByLabel('Target Host').inputValue(), 'h0')
    await page.getByLabel('Target Host').locator('option:checked').filter({ hasText: 'Unavailable' }).waitFor({ state: 'attached' })
    await page.getByLabel('Target Host').selectOption('h1')
    overrides.set('storage/datastores', [[{ ...datasets['storage/datastores'][0],
      host_mounts: [{ host_id: 'h1', hostname: 'berlin-02', mounted: true }] }]])
    await main.getByRole('button', { name: 'Storage', exact: true }).press('Enter')
    await open.press('Enter')
    await dialog.getByRole('radio').waitFor()
    overrides.set('hosts', [[]])
    await button('Browse existing disks').press('Enter')
    await dialog.getByText(/Selected host is no longer/).waitFor()
    assert.equal(await dialog.getByRole('radio').count(), 0)
    assert(await button('Create 32 GB Disk').isDisabled())
    await cancel.press('Enter')
    assert.deepEqual(writes, [])
    assert.deepEqual(storagePosts, [])
    assert.deepEqual(errors, [])
    console.log(width, 'CoreSAN picker, temporary inventory failure, removed host and no allocation')
    return
  }
  if (cluster && process.argv.includes('--task-revoked') && process.argv.includes('--overview')) {
    role = 'viewer'
    const main = page.locator('main')
    overrides.set('tasks', [{}, 403])
    await visit('/machines/list')
    if (width < 1024) await button('Open navigation').press('Enter')
    await page.locator('aside a[href="/operations/tasks"]').press('Enter')
    await page.waitForURL(origin + '/operations/tasks')
    const de = await page.evaluate(() => navigator.language.startsWith('de'))
    const notice = main.getByRole('alert').and(main.locator(':focus'))
    await notice.waitFor()
    assert.equal(await notice.innerText(), de ? 'Sie dürfen die Aufgabenliste nicht ansehen.' : 'You do not have permission to view tasks.')
    assert(await notice.evaluate(el => el.getBoundingClientRect().top >= 0 && el.getBoundingClientRect().bottom <= innerHeight))
    assert.equal(await main.getByRole('link').count(), 1)
    await page.keyboard.press('Tab')
    const back = main.getByRole('link', { name: de ? 'Zurück zur Übersicht' : 'Return to overview', exact: true })
    await back.and(main.locator(':focus')).waitFor()
    assert.equal(await back.getAttribute('href'), '/')
    await checkWidth(page)
    await page.keyboard.press('Enter')
    await page.waitForURL(origin + '/')
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'unfiltered task denial from navigation, focused explanation and keyboard return')
    return
  }
  if (cluster && process.argv.includes('--task-revoked')) {
    role = 'operator'
    const main = page.locator('main')
    const entry = { ...datasets.tasks[0], id: 'private-task', error: 'Prior task detail', status: 'failed' }
    overrides.set('tasks', [[entry]])
    await visit('/operations/tasks?vm=vm0')
    const row = main.getByTitle(entry.id)
    await row.waitFor()
    await main.getByRole('link', { name: 'VM HA · vm0' }).waitFor()
    await main.getByText('Prior task detail').waitFor()
    await row.focus()
    const rejected = page.waitForResponse(r => r.url().endsWith('/api/tasks') && r.status() === 403)
    overrides.set('tasks', [{ error: 'Access revoked' }, 403])
    await rejected
    const de = await page.evaluate(() => navigator.language.startsWith('de'))
    await main.getByRole('alert').filter({ hasText: de ? 'Sie dürfen die Aufgabenliste nicht ansehen.' : 'You do not have permission to view tasks.' }).waitFor()
    await main.getByRole('heading', { name: 'Tasks' }).and(main.locator(':focus')).waitFor()
    assert.equal(await main.locator('table, input, button, [title="private-task"]').count(), 0)
    assert.equal(await main.getByText(/vm0|Prior task detail|private-task/).count(), 0)
    assert.equal(await main.getByRole('link').count(), 1)
    await page.keyboard.press('Tab')
    const back = main.getByRole('link', { name: de ? 'Zurück zur Übersicht' : 'Return to overview', exact: true })
    assert(await back.evaluate(el => el === document.activeElement))
    assert.equal(await back.getAttribute('href'), '/')
    await checkWidth(page)
    await page.keyboard.press('Enter')
    await page.waitForURL(origin + '/')
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'operator task poll 403 clears VM context, restores focus and permits overview only')
    return
  }
  if (cluster && process.argv.includes('--task-return') && process.argv.includes('--migration-viewer')) {
    role = 'viewer'
    const main = page.locator('main')
    const list = '/operations/tasks?vm=vm0'
    const row = main.getByTitle('reader-task', { exact: true })
    const mobile = process.argv.includes('--focus-visibility')
    async function visibleFocus(item) {
      await item.and(page.locator(':focus')).waitFor()
      if (!mobile) return
      // Do not scroll the locator into view. Test where keyboard navigation left it.
      const visible = await item.evaluate(el => {
        const area = el.closest('main').getBoundingClientRect()
        const rect = el.getBoundingClientRect()
        if (rect.top < Math.max(0, area.top) || rect.bottom > Math.min(innerHeight, area.bottom) ||
            rect.left < Math.max(0, area.left) || rect.right > Math.min(innerWidth, area.right)) return false
        return [rect.top + 1, (rect.top + rect.bottom) / 2, rect.bottom - 1].every(y =>
          el.contains(document.elementFromPoint((rect.left + rect.right) / 2, y)))
      })
      assert(visible, 'Focused element clipped or covered: ' + item)
    }
    const cases = mobile ? [['failed', 'de']] : [['failed', 'de'], ['needs_review', 'en'], ['needs_review', 'de'], ['failed', 'en'], ['completed', 'de']]
    for (const [status, lang] of cases) {
      const task = { ...datasets.tasks[0], id: 'reader-task', status }
      overrides.set('tasks', [[task]])
      overrides.set('tasks/reader-task', [task])
      await visit(list)
      await page.evaluate(value => { Object.defineProperty(navigator, 'language', { value }) }, lang)
      await row.press('Enter')
      await main.getByText('Task ID reader-task', { exact: true }).waitFor()
      const warning = main.getByRole('alert')
      assert.equal(await warning.count(), status === 'completed' ? 0 : 1)
      if (status !== 'completed') {
        assert.equal(await warning.getAttribute('lang'), lang)
        assert.match(await warning.innerText(), lang === 'de'
          ? /nicht, wo die VM läuft.*Start könnte Daten gefährden.*Keine Kopie starten.*nicht wiederholen.*Operator.*VM-ID.*Quell- oder Zielhost.*exklusiven CoreSAN-Schreibrechte/
          : /cannot show where the VM is running.*start could put data at risk.*Do not start either copy or retry migration.*operator.*VM ID.*both hosts.*exclusive CoreSAN write access/)
      }
      assert.equal(await main.locator('a[href*="tab=migration"], a[href*="tab=ha"], #migration-diagnosis').count(), 0)
      assert.equal(await main.getByRole('button', { name: /refresh diagnosis|start|migrate|apply|power on/i }).count(), 0)
      await visibleFocus(main.getByRole('heading', { name: 'Tasks', exact: true }))
      await checkWidth(page)
      await page.keyboard.press('Tab')
      const back = main.getByRole('link', { name: 'Back to tasks for VM · vm0', exact: true })
      await visibleFocus(back)
      if (mobile) {
        assert.deepEqual(page.viewportSize(), { width, height: width === 320 ? 640 : 320 })
        await page.keyboard.press('Tab')
        await visibleFocus(button('Show all recent tasks'))
        await page.keyboard.press('End')
        await page.waitForFunction(() => {
          const area = document.querySelector('main')
          return area.scrollTop > 0 && area.scrollTop + area.clientHeight >= area.scrollHeight - 1
        })
        await page.keyboard.press('Shift+Tab')
        await visibleFocus(back)
      }
      await page.keyboard.press('Enter')
      await page.waitForURL(origin + list)
      await visibleFocus(row)
    }
    assert.deepEqual(diagnoses, [])
    assert.deepEqual(protectionRequests, [])
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, mobile ? 'German migration warning, visible focus after scrolling and keyboard return'
      : 'viewer migration warning, both languages, keyboard return without operator actions')
    return
  }
  if (cluster && process.argv.includes('--task-return')) {
    const main = page.locator('main')
    const de = width !== 390
    await page.addInitScript(value => Object.defineProperty(navigator, 'language', { value }), de ? 'de-DE' : 'en-US')
    const vm = 'vm0'
    const list = '/operations/tasks?vm=' + vm
    const detail = '/operations/tasks?id=job-7'
    const entry = { ...datasets.tasks[0], task_type: 'vm.update', id: 'job-7', status: 'completed' }
    const other = { ...entry, id: 'job-8', target_id: 'vm01' }
    const heading = main.getByRole('heading', { name: 'Tasks', exact: true })
    const row = main.getByTitle(entry.id, { exact: true })
    const back = main.getByRole('link', { name: 'Back to tasks for VM · vm0', exact: true })
    const focused = async item => {
      await item.and(main.locator(':focus')).waitFor()
      assert(await item.evaluate(el => el === document.activeElement))
    }
    const rows = [[other, entry]]
    overrides.set('tasks', rows)
    await visit(list)
    async function open(reply, text) {
      overrides.set('tasks/job-7', reply)
      await main.locator('#vm-task-scope').filter({ hasText: de ? /Aufgaben für VM vm0 aus den letzten 50/ : /Tasks for VM vm0 among/ }).waitFor()
      assert.equal(await row.getAttribute('href'), detail)
      assert.equal(await main.getByTitle(other.id).count(), 0)
      await row.press('Enter')
      await page.waitForURL(origin + detail)
      await main.getByText(text).waitFor()
      await focused(heading)
      assert.equal(await back.getAttribute('href'), list)
      await page.keyboard.press('Tab')
      await focused(back)
      await checkWidth(page)
    }
    async function returnToList(reply) {
      overrides.set('tasks', reply)
      await page.keyboard.press('Enter')
      await page.waitForURL(origin + list)
    }
    await open([entry], 'Task ID job-7')
    await returnToList(rows)
    await focused(row)
    for (const bad of [other, { ...other, id: entry.id }, { ...entry, target_type: 'host' }]) {
      await open([bad], /does not match the requested task/)
      assert.equal(await main.getByRole('link', { name: /VM · vm01/ }).count(), 0)
      assert.equal(await button('Copy task link').count(), 0)
      await returnToList(rows)
      await focused(row)
    }
    await open([entry], 'Task ID job-7')
    let release
    await returnToList(new Promise(resolve => { release = resolve }))
    await main.getByText('Loading tasks…').waitFor()
    await focused(heading)
    await page.keyboard.press('Tab')
    const ha = main.getByRole('link', { name: 'VM HA · vm0', exact: true })
    await focused(ha)
    release(rows)
    await row.waitFor()
    await focused(ha)
    await open([{}, 404], /Task not found/)
    await returnToList([[other]])
    await main.getByText(/No matching VM task/).waitFor()
    await focused(heading)
    await checkWidth(page)
    overrides.set('tasks', rows)
    await visit(list)
    async function denied(single, name, href) {
      const alert = main.getByRole('alert')
      await alert.waitFor()
      assert.equal(await alert.innerText(), single
        ? (de ? 'Sie dürfen diese Aufgabe nicht ansehen.' : 'You do not have permission to view this task.')
        : (de ? 'Sie dürfen die Aufgabenliste nicht ansehen.' : 'You do not have permission to view tasks.'))
      assert.equal(await alert.getAttribute('lang'), de ? 'de' : 'en')
      await focused(heading)
      assert.equal(await heading.getAttribute('aria-describedby'), await alert.getAttribute('id'))
      assert.equal(await main.locator('table, input, button, #vm-task-scope').count(), 0)
      assert.equal(await main.getByRole('link').count(), 1)
      const exit = main.getByRole('link', { name, exact: true })
      await page.keyboard.press('Tab')
      await focused(exit)
      assert.equal(await exit.getAttribute('href'), href)
      assert.equal(await exit.getAttribute('lang'), de ? 'de' : 'en')
      await checkWidth(page)
    }
    overrides.set('tasks/job-7', [{}, 403])
    await row.press('Enter')
    await page.waitForURL(origin + detail)
    await denied(true, de ? 'Zurück zu den Aufgaben für VM · vm0' : 'Back to tasks for VM · vm0', list)
    // History changes before React replaces the detail page. Both pages have an alert.
    const detailAlert = await main.getByRole('alert').elementHandle()
    await returnToList([{}, 403])
    await page.waitForFunction(oldAlert => !oldAlert.isConnected, detailAlert)
    await detailAlert.dispose()
    await denied(false, de ? 'Zurück zur Übersicht' : 'Return to overview', '/')
    assert.equal(await ha.count(), 0)
    assert.equal(await main.getByText(/vm0|job-7/).count(), 0)
    overrides.set('tasks', rows)
    // An untrusted query parameter cannot supply the origin of a denied task.
    await visit(detail + '&vm=vm01')
    await denied(true, de ? 'Zurück zu den letzten Aufgaben' : 'Return to recent tasks', '/operations/tasks')
    assert.equal(await main.getByText(/vm01|job-7/).count(), 0)
    await page.keyboard.press('Enter')
    await page.waitForURL(origin + '/operations/tasks')
    await row.waitFor()
    overrides.set('tasks/job-7', [entry])
    for (const path of [detail, detail + '&vm=vm01']) {
      await visit(path)
      await main.getByText('Task ID job-7').waitFor()
      assert.equal(await main.getByRole('link', { name: /Back to tasks for VM/ }).count(), 0)
      await button('Show all recent tasks').waitFor()
    }
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'VM tasks, keyboard return, empty and denied lists, foreign responses and independent deep links')
    return
  }
  if (cluster && process.argv.includes('--quorum-tasks')) {
    const main = page.locator('main')
    const gap = { code: 'quorum', role: 'cluster' }
    const key = 'vms/vm0/ha'
    overrides.set(key, [{ ...policy, mode: 'ram_mirror', recovery_needs_review: true, missing_evidence: [gap],
      ram_mirror: { available: false, blockers: [], missing_evidence: [gap] } }])
    const interrupted = { ...datasets.tasks[0], task_type: 'vm.ha_restore', status: 'failed', error: 'HA check interrupted' }
    const unrelated = [{ ...interrupted, id: '1', target_id: 'vm01' }, { ...interrupted, id: '2', target_type: 'host' }]
    overrides.set('tasks', [[...unrelated, interrupted]])
    await visit('/vms/vm0')
    await button('Cold migrate').press('Enter')
    await button('Expert mode').press('Enter')
    const dialog = page.getByRole('dialog', { name: 'Cold migration' })
    assert(await button('Start cold migration').isDisabled())
    assert.equal(await dialog.getByRole('link', { name: 'Recent VM tasks' }).getAttribute('href'), '/operations/tasks?vm=vm0')
    await dialog.getByRole('link', { name: 'Review HA · vm0' }).press('Enter')
    await dialog.waitFor({ state: 'hidden' })
    const recent = main.getByRole('link', { name: 'Recent VM tasks' })
    const back = main.getByRole('link', { name: 'VM HA · vm0' })
    await main.getByText('VM ID · vm0').waitFor()
    await main.getByText(/Current CoreSAN quorum proof missing/).waitFor()
    assert(await button('Save policy').isDisabled())
    assert.equal(await button('Power On').count(), 0)
    await button('Refresh HA').focus()
    await page.keyboard.press('Tab')
    assert(await recent.evaluate(el => el === document.activeElement))
    await page.keyboard.press('Enter')
    await page.waitForURL(origin + '/operations/tasks?vm=vm0')
    await main.getByText('HA check interrupted', { exact: true }).waitFor()
    assert.equal(await main.locator('tbody tr').count(), 1)
    assert.equal(await main.getByRole('link', { name: /HA restore/i }).getAttribute('href'), '/operations/tasks?id=0')
    assert(await main.getByRole('heading', { name: 'Tasks' }).evaluate(el => el === document.activeElement))
    await checkWidth(page)
    overrides.set(key, [{}, 503])
    await back.press('Enter')
    await main.getByText(/Cannot read HA policy from the controller|Controller konnte die HA-Daten/).waitFor()
    overrides.set('tasks', [unrelated])
    await recent.press('Enter')
    await main.getByText(/No matching VM task/).waitFor()
    assert.equal(await back.getAttribute('href'), '/vms/vm0?tab=ha')
    assert.equal(await main.locator('tbody tr').count(), 0)
    await checkWidth(page)
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'expert HA, interrupted quorum check, exact recent VM tasks and empty return path')
    return
  }
  if (cluster && process.argv.includes('--cpu-timeout')) {
    role = 'viewer'
    const vm = { ...vms[0], state: 'paused' }
    overrides.set('vms/vm0', [{ vm, config: { ...vm, disk_images: ['/vmm/san/archive/billing.raw'] } }])
    const key = 'vms/vm0/migration/cpu-profile'
    const start = 'a0b1c2d3-1111-4333-8111-0123456789ab'
    const snapshot = { vm_id: vm.id, source_host_id: 'h0', target_host_id: 'h1', vm_start_id: start,
      cpu_profile: 'unavailable', error: 'Previous observation' }
    const status = page.getByRole('region', { name: 'CPU profile diagnosis' }).getByRole('status')
    const check = button('Check CPU profile')
    const calls = []
    page.on('request', req => { if (req.url().includes(key)) calls.push(req.method()) })
    await visit('/vms/vm0')
    await button('CPU profile diagnosis').press('Enter')
    await page.getByLabel('CPU comparison destination').selectOption('h1')
    overrides.set(key, [snapshot])
    await check.press('Enter')
    await status.getByText('Previous observation').waitFor()
    let release
    overrides.set(key, new Promise(resolve => { release = resolve }))
    await page.keyboard.press('Enter')
    await status.filter({ hasText: /Checking the VM start/ }).waitFor()
    assert.equal(await status.getByText(/Previous observation|VM start ·/).count(), 0)
    await status.getByText(/No verified CPU report/).waitFor({ timeout: 23000 })
    release([snapshot])
    assert.equal(await status.getByText(/Previous observation|VM start ·/).count(), 0)
    assert(await check.evaluate(el => el === document.activeElement && el.getAttribute('aria-disabled') === 'false'))
    assert.deepEqual(calls, ['GET', 'GET'])
    overrides.set(key, [{ ...snapshot, error: 'New observation' }])
    await page.keyboard.press('Enter')
    await status.getByText('New observation').waitFor()
    assert.equal(await status.getByText(/Previous observation|No verified CPU report/).count(), 0)
    assert.deepEqual(calls, ['GET', 'GET', 'GET'])
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'CPU timeout, live status, retained focus and manual retry')
    return
  }
  if (cluster && process.argv.includes('--cpu-route')) {
    role = 'viewer'
    const twins = ['vm0', 'vm1'].map(id => ({ ...vms[0], id, state: 'paused' }))
    const detail = vm => [{ vm, config: { ...vm, disk_images: ['/vmm/san/archive/' + vm.id + '.raw'] } }]
    overrides.set('vms', [twins])
    for (const vm of twins) overrides.set('vms/' + vm.id, detail(vm))
    const boot = ['a0b1c2d3-1111-4333-8111-0123456789ab', 'a0b1c2d3-1111-4333-8111-0123456789ac']
    const key = i => 'vms/vm' + i + '/migration/cpu-profile'
    const reply = i => [{ vm_id: twins[i].id, source_host_id: 'h0', target_host_id: 'h1',
      vm_start_id: boot[i], cpu_profile: 'unavailable', error: 'Snapshot for vm' + i }]
    const main = page.locator('main')
    const destination = page.getByLabel('CPU comparison destination')
    const check = button('Check CPU profile')
    const calls = []
    page.on('request', req => {
      if (req.url().includes('/migration/cpu-profile')) calls.push(req.url().slice(origin.length))
    })
    async function navigate(i) {
      if (width < 1024) await button('Open navigation').press('Enter')
      if (await button('Inventory').getAttribute('aria-pressed') === 'false') await button('Inventory').press('Enter')
      await expandClusterInventory(page)
      const link = page.locator('aside').getByRole('link', { name: 'billing-db · vm' + i, exact: true })
      assert.equal(await link.getAttribute('href'), '/vms/vm' + i)
      await link.press('Enter')
      await page.waitForURL(origin + '/vms/vm' + i)
    }
    async function inspect(i) {
      // The URL may change before React replaces the previous VM's open picker.
      const picker = button('CPU profile diagnosis').and(main.locator('[data-vm-id="vm' + i + '"]'))
      await picker.waitFor()
      assert.equal(await picker.getAttribute('aria-expanded'), 'false')
      assert.equal(await main.getByText(/VM start ·|Snapshot for/).count(), 0)
      await picker.press('Enter')
      await destination.waitFor()
      assert.equal(await destination.inputValue(), '')
      await destination.selectOption('h1')
      await main.getByText('VM vm' + i + ' · Source h0 → Destination h1').waitFor()
      overrides.set(key(i), reply(i))
      await destination.focus()
      await page.keyboard.press('Tab')
      assert(await check.evaluate(el => el === document.activeElement))
      await page.keyboard.press('Enter')
      await main.getByText('VM start · ' + boot[i]).waitFor()
      await checkWidth(page)
    }
    await visit('/vms/vm0')
    await inspect(0)
    let loadSecond
    overrides.set('vms/vm1', new Promise(resolve => { loadSecond = resolve }))
    await navigate(1)
    await main.getByText('Loading machine…').waitFor()
    assert.equal(await main.getByRole('region', { name: 'CPU profile diagnosis' }).count(), 0)
    loadSecond(detail(twins[1]))
    await inspect(1)
    let release
    overrides.set(key(1), new Promise(resolve => { release = resolve }))
    const pending = page.waitForRequest(req => req.url().includes(key(1)))
    await check.press('Enter')
    const previous = await pending
    await main.getByText(/Checking the VM start/).waitFor()
    const aborted = page.waitForEvent('requestfailed', req => req === previous)
    await navigate(0)
    await inspect(0)
    release(reply(1))
    await aborted
    await main.getByText('Snapshot for vm0').waitFor()
    assert.equal(await main.getByText('Snapshot for vm1').count(), 0)
    assert.deepEqual(calls, [0, 1, 1, 0].map((id, index) =>
      '/api/' + key(id) + '?source_host_id=h0&target_host_id=h1' + (index === 2 ? '&vm_start_id=' + boot[1] : '')))
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'CPU inventory route, identical VM names, cleared snapshot, aborted late GET and zero writes')
    return
  }
  if (cluster && process.argv.includes('--cpu-profile')) {
    const boot = 'a0b1c2d3-1111-4333-8111-0123456789ab'
    const nextBoot = 'a0b1c2d3-1111-4333-8111-0123456789ac'
    const targetB = 'h2 + spare'
    overrides.set('hosts', [[...hosts, { ...hosts[1], id: targetB }].map(h => ({ ...h, cpu_model: 'Same model' }))])
    function machine(state, extra = {}) {
      const vm = { ...vms[0], state, ...extra }
      overrides.set('vms/vm0', [{ vm, config: { ...vm, disk_images: ['/vmm/san/archive/billing.raw'] } }])
    }
    const key = 'vms/vm0/migration/cpu-profile'
    const section = page.getByRole('region', { name: 'CPU profile diagnosis' })
    const check = button('Check CPU profile')
    const report = (target, changes = {}) => ({ vm_id: 'vm0', source_host_id: 'h0', target_host_id: target,
      vm_start_id: boot, cpu_profile: 'unavailable', error: 'No bound paused profile.', ...changes })
    const calls = []
    page.on('request', request => {
      if (request.url().includes('/migration/cpu-profile')) calls.push(request.method())
    })
    async function read(reply, target, start) {
      overrides.set(key, reply)
      const pending = page.waitForRequest(req => new URL(req.url()).pathname === '/api/' + key)
      await check.press('Enter')
      const request = await pending
      assert.equal(request.method(), 'GET')
      assert.deepEqual([...new URL(request.url()).searchParams], [
        ['source_host_id', 'h0'], ['target_host_id', target], ...(start ? [['vm_start_id', start]] : []),
      ])
    }
    const absent = async () => assert.equal(await section.getByText(/Live migration blocked|VM start ·/).count(), 0)
    machine('running')
    await visit('/vms/vm0?tab=logs')
    await button('Cold migrate').press('Enter')
    const select = page.getByLabel('Destination host')
    await select.selectOption('h1')
    await check.waitFor()
    await select.focus()
    await page.keyboard.press('Tab')
    assert(await check.evaluate(el => el === document.activeElement))
    assert.deepEqual(calls, [])
    await read([report('h1')], 'h1')
    await section.getByText(/No verified source CPU measurement/).waitFor()
    await section.getByText('VM start · ' + boot).waitFor()
    await checkWidth(page)
    let release
    await read(new Promise(resolve => { release = resolve }), 'h1', boot)
    await section.getByText(/Checking the VM start/).waitFor()
    await absent()
    await select.selectOption(targetB)
    await read([report(targetB, { cpu_profile: 'source_only', error: 'Source observation only.' })], targetB)
    await section.getByText(/Target measurement unavailable/).waitFor()
    release([report('h1', { cpu_profile: 'incompatible', error: 'Obsolete result' })])
    await checkWidth(page)
    assert.equal(await section.getByText(/Obsolete result|incompatible/).count(), 0)
    await section.getByText(/Target measurement unavailable/).waitFor()
    await button('Expert mode').press('Enter')
    await select.selectOption('h1')
    await absent()
    await read([report('h1', { cpu_profile: 'incompatible', error: 'Measured mismatch.' })], 'h1')
    await section.getByText(/profiles are incompatible/).waitFor()
    await read([report('h1', { vm_start_id: nextBoot })], 'h1', boot)
    await section.getByText(/Unverified response/).waitFor()
    await absent()
    for (const [status, text] of [[404, /CPU profile route or VM unavailable/], [503, /Cannot verify this VM start/],
      [409, /VM start or host selection changed/], [422, /CPU comparison unavailable/]]) {
      await read([report('h1'), status], 'h1')
      await section.getByText(text).waitFor()
      await absent()
    }
    assert(await button('Start cold migration').isDisabled())
    await page.keyboard.press('Escape')

    role = 'viewer'
    machine('paused')
    await visit('/vms/vm0')
    assert.equal(await button('Cold migrate').count(), 0)
    await button('CPU profile diagnosis').press('Enter')
    await page.getByLabel('CPU comparison destination').selectOption('h1')
    await read([report('h1')], 'h1')
    await section.getByText('VM start · ' + boot).waitFor()
    machine('paused', { updated_at: '2026-04-04 10:11:12' })
    await section.getByText('VM start · ' + boot).waitFor({ state: 'hidden' })
    await read([report('h1', { vm_start_id: nextBoot })], 'h1')
    await section.getByText('VM start · ' + nextBoot).waitFor()
    await checkWidth(page)
    await read([report('h1', { vm_id: 'vm1' })], 'h1', nextBoot)
    await section.getByText(/Unverified response/).waitFor()
    await absent()
    assert(calls.every(method => method === 'GET'))
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'CPU profile GET, bound start, host switch, late reply, missing route and read-only viewer')
    return
  }
  if (cluster && (process.argv.includes('--drs-proof-code') || process.argv.includes('--drs-proof-ids') || process.argv.includes('--drs-proof') || process.argv.includes('--drs-lost') || process.argv.includes('--drs-conflict') || process.argv.includes('--drs-targets') || process.argv.includes('--drs-refresh'))) {
    const main = page.locator('main')
    const list = 'drs/recommendations'
    const plan = [1, 2].map(id => ({ id, cluster_id: 'c1', vm_id: 'vm0', vm_name: 'billing-db',
      source_host_id: 'h0', source_host_name: 'source', target_host_id: 'h' + id, target_host_name: 'backup',
      priority: 'high', reason: 'Load', status: 'pending', created_at: '2026-04-04' }))
    const row = i => main.getByRole('article', { name: 'Recommendation ' + i, exact: true })
    const apply = i => row(i).getByRole('button', { name: 'Apply' })
    overrides.set('vms/vm0/ha', [{ ...policy, missing_evidence: [], ram_mirror: { ...policy.ram_mirror, missing_evidence: [] } }])
    if (process.argv.includes('--drs-proof-code') || process.argv.includes('--drs-proof-ids') || process.argv.includes('--drs-proof') || process.argv.includes('--drs-lost')) {
      const lost = process.argv.includes('--drs-lost')
      const scoped = process.argv.includes('--drs-proof-ids')
      const coded = process.argv.includes('--drs-proof-code')
      const proof = scoped ? /Migration abgelehnt.*CoreSAN.*Empfangsbestätigung/ : /Migration rejected.*direct CoreSAN connection.*verified receipt/
      await page.addInitScript(language => Object.defineProperty(navigator, 'language', { value: language }), scoped ? 'de-DE' : 'en-US')
      const posts = []
      let context = {}
      await page.route(origin + '/api/drs/1/apply', route => {
        posts.push(route.request().method())
        if (lost) return route.abort('connectionreset')
        return route.fulfill({ status: 409, json: coded ? slotRefusal : { ...context, error: 'CoreSAN UDS proof and verified target receipt are required for every slot' } })
      })
      for (const mismatch of scoped ? [null, 'target', 'vm'] : [null]) {
        if (scoped) context = { vm_id: mismatch === 'vm' ? 'foreign-vm' : 'vm0', target_host_id: mismatch === 'target' ? 'h2' : 'h1' }
        overrides.set(list, [plan])
        overrides.set('vms/vm0/migration/status', noMigration)
        await visit('/cluster/drs')
        await apply(1).waitFor()
        await row(1).getByText(/Checking VM recovery/).waitFor({ state: 'hidden' })
        assert(await apply(1).isEnabled())
        const reload = page.waitForResponse(r => r.url().endsWith('/api/' + list))
        await apply(1).press('Enter')
        await reload
        const diagnosis = row(1).getByRole('link', { name: 'Migration diagnosis' })
        if (lost || mismatch) {
          const message = mismatch ? /VM- oder Ziel-ID.*ungewiss.*VM vm0.*Ziel h1.*wiederholen/
            : /No confirmation.*Outcome unknown for destination h1.*Do not retry.*VM vm0/
          await row(1).getByText(message).waitFor()
          await diagnosis.and(page.locator(':focus')).waitFor()
          assert.equal(await diagnosis.getAttribute('aria-describedby'), 'hold-1')
          assert.equal(await row(1).getByText(/foreign-vm|h2/).count(), 0)
          if (lost) assert.equal(await main.getByText(/does not match this request/).count(), 0)
          overrides.set(list, [plan.map(rec => ({ ...rec, reason: 'Refreshed after disconnect' }))])
          await button('Refresh recommendations').press('Enter')
          await row(1).getByText(/Refreshed after disconnect/).waitFor()
          for (const id of [1, 2]) {
            await row(id).getByText(message).waitFor()
            await row(id).getByText(/Checking VM recovery/).waitFor({ state: 'hidden' })
            assert.equal(await row(id).getByRole('link', { name: 'Migration diagnosis' }).getAttribute('href'), '/vms/vm0?tab=migration')
          }
          assert.equal(await main.getByText(/Migration rejected|Migration abgelehnt|Controller rejected|verified receipt|Another recommendation/).count(), 0)
        } else {
          await row(1).getByText(proof).waitFor()
          await row(2).getByText(/Another recommendation for destination h1 was rejected/).waitFor()
          assert.equal(await row(2).getByText(proof).count(), 0)
          assert.equal(await main.getByText(/Outcome unknown/).count(), 0)
          await diagnosis.and(page.locator(':focus')).waitFor()
        }
        for (const id of [1, 2]) assert(await apply(id).isDisabled())
        await checkWidth(page)
        const denied = scoped && !mismatch
        if (denied) overrides.set('vms/vm0/migration/status', [noMigration[0], 403])
        await diagnosis.press('Enter')
        await page.locator('#migration-diagnosis:focus').waitFor()
        if (denied) {
          await main.getByText('Operator access is required.').waitFor()
          assert.equal(await main.getByText(/No cold migration found|vor dem Anlegen einer Aufgabe/).count(), 0)
          assert.equal(await main.getByRole('link', { name: 'Datenträger dieser VM prüfen' }).count(), 0)
          overrides.set('vms/vm0/migration/status', noMigration)
          await button('Refresh diagnosis').press('Enter')
        }
        await main.getByText('No cold migration found for this VM.').waitFor()
        assert.equal(new URL(page.url()).pathname, '/vms/vm0')
        if (lost || mismatch) {
          await (await migrationNotice(page)).warning.waitFor()
          assert.equal(await button('Cold migrate').count(), 0)
        }
        if (coded) await checkRefusedDiagnosis(false)
        if (process.argv.includes('--drs-proof')) await checkChangedPlacement({ cluster_id: 'c2' })
        assert.deepEqual(posts.splice(0), ['POST'])
        assert.deepEqual(writes, [])
        assert.deepEqual(errors, [])
        console.log(width, mismatch ? 'DRS conflicting ' + mismatch + ' remains unconfirmed' : lost ? 'DRS lost reply locks competing destinations' : 'DRS proof rejection scoped to the selected destination')
      }
      return
    }
    if (process.argv.includes('--drs-conflict')) {
      const reload = button('Refresh recommendations')
      const de = width !== 390
      await page.addInitScript(value => Object.defineProperty(navigator, 'language', { value }), de ? 'de-DE' : 'en-US')
      for (const [body, rejected] of [
        [{}, false],
        [{ error: 'Conflict', ok: true, task_id: 'accepted', code: 'inspect_coresan_close_history', vm_id: 'vm0' }, false],
        [{ error: 'Conflict', target_host_id: 'h2' }, false],
        [{ error: 'Destination unavailable', vm_id: 'vm0', target_host_id: 'h1' }, true],
      ]) {
        const mismatch = body.target_host_id === 'h2'
        const unknown = de
          ? mismatch ? /VM- oder Ziel-ID.*ungewiss.*VM vm0.*Ziel h1.*wiederholen/ : /Bestätigung des Controllers fehlt.*ungewiss.*VM vm0.*Ziel h1.*wiederholen/
          : mismatch ? /VM or destination ID.*Outcome unknown for destination h1.*Do not retry.*VM vm0/ : /No confirmation.*Outcome unknown for destination h1.*Do not retry.*VM vm0/
        overrides.set(list, [plan])
        overrides.set('drs/1/apply:write', [body, 409])
        overrides.set('vms/vm0/migration/status', noMigration)
        await visit('/cluster/drs')
        await apply(1).waitFor()
        await row(1).getByText(/Checking VM recovery/).waitFor({ state: 'hidden' })
        assert(await apply(1).isEnabled())
        const refreshed = page.waitForResponse(r => r.url().endsWith('/api/' + list))
        await apply(1).press('Enter')
        await refreshed
        for (const id of [1, 2]) {
          await row(id).getByText(rejected ? /Controller rejected the request.*Destination unavailable/ : unknown).waitFor()
          assert(await apply(id).isDisabled())
          if (!rejected) assert.equal(await row(id).getByText(/Controller rejected|Apply blocked/).count(), 0)
        }
        overrides.set(list, [plan.map(rec => ({ ...rec, reason: 'Refreshed plan' }))])
        await reload.press('Enter')
        for (const id of [1, 2]) {
          await row(id).getByText(/Refreshed plan/).waitFor()
          await row(id).getByText(/Checking VM recovery/).waitFor({ state: 'hidden' })
          assert.equal(await apply(id).isEnabled(), rejected)
        }
        overrides.set(list, [[{ ...plan[1], id: 3 }]])
        await reload.press('Enter')
        await apply(3).waitFor()
        await row(3).getByText(/Checking VM recovery/).waitFor({ state: 'hidden' })
        assert.equal(await apply(3).isEnabled(), rejected)
        await checkWidth(page)
        if (!rejected) {
          await row(3).getByText(unknown).waitFor()
          await row(3).getByRole('link', { name: 'Migration diagnosis' }).press('Enter')
          await page.locator('#migration-diagnosis:focus').waitFor()
          await page.getByText('No cold migration found for this VM.').waitFor()
          await button('General').press('Enter')
          await (await migrationNotice(page)).review.waitFor()
          assert.equal(await button('Cold migrate').count(), 0)
        }
        assert.deepEqual(writes.splice(0), ['drs/1/apply'])
      }
      assert.deepEqual(errors, [])
      console.log(width, 'DRS 409 evidence, replacement proposal and manual route, one intercepted POST')
      return
    }
    if (process.argv.includes('--drs-refresh')) {
      const reload = button('Refresh recommendations')
      const warning = main.getByRole('alert').filter({ hasText: 'Plan refresh failed' })
      const task = row(1).getByRole('link', { name: 'Review migration task' })
      const reads = []
      page.on('request', req => {
        if (req.url().endsWith('/api/' + list)) reads.push(req.method())
      })
      overrides.set(list, [plan])
      overrides.set('drs/1/apply:write', [{ ok: true, action: 'migration_started', migration_type: 'cold', task_id: 'accepted-1' }])
      await visit('/cluster/drs')
      await apply(1).waitFor()
      await row(1).getByText(/Checking VM recovery/).waitFor({ state: 'hidden' })
      assert(await apply(1).isEnabled())
      overrides.set(list, [{ error: 'Controller unavailable' }, 503])
      await apply(1).press('Enter')
      for (const retry of [false, true]) {
        await page.waitForFunction(() => document.activeElement?.textContent?.includes('Plan refresh failed') &&
          document.activeElement.getAttribute('role') === 'alert')
        assert.match(await warning.innerText(), /accepted for VM vm0/)
        assert.match(await warning.innerText(), /without repeating the action/)
        assert.equal(await task.getAttribute('href'), '/operations/tasks?id=accepted-1')
        for (const id of [1, 2]) {
          assert(await apply(id).isDisabled())
          assert(await row(id).getByRole('button', { name: 'Dismiss' }).isDisabled())
        }
        await checkWidth(page)
        await page.keyboard.press('Tab')
        assert(await reload.evaluate(el => el === document.activeElement))
        if (retry) overrides.set(list, [[{ ...plan[0], reason: 'Still pending on controller' }]])
        await page.keyboard.press('Enter')
      }
      await row(1).getByText(/Still pending on controller/).waitFor()
      await row(1).getByText(/Checking VM recovery/).waitFor({ state: 'hidden' })
      assert.equal(await warning.count(), 0)
      assert(await reload.evaluate(el => el === document.activeElement))
      assert(await apply(1).isDisabled())
      assert.equal(await task.getAttribute('href'), '/operations/tasks?id=accepted-1')
      assert.deepEqual(reads, ['GET', 'GET', 'GET', 'GET'])
      assert.deepEqual(writes, ['drs/1/apply'])
      assert.deepEqual(errors, [])
      console.log(width, 'accepted DRS action, two failed reads, focus, GET-only reload and stale plan locked')
      return
    }
    overrides.set('hosts', [hosts.map(host => ({ ...host, cpu_model: 'Same model' }))])
    await visit('/')
    const guidance = main.locator('details').filter({ hasText: 'CPU profile guidance' })
    await guidance.locator('summary').press('Enter')
    await guidance.getByText(/Matching CPU model names do not prove compatibility/).waitFor()
    assert.deepEqual(await guidance.locator('code').allTextContents(), ['unavailable', 'source_only', 'incompatible'])
    await checkWidth(page)
    for (const [response, expected] of [
      [{ ok: true, action: 'migration_started', migration_type: 'cold', task_id: 'move-1' }, /Cold migration requested for destination h1/],
      [{ ok: true }, /Outcome unknown for destination h1/],
    ]) {
      overrides.set(list, [plan])
      let release
      overrides.set('drs/1/apply:write', new Promise(resolve => { release = resolve }))
      await visit('/cluster/drs')
      await main.getByText(/Multiple proposals for the same VM/).waitFor()
      for (const id of [1, 2]) {
        await row(id).getByText('Destination · backup (h' + id + ')').waitFor()
        await row(id).getByText(/Checking VM recovery/).waitFor({ state: 'hidden' })
        assert(await apply(id).isEnabled())
        assert.equal(await apply(id).getAttribute('aria-describedby'), 'destination-' + id + ' requirement-' + id)
        await row(id).locator('#requirement-' + id).filter({ hasText: /requires a confirmed stopped source/ }).waitFor()
      }
      const sent = page.waitForRequest(req => req.method() === 'POST' && req.url().endsWith('/api/drs/1/apply'))
      await apply(1).press('Enter')
      await sent
      assert(await apply(2).isDisabled())
      assert(await row(2).getByRole('button', { name: 'Dismiss' }).isDisabled())
      overrides.set(list, [[{ ...plan[1], reason: 'Updated proposal' }]])
      release([response])
      await row(2).getByText(/Updated proposal/).waitFor()
      await row(2).getByText(expected).waitFor()
      assert.equal(await row(1).count(), 0)
      assert(await apply(2).isDisabled())
      const task = row(2).getByRole('link', { name: 'Review migration task' })
      if (response.task_id) assert.equal(await task.getAttribute('href'), '/operations/tasks?id=move-1')
      else assert.equal(await task.count(), 0)
      await button('Refresh recommendations').press('Enter')
      await row(2).getByText(expected).waitFor()
      assert(await apply(2).isDisabled())
      await checkWidth(page)
      assert.deepEqual(writes.splice(0), ['drs/1/apply'])
    }
    assert.deepEqual(errors, [])
    console.log(width, 'CPU guidance, competing DRS targets and older replies, intercepted actions only')
    return
  }
  if (cluster && process.argv.includes('--vm-disconnected')) {
    const main = page.locator('main')
    const other = { ...vms[1], name: vms[0].name, state: 'stopped' }
    overrides.set('vms', [[other, vms[0]]])
    overrides.set('hosts', [[{ ...hosts[0], connection_state: 'disconnected' }, hosts[1]]])
    overrides.set('vms/vm0/migration/status', [installedSnapshot()])
    await visit('/machines/list')
    const search = main.getByLabel('Search virtual machines')
    await search.fill('billing-db')
    const link = name => main.getByRole('link', { name, exact: true })
    const diagnosis = link('Migration diagnosis for billing-db · vm0')
    await diagnosis.waitFor()
    await link('billing-db · vm1').waitFor()
    assert.equal(await main.getByText('Host connection unavailable').count(), 1)
    assert.equal(await link('Migration diagnosis for billing-db · vm1').count(), 0)
    await checkWidth(page)
    await search.fill('vm0')
    await link('billing-db · vm1').waitFor({ state: 'hidden' })
    await link('billing-db · vm0').focus()
    await page.keyboard.press('Tab')
    assert(await diagnosis.evaluate(el => el === document.activeElement))
    await page.keyboard.press('Enter')
    await page.waitForURL(origin + '/vms/vm0?tab=migration')
    await main.getByText('VM ID · vm0').waitFor()
    await main.getByText('Host disconnected.', { exact: true }).waitFor()
    assert(await main.locator('#migration-diagnosis').evaluate(el => el === document.activeElement))
    assert.equal(await button('Power On').count(), 0)
    const refreshed = page.waitForResponse(r => r.url().endsWith('/api/vms/vm0/migration/status'))
    await button('Refresh diagnosis').press('Enter')
    await refreshed
    await main.getByText('Host disconnected.', { exact: true }).waitFor()
    await checkWidth(page)
    assert.deepEqual(diagnoses, Array(2).fill(['admin', 'vms/vm0/migration/status', 'GET']))
    overrides.set('hosts', [{}, 503])
    await visit('/machines/list')
    await diagnosis.waitFor()
    assert.equal(await main.getByText('Host status unknown').count(), 2)
    role = 'viewer'
    await visit('/machines/list')
    await link('billing-db · vm0').waitFor()
    await main.getByText('Host status unknown').first().waitFor()
    assert.equal(await diagnosis.count(), 0)
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'VM search, disconnected host, exact diagnosis and no power request')
    return
  }
  if (cluster && (process.argv.includes('--drs-close') || process.argv.includes('--drs-return'))) {
    const main = page.locator('main')
    const row = i => main.getByRole('article', { name: 'Recommendation ' + i, exact: true })
    const apply = i => row(i).getByRole('button', { name: 'Apply' })
    const code = 'inspect_coresan_close_history'
    const error = "Cannot read this VM's CoreSAN CLOSE history. Verify the migration journal before retrying."
    const rows = vms.slice(0, 2).map((vm, i) => ({ id: i + 1, cluster_id: 'c1', vm_id: vm.id, vm_name: 'billing-db',
      source_host_id: 'h0', source_host_name: 'berlin-01', target_host_id: 'h1', target_host_name: 'berlin-02',
      priority: 'high', reason: 'Load', status: 'pending', created_at: '2026-04-04' }))
    overrides.set('drs/recommendations', [rows])
    for (const { vm_id } of rows) overrides.set('vms/' + vm_id + '/ha', [{ ...policy, vm_id, missing_evidence: [],
      ram_mirror: { ...policy.ram_mirror, missing_evidence: [] } }])
    const latest = completedSnapshot(installedSnapshot())
    overrides.set('vms/vm0/migration/status', [{ ...latest, migration_blocked: true,
      recovery: { cluster_start_blocked: true, ha_blocked: false, target_start: null,
        close_blocker: error, next_checks: [{ code, host_id: null }] } }])
    const focused = locator => page.waitForFunction(selector => document.activeElement?.matches(selector), locator)
    if (process.argv.includes('--drs-return')) {
      const area = 'section[aria-label="Pending recommendations"]'
      const original = 'article[aria-label="Recommendation 1"]'
      await visit('/cluster/drs')
      for (const [next, expected] of [
        [[rows[1], rows[0]], original],
        [[{ ...rows[1], id: 1 }], area],
        [[], area],
      ]) {
        await row(1).getByRole('link', { name: 'Migration diagnosis' }).press('Enter')
        await page.waitForURL(origin + '/vms/vm0?tab=migration')
        await main.getByText(/Review earlier CoreSAN CLOSE/).waitFor()
        overrides.set('drs/recommendations', [next])
        await page.goBack()
        await focused(expected)
        await checkWidth(page)
        if (next.length === 1) {
          overrides.set('drs/recommendations', [rows])
          await button('Refresh recommendations').press('Enter')
          await row(1).getByText(/Move billing-db · vm0/).waitFor()
        }
      }
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'DRS back focus, reordered, reused ID and removed, read only')
      return
    }
    const closeHistory = overrides.get('vms/vm0/migration/status')
    for (const body of [{ error, code, vm_id: 'vm1' }, { error, vm_id: 'vm0' }, { error, code, vm_id: 'vm0' }]) {
      // The conflict arises after the read and before the controller accepts the POST.
      overrides.set('vms/vm0/migration/status', noMigration)
      overrides.set('drs/1/apply:write', [body, 409])
      await visit('/cluster/drs')
      for (const i of [1, 2]) {
        await apply(i).waitFor()
        await row(i).getByText(/Checking VM recovery/).waitFor({ state: 'hidden' })
        assert(await apply(i).isEnabled())
      }
      await apply(1).press('Enter')
      if (body.code && body.vm_id === 'vm0') {
        const warning = row(1).getByRole('alert').filter({ hasText: 'Apply blocked for VM vm0' })
        await warning.waitFor()
        // The preflight GET must see the empty history. Publish the conflict
        // for the diagnosis only after the POST has returned its 409.
        overrides.set('vms/vm0/migration/status', closeHistory)
        assert(await warning.evaluate(el => el === document.activeElement))
        assert(await apply(1).isDisabled())
        assert(await apply(2).isEnabled())
        assert.equal(await row(2).getByRole('alert').count(), 0)
        await checkWidth(page)
        await page.keyboard.press('Tab')
        assert(await warning.getByRole('link', { name: 'Migration diagnosis' }).evaluate(el => el === document.activeElement))
        await page.keyboard.press('Enter')
        await page.waitForURL(origin + '/vms/vm0?tab=migration')
        await main.getByText(/CoreSAN CLOSE history · Cannot read/).waitFor()
        await main.getByText(/Review earlier CoreSAN CLOSE/).waitFor()
        await main.getByText(/Migration #8 · completed/).waitFor()
        await main.getByText('Source definition retired').waitFor()
        assert.equal(await main.getByText(/Destination start ·/).count(), 0)
        assert.equal(await main.getByText(/Inconsistent migration data/).count(), 0)
        assert.equal(await button('Power On').count(), 0)
        await checkWidth(page)
        await page.goBack()
        await row(1).getByText(/CoreSAN CLOSE unresolved/).waitFor()
        await focused('article[aria-label="Recommendation 1"]')
        assert(await apply(1).isDisabled())
      } else {
        await row(1).getByText(body.vm_id === 'vm0' ? /Controller rejected the request/ : /Outcome unknown for destination h1/).waitFor()
        assert.equal(await main.getByText(/Apply blocked for VM/).count(), 0)
        assert.equal(await row(1).getByRole('alert').getByRole('link').count(), 0)
        assert(await apply(1).isDisabled())
        assert(await apply(2).isEnabled())
      }
      assert.deepEqual(writes.splice(0), ['drs/1/apply'])
    }
    assert.deepEqual(errors, [])
    console.log(width, 'DRS 409, exact VM, earlier CLOSE journal and one intercepted POST per case')
    return
  }
  if (cluster && (process.argv.includes('--drs') || process.argv.includes('--vm-links'))) {
    const clear = { ...policy, missing_evidence: [], ram_mirror: { ...policy.ram_mirror, missing_evidence: [] } }
    overrides.set('vms/vm0/ha', [clear])
    overrides.set('vms/vm0/migration/status', noMigration)
    const main = page.locator('main')
    const diagnosis = async tab => {
      await page.waitForURL(origin + '/vms/vm0?tab=' + tab)
      await page.waitForFunction(id => document.activeElement?.id === id, tab === 'ha' ? 'ha-heading' : 'migration-diagnosis')
      assert.equal(await button(tab === 'ha' ? 'HA policy' : 'Migration diagnosis').getAttribute('aria-pressed'), 'true')
      await checkWidth(page)
    }
    if (process.argv.includes('--drs')) {
      const row = i => main.getByRole('article', { name: 'Recommendation ' + i, exact: true })
      const apply = i => row(i).getByRole('button', { name: 'Apply' })
      const close = { code: 'verify_coresan_flush_and_close', role: 'source', host_id: 'h0' }
      const rows = vms.map((vm, i) => ({ id: i + 1, cluster_id: 'c1', vm_id: vm.id, vm_name: 'billing-db'.repeat(10),
        source_host_id: 'h0', source_host_name: 'berlin-01', target_host_id: 'h1', target_host_name: 'berlin-02',
        priority: 'high', reason: 'Load', status: 'pending', created_at: '2026-04-04' }))
      overrides.set('drs/recommendations', [rows])
      const both = { ...clear, recovery_needs_review: true, ram_mirror: { ...clear.ram_mirror, missing_evidence: [close] } }
      let release
      overrides.set('vms/vm0/ha', new Promise(resolve => { release = resolve }))
      overrides.set('vms/vm1/ha', [{ ...clear, vm_id: 'vm1', recovery_needs_review: true }])
      overrides.set('vms/vm2/ha', [{ ...clear, vm_id: 'vm2', missing_evidence: [close] }])
      overrides.set('vms/vm3/ha', [both]) // wrong VM
      overrides.set('vms/vm4/ha', [{}, 503])
      overrides.set('vms/vm5/ha', [{ ...clear, vm_id: 'vm5' }])
      await visit('/cluster/drs')
      await row(1).getByText(/Checking VM recovery/).waitFor()
      assert(await apply(1).isDisabled())
      await row(2).getByText(/HA review required/).waitFor()
      await row(3).getByText(/CoreSAN CLOSE unresolved/).waitFor()
      assert.equal(await row(2).getByText(/CoreSAN CLOSE unresolved/).count(), 0)
      assert.equal(await row(3).getByText(/HA review required/).count(), 0)
      for (const i of [4, 5]) {
        await row(i).getByText(/Cannot verify/).waitFor()
        assert.equal(await row(i).getByText(/HA review required|CoreSAN CLOSE unresolved/).count(), 0)
      }
      overrides.set('vms/vm0/ha', [both])
      release([both])
      await row(1).getByText(/HA review required/).waitFor()
      await row(1).getByText(/CoreSAN CLOSE unresolved/).waitFor()
      for (const i of [1, 2, 3, 4, 5]) assert(await apply(i).isDisabled())
      await row(6).getByText(/Checking VM recovery/).waitFor({ state: 'hidden' })
      assert(await apply(6).isEnabled())
      overrides.set('vms/vm5/ha', [{ ...clear, vm_id: 'vm5', recovery_needs_review: true }])
      await apply(6).press('Enter')
      await row(6).getByText(/No migration was requested/).waitFor()
      assert(await apply(6).isDisabled())
      assert.deepEqual(writes, [])
      await checkWidth(page)
      const ha = row(1).getByRole('link', { name: 'Review HA' })
      const migration = row(1).getByRole('link', { name: 'Migration diagnosis' })
      await ha.focus()
      await page.keyboard.press('Tab')
      assert(await migration.evaluate(el => el === document.activeElement))
      await page.keyboard.press('Tab')
      assert(await row(1).getByRole('button', { name: 'Dismiss' }).evaluate(el => el === document.activeElement))
      for (const [link, tab] of [[ha, 'ha'], [migration, 'migration']]) {
        await link.press('Enter')
        await diagnosis(tab)
        await page.goBack()
        await row(1).getByText(/HA review required/).waitFor()
      }
      overrides.set('drs/recommendations', [[], 503])
      await button('Refresh recommendations').press('Enter')
      await main.getByText(/Cannot read recommendations/).waitFor()
      assert.equal(await button('Apply').count(), 0)
      overrides.set('drs/recommendations', [rows])
      role = 'operator'
      await visit('/cluster/drs')
      await row(1).getByText(/Ask an administrator/).waitFor()
      for (const label of ['Apply', 'Dismiss', 'Add Rule']) assert.equal(await button(label).count(), 0)
    } else {
      overrides.set('tasks', [[datasets.tasks[0], { ...datasets.tasks[0], id: 'restore', task_type: 'vm.ha_restore' }]])
      await visit('/operations/tasks')
      await (await taskHaLink(page, 'vm0', false)).press('Enter')
      await diagnosis('ha')
      await button('Migration diagnosis').press('Enter')
      await page.waitForURL(origin + '/vms/vm0?tab=migration')
      assert(await button('Migration diagnosis').evaluate(el => el === document.activeElement))
      await page.goBack()
      await diagnosis('ha')
      await page.goForward()
      await diagnosis('migration')
      await page.goBack()
      await diagnosis('ha')
      await page.goBack()
      await main.getByRole('link', { name: 'Migration diagnosis', exact: true }).press('Enter')
      await diagnosis('migration')
      await page.goBack()
      await (await taskHaLink(page, 'vm0', false)).waitFor()
      await checkWidth(page)
    }
    assert(protectionRequests.every(([role,,method]) => role === 'admin' && method === 'GET'))
    assert(diagnoses.every(([,,method]) => method === 'GET'))
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, process.argv.includes('--drs') ? 'DRS holds, preflight and diagnosis' : 'task diagnosis history and focus')
    return
  }
  if (cluster && (process.argv.includes('--quorum') || process.argv.includes('--ha-inventory'))) {
    if (process.argv.includes('--quorum')) await quorumChecks(page, visit, button, overrides)
    else await haInventoryChecks(page, visit, button, overrides)
    assert(protectionRequests.every(([role, , method]) => role === 'admin' && method === 'GET'))
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    return
  }
  if (cluster && process.argv.includes('--dual-active')) {
    const main = page.locator('main')
    const key = 'vms/vm0/migration/status'
    const running = node => ({ host_id: node, local_start: 'active', error: null, fence_matches_task: null,
      observation: { node, vm: 'vm0', defined: true, runtime: 'running', fence: { state: 'clear' }, writer_handoff_pending: false } })
    const data = { ...installedSnapshot(), source: running('h0'), target: running('h1'),
      recovery: { cluster_start_blocked: true, ha_blocked: false, target_start: null,
        next_checks: [{ code: 'investigate_dual_writer_risk', host_id: null }] } }
    if (process.argv.includes('--switch-vm')) {
      role = 'operator'
      await page.routeWebSocket('**/*', socket => socket.onMessage(() => errors.push('Unexpected console input')))
      const twins = ['vm0', 'vm1'].map(id => ({ ...vms[0], id, state: 'paused' }))
      overrides.set('vms', [twins])
      for (const vm of twins) overrides.set('vms/' + vm.id, [{ vm, config: { ...vm,
        disk_images: ['/vmm/san/archive/' + vm.id + '.raw'] } }])
      const second = 'vms/vm1/migration/status'
      overrides.set(second, noMigration)
      await page.addInitScript(() => {
        // Observe actual XHR completion (including cancellation) without changing its behaviour.
        const open = XMLHttpRequest.prototype.open
        window.finishedReads = 0
        XMLHttpRequest.prototype.open = function (...args) {
          if (String(args[1]).endsWith('/vms/vm0/migration/status'))
            this.addEventListener('loadend', () => window.finishedReads++, { once: true })
          return open.apply(this, args)
        }
      })
      async function expert(id) {
        await main.locator('[data-vm-id="' + id + '"]').waitFor()
        await button('Cold migrate').press('Enter')
        const dialog = page.getByRole('dialog', { name: 'Cold migration' })
        await dialog.getByText(/Source state · paused/).waitFor()
        await button('Expert mode').press('Enter')
        await page.keyboard.press('Tab')
        const link = dialog.getByRole('link', { name: 'Migration diagnosis' })
        await link.and(page.locator(':focus')).waitFor()
        assert.equal(await link.getAttribute('href'), '/vms/' + id + '?tab=migration')
        await page.keyboard.press('Enter')
        await main.locator('#migration-diagnosis:focus').waitFor()
        await main.getByText('VM ID · ' + id, { exact: true }).waitFor()
      }
      for (const lang of ['de', 'en']) {
        overrides.set(key, [data])
        await visit('/vms/vm0')
        await page.evaluate(value => Object.defineProperty(navigator, 'language', { value }), lang)
        await expert('vm0')
        const alert = main.getByRole('alert').filter({ hasText: lang === 'de' ? /Beide Hosts melden eine aktive VM/ : /Both hosts report an active VM/ })
        await alert.waitFor()
        assert.equal(await alert.getAttribute('lang'), lang)
        let release
        overrides.set(key, new Promise(resolve => { release = resolve }))
        const request = page.waitForRequest(req => req.url().endsWith('/api/' + key))
        await button('Refresh diagnosis').press('Enter')
        await request
        await main.getByText(/Reading migration records/).waitFor()
        assert.equal(await alert.count(), 0)
        if (width < 1024) await button('Open navigation').press('Enter')
        if (await button('Inventory').getAttribute('aria-pressed') === 'false') await button('Inventory').press('Enter')
        await expandClusterInventory(page)
        await page.locator('aside').getByRole('link', { name: 'billing-db · vm1', exact: true }).press('Enter')
        await page.waitForURL(origin + '/vms/vm1')
        await expert('vm1')
        const empty = main.getByText('No cold migration found for this VM.')
        await empty.waitFor()
        await page.keyboard.press('Tab')
        const refresh = button('Refresh diagnosis').and(page.locator(':focus'))
        await refresh.waitFor()
        release([data])
        await page.waitForFunction(() => window.finishedReads === 2)
        await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))))
        assert(await refresh.isVisible())
        assert(await empty.isVisible())
        assert.equal(await main.getByText(/Beide Hosts melden|Both hosts report|Migration #8|VM ID · vm0/).count(), 0)
        assert.equal(await main.getByRole('alert').count(), 0)
        await checkWidth(page)
      }
      assert.deepEqual(diagnoses, [key, key, second, key, key, second].map(path => ['operator', path, 'GET']))
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'late dual-active diagnosis cannot replace the second VM or take focus in German or English')
      return
    }
    overrides.set(key, [data])
    await visit('/vms/vm0?tab=migration')
    const de = await page.evaluate(() => navigator.language.startsWith('de'))
    const alert = main.getByRole('alert').filter({ hasText: de ? /Beide Hosts melden eine aktive VM/ : /Both hosts report an active VM/ })
    await alert.waitFor()
    await main.locator('#migration-diagnosis:focus').waitFor()
    await page.keyboard.press('Tab')
    const refresh = button('Refresh diagnosis')
    await refresh.and(page.locator(':focus')).waitFor()
    for (const missing of [false, true]) {
      if (missing) {
        overrides.set(key, [{ ...data, ack_journal: { format: 'unavailable' }, last_confirmed_step: null }])
        await refresh.press('Enter')
        await alert.getByText(await journalTitle(page)).waitFor()
      }
      await page.keyboard.press('Tab')
      await alert.and(page.locator(':focus')).waitFor()
      assert.equal(await main.getByRole('alert').count(), 1)
      assert.equal(await main.getByText(/Possible simultaneous disk writers/).count(), 0)
      assert.match(await alert.innerText(), de ? /sofort.*[\s\S]*CoreSAN.*nur ein einziger Host Schreibrechte/
        : /immediately.*[\s\S]*CoreSAN.*exclusive write access/)
      await main.getByText(/Cluster start · Blocked/).waitFor()
      await checkWidth(page)
      await page.keyboard.press('Shift+Tab')
      await refresh.and(page.locator(':focus')).waitFor()
    }
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'both hosts active, one early keyboard alert with or without a journal')
    return
  }
  if (cluster && (process.argv.includes('--receipt-loss') || process.argv.includes('--journal-help'))) {
    const expert = process.argv.includes('--journal-help')
    if (expert) role = 'operator'
    await page.addInitScript(language => Object.defineProperty(navigator, 'language', { value: language }),
      expert ? 'de-DE' : 'en-US')
    const key = 'vms/vm0/migration/status'
    const main = page.locator('main')
    const history = main.getByRole('region', { name: 'Historical destination start' })
    const stop = main.getByRole('region', { name: 'CoreSAN stop checkpoint' })
    const refresh = button('Refresh diagnosis')
    const { id, later, checkpoint, snapshot, completed } = historicalSnapshot()
    // The destination is now stopped and otherwise eligible for a new move.
    const vm = { ...vms[0], host_id: 'h1', state: 'stopped' }
    overrides.set('vms/vm0', [{ vm, config: { ...vm, disk_images: ['/vmm/san/archive/billing.raw'] } }])
    const target = { ...completed.target, local_start: 'possible',
      observation: { ...completed.target.observation, runtime: 'stopped' } }
    const bindings = ['h0', 'h1'].map(host_id => ({ code: 'verify_coresan_uds_binding', host_id, slot: { disk: 0 } }))
    const verified = { ...snapshot, target, recovery: { ...completed.recovery, next_checks: bindings } }
    const unavailable = { ...verified, last_confirmed_step: null, pending_step: null, stop_checkpoint: null,
      task: { ...completed.task, target_vm_start_id: null }, ack_journal: { format: 'unavailable' },
      recovery: { ...completed.recovery, next_checks: [{ code: 'inspect_task_and_journal', host_id: null }, ...bindings] } }
    overrides.set(key, [verified])
    await visit('/vms/vm0?tab=migration')
    await history.getByText('Confirmed by the destination agent for this migration').waitFor()
    await history.getByText(id, { exact: true }).waitFor()
    await stop.getByText(checkpoint.checkpoint_id, { exact: true }).waitFor()
    await stop.getByText('Destination verification · Confirmed').waitFor()
    await main.getByText('Source definition retired').waitFor()
    async function cleared() {
      assert.equal(await stop.count(), 0)
      assert.equal(await history.locator('code').count(), 0)
      for (const value of [id, later, checkpoint.checkpoint_id, 'Source definition retired',
        'Confirmed by the destination agent for this migration', 'Destination verification · Confirmed',
        'Source FLUSH and CLOSE · Confirmed', 'No pending request recorded'])
        assert.equal(await main.getByText(value, { exact: true }).count(), 0)
      assert.equal(await main.getByRole('button', { name: /retry|start|power on|cold migrate/i }).count(), 0)
    }
    async function unknown() {
      await history.getByText(/Unknown. No matching start receipt/).waitFor()
      const warning = main.getByRole('alert')
      await warning.getByText(await journalTitle(page), { exact: true }).waitFor()
      assert.equal(await warning.count(), 1)
      assert.equal(await warning.getAttribute('lang'), expert ? 'de' : 'en')
      await warning.getByText(expert ? /Keine Kopie starten.*nicht wiederholen.*keine Sperren aufheben/
        : /Do not start either copy, retry migration or clear locks/).waitFor()
      const steps = warning.getByRole('listitem')
      assert.equal(await steps.count(), 2)
      assert.match(await steps.nth(0).innerText(), expert ? /VM-ID aus der Aufgabe.*Quell- und Zielhost/
        : /VM ID from the task.*source and destination hosts/)
      assert.match(await steps.nth(1).innerText(), expert ? /Administrator.*CoreSAN.*alle Datenträger.*nur ein einziger Host Schreibrechte/
        : /administrator.*CoreSAN.*same host has exclusive write access.*every VM disk/)
      await main.getByText(expert ? /Vergleichen Sie die Aufgaben-ID.*Migrationsprotokoll/
        : /Compare the task ID with the migration journal/).waitFor()
      assert.deepEqual(await main.locator('dl dd').allTextContents(), ['Unknown', 'Unknown'])
      await cleared()
      await checkWidth(page)
    }
    let release
    overrides.set(key, new Promise(resolve => { release = resolve }))
    await refresh.press('Enter')
    await main.getByText(/Reading migration records/).waitFor()
    await cleared()
    overrides.set(key, [unavailable])
    release([unavailable])
    await unknown()
    assert(await refresh.evaluate(el => document.activeElement === el))

    // Older responses omit the start ID entirely. The same guard must apply.
    overrides.set(key, [{ ...unavailable, task: completed.task }])
    // Exercise the real read-only preflight. Even an attempted POST fails this fixture.
    await button('General').press('Enter')
    await button('Cold migrate').press('Enter')
    const dialog = page.getByRole('dialog', { name: 'Cold migration' })
    if (expert) await button('Expert mode').press('Enter')
    await dialog.getByLabel('Destination host').selectOption('h0')
    if (!expert) await button('Next').press('Enter')
    await dialog.getByRole('checkbox').press('Space')
    await button('Start cold migration').press('Enter')
    await dialog.getByRole('alert').filter({ hasText: /Review recovery and CoreSAN write ownership.*No migration was requested/ }).waitFor()
    assert.equal(await button('Start cold migration').count(), 0)
    assert.equal(await dialog.getByRole('checkbox').count(), 0)
    await dialog.getByRole('link', { name: 'Migration diagnosis' }).and(page.locator(':focus')).waitFor()
    await checkWidth(page)
    await page.keyboard.press('Enter')
    await main.locator('#migration-diagnosis:focus').waitFor()
    await unknown()
    assert.deepEqual(diagnoses, Array(4).fill([expert ? 'operator' : 'admin', key, 'GET']))
    if (expert) {
      overrides.set('tasks/transfer', [{ ...datasets.tasks[0], id: 'transfer', status: 'completed', progress_pct: 100 }])
      await page.keyboard.press('Tab')
      await refresh.and(page.locator(':focus')).waitFor()
      await page.keyboard.press('Tab')
      await main.getByRole('link', { name: 'View migration task' }).and(page.locator(':focus')).waitFor()
      await page.keyboard.press('Enter')
      await main.getByText('Task ID transfer').waitFor()
      await unknown()
      role = 'viewer'
      await visit('/operations/tasks?id=transfer')
      await main.getByText('Task ID transfer').waitFor()
      assert.equal(await refresh.count(), 0)
      assert.equal(await main.getByText(await journalTitle(page)).count(), 0)
      assert.deepEqual(diagnoses, Array(5).fill(['operator', key, 'GET']))
    }
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'confirmed receipt cleared during refresh, unavailable journal blocks repeat migration')
    return
  }
  if (cluster && process.argv.includes('--receipt-race')) {
    await receiptRaceChecks(page, visit, button, overrides)
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'historical receipt rechecked against task VM and status after delayed diagnosis')
    return
  }
  if (cluster && process.argv.includes('--start-receipt')) {
    await startReceiptChecks(page, visit, button, overrides)
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'historical destination start ID, exact v1 task and checkpoint, no inference or retry')
    return
  }
  if (cluster && (process.argv.includes('--target-start') || process.argv.includes('--dual-hold'))) {
    if (process.argv.includes('--target-start')) await targetStartChecks(page, visit, button, overrides)
    else await dualHoldChecks(page, visit, button, overrides)
    assert(protectionRequests.every(([role, , method]) => role === 'admin' && method === 'GET'))
    assert(diagnoses.every(([, , method]) => method === 'GET'))
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    return
  }
  if (cluster && process.argv.includes('--writer')) {
    await writerChecks(page, visit, button, overrides, storagePosts)
    assert(diagnoses.every(([, , method]) => method === 'GET'))
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    assert.deepEqual(storagePosts, [])
    return
  }
  if (cluster && process.argv.includes('--start-generation')) {
    const key = 'vms/vm0/migration/status'
    const main = page.locator('main')
    const refresh = button('Refresh diagnosis')
    const history = main.getByRole('region', { name: 'Historical destination start' })
    const { id, later, task, snapshot, completed } = historicalSnapshot()
    const changed = main.getByText(/current destination start ID differs/)
    const missing = main.getByText(/current destination start ID could not be verified/)
    function open(code) {
      return { ...snapshot, status: 'needs_review', migration_blocked: true,
        task: { ...task, task_status: 'failed', progress_pct: 75 }, last_confirmed_step: 'start_accepted',
        ack_journal: { format: 'v1', entries: completed.ack_journal.entries.slice(0, 17) },
        recovery: { cluster_start_blocked: true, ha_blocked: false, target_start: 'unconfirmed',
          next_checks: [{ code, host_id: 'h1' }, { code: 'verify_target_runtime', host_id: 'h1' }] } }
    }
    overrides.set(key, [open('target_start_generation_changed')])
    await visit('/vms/vm0?tab=migration')
    for (const [present, absent] of [[changed, missing], [missing, changed]]) {
      if (present === missing) {
        overrides.set(key, [open('missing_target_start_generation')])
        await refresh.press('Enter')
      }
      await present.waitFor()
      assert.equal(await absent.count(), 0)
      await history.getByText(id, { exact: true }).waitFor()
      await main.getByText(/historical receipt cannot identify the current instance/).waitFor()
      await main.getByText(/Handover is unverified/).waitFor()
      assert.equal(await main.getByText(later).count(), 0)
      assert.equal(await main.getByRole('button', { name: /retry|start|power on/i }).count(), 0)
      await checkWidth(page)
    }
    overrides.set(key, [snapshot])
    await refresh.press('Enter')
    await main.getByText('Source definition retired').waitFor()
    await history.getByText(id, { exact: true }).waitFor()
    assert.equal(await main.getByText(/Handover is unverified|current destination start ID|CoreSAN writer handoff unverified/).count(), 0)
    assert(await refresh.evaluate(el => el === document.activeElement))
    assert(diagnoses.every(([, path, method]) => path === key && method === 'GET'))
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'destination generation changed, missing, and ordinary later boot')
    return
  }
  if (cluster && process.argv.includes('--migration-task-changed')) {
    role = 'operator'
    const main = page.locator('main')
    const list = '/operations/tasks?vm=vm0'
    const task = datasets.tasks[0]
    const other = { ...task, id: 'other', status: 'completed' }
    const latest = Array.from({ length: 49 }, (_, i) => ({ ...datasets.tasks[1], id: 'foreign-' + i }))
    overrides.set('vms/vm0/migration/status', noMigration)
    const scope = main.locator('#vm-task-scope')
    async function checkScope(de) {
      await scope.waitFor()
      assert.equal(await scope.getAttribute('lang'), de ? 'de' : 'en')
      assert.equal(await scope.innerText(), de
        ? 'Aufgaben für VM vm0 aus den letzten 50 Clusteraufgaben. Dieser Verlauf bestätigt weder das aktuelle Quorum noch die Freigabe zur Wiederherstellung.'
        : 'Tasks for VM vm0 among the latest 50 cluster tasks. Task history cannot confirm current quorum or authorize recovery.')
      assert.equal(await main.getByRole('heading', { name: 'Tasks', exact: true }).getAttribute('aria-describedby'), 'vm-task-scope')
      assert.equal(await main.getByTitle('other', { exact: true }).getAttribute('href'), '/operations/tasks?id=other')
      assert.equal(await main.locator('a[title^="foreign-"]').count(), 0)
    }
    for (const [index, replacement] of [
      { ...task, task_type: 'vm.ha_restart' },
      { ...task, created_at: '2026-05-02 11:15:00' },
      { ...task, target_id: 'vm1' },
      null,
    ].entries()) {
      overrides.set('tasks', [[task]])
      await visit(list)
      await main.getByRole('link', { name: 'Migration diagnosis', exact: true }).press('Enter')
      await main.getByText('No cold migration found for this VM.').waitFor()
      const de = index % 2 === 0
      await page.evaluate(value => { Object.defineProperty(navigator, 'language', { value }) }, de ? 'de-DE' : 'en-US')
      overrides.set('tasks', [[other, ...(replacement ? [replacement, ...latest.slice(1)] : latest)]])
      await main.getByRole('link', { name: 'Back to tasks for VM · vm0' }).press('Enter')
      await page.waitForURL(origin + list)
      const notice = main.getByRole('status').filter({ hasText: de
        ? 'Die ursprüngliche Migration lässt sich unter den letzten 50 Aufgaben nicht eindeutig zuordnen. Angezeigt werden die letzten Aufgaben für VM vm0.'
        : 'The original migration cannot be identified among the latest 50 tasks. Showing recent tasks for VM vm0.' })
      await notice.waitFor()
      assert.equal(await notice.getAttribute('lang'), de ? 'de' : 'en')
      await checkScope(de)
      assert.equal(await main.getByTitle(task.id, { exact: true }).count(), replacement?.target_id === 'vm0' ? 1 : 0)
      const heading = main.getByRole('heading', { name: 'Tasks', exact: true })
      await heading.and(page.locator(':focus')).waitFor()
      for (const el of [heading, notice]) assert(await el.evaluate(node => {
        const rect = node.getBoundingClientRect()
        return rect.top >= 0 && rect.bottom <= innerHeight
      }))
      await checkWidth(page)
      await page.keyboard.press('Tab')
      await main.getByRole('link', { name: 'VM HA · vm0', exact: true }).and(page.locator(':focus')).waitFor()
    }
    role = 'viewer'
    const german = width !== 390
    await page.addInitScript(value => Object.defineProperty(navigator, 'language', { value }), german ? 'de-DE' : 'en-US')
    await visit(list)
    await checkScope(german)
    assert.equal(await main.getByRole('link', { name: /VM HA|Migration diagnosis/ }).count(), 0)
    assert.equal(await main.getByText(/ursprüngliche Migration|original migration/).count(), 0)
    await main.getByRole('heading', { name: 'Tasks', exact: true }).and(page.locator(':focus')).waitFor()
    await page.keyboard.press('Tab')
    await button('Show all recent tasks').and(page.locator(':focus')).waitFor()
    await checkWidth(page)
    assert.deepEqual(diagnoses, Array(4).fill(['operator', 'vms/vm0/migration/status', 'GET']))
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'changed or expired migration keeps focus on filtered task heading')
    return
  }
  if (cluster && process.argv.includes('--migration-task-return')) {
    role = 'operator'
    const main = page.locator('main')
    const key = 'vms/vm0/migration/status'
    const back = main.getByRole('link', { name: 'Back to tasks for VM · vm0', exact: true })
    const task = { ...datasets.tasks[0], status: 'completed' }
    overrides.set('tasks', [[datasets.tasks[1], task]])
    overrides.set(key, noMigration)
    await visit('/operations/tasks?vm=vm0')
    await main.getByRole('link', { name: 'Migration diagnosis', exact: true }).press('Enter')
    await page.waitForURL(origin + '/vms/vm0?tab=migration')
    await main.getByText('No cold migration found for this VM.').waitFor()
    await main.locator('#migration-diagnosis:focus').waitFor()
    await page.keyboard.press('Tab')
    await button('Refresh diagnosis').and(page.locator(':focus')).waitFor()
    await page.keyboard.press('Tab')
    await back.and(page.locator(':focus')).waitFor()
    await checkWidth(page)
    await page.keyboard.press('Enter')
    await page.waitForURL(origin + '/operations/tasks?vm=vm0')
    await main.locator('a[href="/operations/tasks?id=0"]:focus').waitFor()
    assert.equal(await main.locator('a[href="/operations/tasks?id=1"]').count(), 0)
    await checkWidth(page)
    await visit('/vms/vm0?tab=migration')
    await main.getByText('No cold migration found for this VM.').waitFor()
    assert.equal(await back.count(), 0)
    assert.deepEqual(diagnoses, Array(2).fill(['operator', key, 'GET']))
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'missing migration history, return to the filtered VM task by keyboard')
    return
  }
  if (cluster && process.argv.includes('--ha-task-return')) {
    const main = page.locator('main')
    const task = { ...datasets.tasks[0], task_type: 'vm.ha_restore', status: 'needs_review' }
    const key = 'vms/vm0/ha'
    overrides.set('tasks', [[task]])
    overrides.set('tasks/0', [task])
    overrides.set(key, [{ ...policy, missing_evidence: [], activation_review: true, recovery_needs_review: true,
      ram_review_phase: 'activation_sent', blockers: ['RAM resume may have reached the target. Check the target before retrying.'] }])
    const readerDe = process.argv.includes('--viewer-history') && width !== 390
    await page.addInitScript(value => Object.defineProperty(navigator, 'language', { configurable: true, value }),
      readerDe ? 'de-DE' : 'en-US')
    const current = main.getByRole('region', { name: 'Current HA check' })
    const review = current.getByRole('link', { name: 'Review current HA for VM vm0' })
    const back = main.getByRole('link', { name: 'Back to HA task · 0' })
    await visit('/operations/tasks?vm=vm0')
    await main.locator('a[href="/operations/tasks?id=0"]').press('Enter')
    for (const changed of [false, true]) {
      // A needs_review task can show an English fallback before the HA GET finishes.
      const lang = changed || readerDe ? 'de' : 'en'
      const warning = current.getByRole('region', { name: 'RAM activation' }).getByRole('alert')
      await warning.getByText(lang === 'de'
        ? 'Die Aktivierung ist ungeklärt. Prüfen Sie auf beiden Hosts, ob die VM aktiv ist und wer die exklusiven CoreSAN-Schreibrechte besitzt.'
        : 'Activation is uncertain. Check both hosts for an active VM and verify exclusive CoreSAN write access.',
        { exact: true }).waitFor()
      assert.equal(await warning.getAttribute('lang'), lang)
      assert.equal(await current.getByText(/send phase|Versandphase|ACK|RAM resume may|before the VM resumed|vor dem Fortsetzen/).count(), 0)
      assert.equal(await main.locator('a[href="/vms/vm0?tab=ha"]').count(), 1)
      await checkWidth(page)
      await review.press('Enter')
      await page.waitForURL(origin + '/vms/vm0?tab=ha')
      await main.locator('#ha-heading:focus').waitFor()
      const phase = main.getByRole('region', { name: 'RAM activation' }).getByRole('alert')
      await phase.getByText(lang === 'de'
        ? /Versandphase.*Weder Zustellung noch Bestätigung .*ACK.*beiden Hosts.*CoreSAN-Schreibrechte/
        : /send phase.*neither delivery nor acknowledgement .*ACK.*both hosts.*CoreSAN write access/).waitFor()
      assert.equal(await phase.getAttribute('lang'), lang)
      await page.keyboard.press('Tab')
      await button('Refresh HA').and(page.locator(':focus')).waitFor()
      await page.keyboard.press('Tab')
      await back.and(page.locator(':focus')).waitFor()
      await checkWidth(page)
      if (changed) overrides.set('tasks/0', [{ ...task, target_id: 'vm1' }])
      else await page.evaluate(() => { Object.defineProperty(navigator, 'language', { configurable: true, value: 'de-DE' }) })
      await page.keyboard.press('Enter')
      await page.waitForURL(origin + '/operations/tasks?id=0')
      await main.getByRole('heading', { name: 'Tasks', exact: true }).and(page.locator(':focus')).waitFor()
      const list = main.getByRole('link', { name: 'Back to tasks for VM · vm0', exact: true })
      await list.waitFor()
      if (process.argv.includes('--viewer-history')) {
        // Keep the actual task and HA history entries while refreshing the account.
        await current.getByRole('region', { name: 'RAM activation' }).waitFor()
        role = 'viewer'
        await page.reload()
        async function viewerTask() {
          await main.getByText('Task ID 0', { exact: true }).waitFor()
          await main.getByRole('heading', { name: 'Tasks', exact: true }).and(page.locator(':focus')).waitFor()
          assert.equal(await current.count(), 0)
          assert.equal(await main.locator('a[href$="?tab=ha"]').count(), 0)
          await page.keyboard.press('Tab')
          await list.and(page.locator(':focus')).waitFor()
          assert.equal(await list.getAttribute('href'), '/operations/tasks?vm=vm0')
          await checkWidth(page)
        }
        await viewerTask()
        await page.goBack()
        await page.waitForURL(origin + '/vms/vm0?tab=ha')
        await main.locator('#ha-heading:focus').waitFor()
        const disks = await readerDisks(page, readerDe)
        assert.equal(await main.locator('a[href*="/operations/tasks"]').count(), 0)
        assert.equal(await button('Refresh HA').count(), 0)
        assert.equal(await button('Save policy').count(), 0)
        await page.keyboard.press('Tab')
        await disks.and(page.locator(':focus')).waitFor()
        await checkWidth(page)
        await page.goForward()
        await page.waitForURL(origin + '/operations/tasks?id=0')
        await viewerTask()
        await page.keyboard.press('Enter')
        await page.waitForURL(origin + '/operations/tasks?vm=vm0')
        await main.locator('a[href="/operations/tasks?id=0"]:focus').waitFor()
        assert.equal(await main.locator('a[href$="?tab=ha"]').count(), 0)
        assert(protectionRequests.length > 0 && protectionRequests.every(([user, path, method]) =>
          user === 'admin' && path === key && method === 'GET'))
        assert.deepEqual(diagnoses, [])
        assert.deepEqual(writes, [])
        assert.deepEqual(errors, [])
        console.log(width, 'HA history after role loss, viewer focus and filtered task return')
        return
      }
    }
    await main.getByText(/does not match the requested task/).waitFor()
    assert.equal(await current.count(), 0)
    assert(protectionRequests.every(([, path, method]) => path === key && method === 'GET'))
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'HA task to current policy and back, retained VM filter, changed target rejected')
    return
  }
  if (cluster && process.argv.includes('--ha-readonly-disks')) {
    const main = page.locator('main')
    const de = width === 320 || width === 640
    await page.addInitScript(value => Object.defineProperty(navigator, 'language', { value }), de ? 'de-DE' : 'en-US')
    const key = 'vms/vm0/ha'
    overrides.set(key, [{ error: 'Forbidden' }, 403])
    if (process.argv.includes('--disk-font')) {
      role = 'viewer'
      assert.equal(width, 320)
      const path = '/vmm/san/archive/' + 'directory'.repeat(12) + '/billing.raw'
      overrides.set('vms/vm0', [{ vm: vms[0], config: { ...vms[0], disk_images: [path] },
        disks: [{ path, size_bytes: 8 * GiB, used_bytes: GiB }] }])
      await page.addInitScript(() => document.addEventListener('DOMContentLoaded', () => {
        document.documentElement.style.fontSize = '200%'
      }, { once: true }))
      await visit('/vms/vm0?tab=ha')
      async function focused(item) {
        await item.and(page.locator(':focus')).waitFor()
        assert(await item.evaluate(el => {
          const r = el.getBoundingClientRect()
          const area = el.closest('main').getBoundingClientRect()
          return r.top >= Math.max(area.top, 0) && r.bottom <= Math.min(area.bottom, innerHeight) &&
            r.left >= 0 && r.right <= innerWidth && el.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2))
        }), 'Keyboard focus clipped at 200%')
      }
      await focused(main.locator('#ha-heading'))
      await page.keyboard.press('Tab')
      await focused(main.locator('a[href="/vms/vm0?tab=storage"]'))
      await page.keyboard.press('Enter')
      await focused(main.locator('#vm-disks'))
      for (const text of ['8.0 GB', '1.0 GB / 8.0 GB', path]) {
        const line = main.getByText(text, { exact: true })
        await line.waitFor()
        await line.evaluate(el => el.scrollIntoView({ block: 'end' }))
        assert(await line.evaluate(el => {
          const style = getComputedStyle(el)
          const range = document.createRange()
          range.selectNodeContents(el)
          const rects = [...range.getClientRects()]
          const area = el.closest('main').getBoundingClientRect()
          const last = rects.at(-1)
          return !!last && last.top >= Math.max(0, area.top) && last.bottom <= Math.min(innerHeight, area.bottom) &&
            el.contains(document.elementFromPoint(last.left + last.width / 2, last.top + last.height / 2)) &&
            parseFloat(style.fontSize) >= 24 && style.textOverflow !== 'ellipsis' &&
            el.scrollHeight <= el.clientHeight + 1 && rects.length > 0 &&
            rects.every(r => r.left >= area.left && r.right <= area.right)
        }), 'Clipped or unscaled disk detail: ' + text)
      }
      await checkWidth(page)
      assert.deepEqual(protectionRequests, [])
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'viewer keyboard focus, sizes and full CoreSAN path at 200% font size')
      return
    }
    if (process.argv.includes('--inventory')) {
      role = 'viewer'
      const paths = ['first', 'second'].map(part => '/vmm/san/archive/' + 'directory'.repeat(12) + part + '/billing.raw')
      const detail = (disk_images, disks) => overrides.set('vms/vm0', [{ vm: vms[0], config: { ...vms[0], disk_images }, disks }])
      const storage = '/vms/vm0?tab=storage'
      const heading = main.locator('#vm-disks:focus')
      const warning = main.locator('#disk-warning')
      const empty = de ? 'Keine Datenträger angeschlossen' : 'No disks attached'
      async function diskStatus(text) {
        await heading.waitFor()
        assert.equal(await heading.getAttribute('aria-describedby'), 'disk-status')
        const status = main.locator('#disk-status')
        assert.equal(await status.innerText(), text)
        assert.equal(await status.getAttribute('lang'), de ? 'de' : 'en')
        assert.equal(await warning.count(), 0)
        await checkWidth(page)
      }
      const sparse = ['', paths[0], '', paths[1]]
      const usage = paths.map(path => ({ path, size_bytes: GiB, used_bytes: 0 }))
      const extra = '/vmm/san/archive/other/billing.raw'
      const rowFor = path => main.getByText(path, { exact: true }).locator('..')
      const onlyConfig = de ? 'Nur konfiguriert · Keine Nutzungsdaten' : 'Configuration only · No usage data'
      detail(sparse, [usage[1], usage[0]])
      await visit('/vms/vm0?tab=ha')
      await (await readerDisks(page, de)).press('Enter')
      await page.waitForURL(origin + storage)
      await heading.waitFor()
      for (const path of paths) {
        const line = main.getByText(path, { exact: true })
        await line.waitFor()
        assert(await line.evaluate(el => el.scrollWidth <= el.clientWidth && el.scrollHeight <= el.clientHeight &&
          getComputedStyle(el).textOverflow !== 'ellipsis'))
      }
      assert.equal(await warning.count(), 0)
      await checkWidth(page)
      for (const [index, path] of paths.entries()) {
        await rowFor(path).getByText(index ? 'Disk(3)' : 'Disk(1)', { exact: true }).waitFor()
      }
      assert.equal(await main.getByText(onlyConfig).count(), 0)
      const repeated = ['', paths[1], '', paths[1]]
      const conflicting = [usage[1], { ...usage[1], size_bytes: 8 * GiB, used_bytes: GiB }]
      for (const [images, disks] of [[undefined], [['', null, paths[1]]],
        [repeated, conflicting],
        [['', paths[1], '', paths[1]], [usage[1]]],
        [sparse, [usage[1]]], [sparse, []], [sparse, [usage[1], { ...usage[0], path: extra }]],
        [paths, [null, { path: paths[1], size_bytes: 0, used_bytes: 0 }]]]) {
        detail(images, disks)
        await visit(storage)
        await heading.waitFor()
        assert.equal(await heading.getAttribute('aria-describedby'), 'disk-warning')
        assert.match(await warning.innerText(), de ? /Datenträgerangaben unvollständig.*keine CoreSAN-Schreibrechte/ : /Disk details are incomplete.*does not confirm CoreSAN write access/)
        if (images) {
          await main.getByText(de ? 'Schreibgeschützte Ansicht' : 'Read-only view', { exact: true }).waitFor()
          for (const path of new Set(images.filter(Boolean))) {
            assert.equal(await main.getByText(path, { exact: true }).count(), 1)
            const label = images.flatMap((p, i) => p === path ? [`Disk(${i})`] : []).join(', ')
            const row = rowFor(path)
            await row.getByText(label, { exact: true }).waitFor()
            const missing = !disks?.some(disk => disk?.path === path)
            assert.equal(await row.getByText(onlyConfig).count(), Number(missing))
            if (disks === conflicting) {
              await row.getByText(de ? 'Nutzung nicht eindeutig zuordenbar' : 'Usage cannot be assigned unambiguously', { exact: true }).waitFor()
              assert.equal(await row.getByText(/GB|%/).count(), 0)
            }
            if (missing || label.includes(',')) assert.equal(await row.getByText('Used', { exact: true }).count(), 0)
          }
          if (disks?.some(disk => disk?.path === extra)) {
            const row = rowFor(extra)
            await row.getByText(de ? 'Zusatzmeldung ohne konfigurierten Slot' : 'Additional report without a configured slot').waitFor()
            assert.equal(await row.getByText(/Disk\(/).count(), 0)
          }
        }
        assert.equal(await main.getByText(empty, { exact: true }).count(), 0)
        await checkWidth(page)
      }
      if (width !== 640) {
        for (const [images, disks] of [[sparse, [usage[1]]], [repeated, conflicting]]) {
          detail(images, disks)
          await visit('/vms/vm0')
          await main.getByText(de ? 'Datenträgerbelegung nicht verfügbar' : 'Disk usage unavailable', { exact: true }).waitFor()
          assert.equal(await main.getByText('Disk Usage', { exact: true }).count(), 0)
        }
      }
      detail(sparse)
      await visit(storage)
      await diskStatus(de ? 'Datenträgergrößen nicht verfügbar' : 'Disk sizes unavailable')
      for (const path of paths) await main.getByText(path, { exact: true }).waitFor()
      detail([])
      await visit(storage)
      await diskStatus(empty)
      assert.deepEqual(protectionRequests, [])
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'viewer disk paths wrap, incomplete metadata distinct from empty inventory')
      return
    }
    if (process.argv.includes('--disk-back')) {
      role = 'viewer'
      const ha = '/vms/vm0?tab=ha'
      await visit(ha)
      await main.locator('a[href="/vms/vm0?tab=storage"]').press('Enter')
      await main.locator('#vm-disks:focus').waitFor()
      await page.goBack()
      await page.waitForURL(origin + ha)
      async function visibleFocus(item) {
        await item.and(page.locator(':focus')).waitFor()
        assert(await item.evaluate(el => {
          const rect = el.getBoundingClientRect()
          const area = el.closest('main').getBoundingClientRect()
          return rect.top >= Math.max(0, area.top) && rect.bottom <= Math.min(innerHeight, area.bottom) &&
            rect.left >= Math.max(0, area.left) && rect.right <= Math.min(innerWidth, area.right) &&
            el.contains(document.elementFromPoint((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2))
        }), 'History focus must be visible without scrolling')
      }
      await visibleFocus(main.locator('#ha-heading'))
      await page.keyboard.press('Tab')
      await visibleFocus(main.locator('a[href="/vms/vm0?tab=storage"]'))
      assert.deepEqual(protectionRequests, [])
      assert.deepEqual(writes, [])
      assert.deepEqual(errors, [])
      console.log(width, 'viewer Back from disks focuses HA and Tab reaches the same VM disk link')
      return
    }
    async function disks() {
      const link = role === 'viewer' ? await readerDisks(page, de)
        : main.getByRole('link', { name: 'Review attached disks', exact: true })
      await link.waitFor()
      assert.equal(await link.getAttribute('href'), '/vms/vm0?tab=storage')
      assert.equal(await button('Save policy').count(), 0)
      assert.equal(await main.getByText('Loading HA policy…').count(), 0)
      await checkWidth(page)
      await link.press('Enter')
      await page.waitForURL(origin + '/vms/vm0?tab=storage')
      await main.locator('#vm-disks:focus').waitFor()
      await main.getByText('/vmm/san/archive/billing.raw', { exact: true }).waitFor()
      if (width === 640) {
        assert(await page.evaluate(() => navigator.maxTouchPoints > 0 && innerWidth > innerHeight))
        assert.equal(await page.getByTitle('Ctrl+Alt+Del').count(), 0)
      }
      await checkWidth(page)
    }
    role = 'viewer'
    await visit('/vms/vm0?tab=ha')
    await main.locator('#ha-heading:focus').waitFor()
    assert.equal(await main.getByRole('link', { name: 'Recent VM tasks' }).count(), 0)
    await disks()
    await button('HA information').press('Enter')
    await disks()
    assert.deepEqual(protectionRequests, [])
    role = 'admin'
    await visit('/vms/vm0?tab=ha')
    await main.getByText(/Cannot read HA policy/).waitFor()
    await disks()
    assert(protectionRequests.length > 0 && protectionRequests.every(([user, path, method]) =>
      user === 'admin' && path === key && method === 'GET'))
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'viewer HA direct route and tab, denied HA GET, keyboard to the same VM disks')
    return
  }
  if (cluster && process.argv.includes('--ha-ram-phase')) {
    const key = 'vms/vm0/ha'
    const main = page.locator('main')
    const notice = main.getByRole('region', { name: 'RAM activation' })
    const refresh = button('Refresh HA')
    const generic = 'HA writer transition or activation uncertain. Verify both hosts and storage ownership before retrying.'
    const before = 'RAM recovery stopped before resume. Verify writer ownership.'
    const sent = 'RAM resume may have reached the target. Check the target before retrying.'
    const base = { ...policy, mode: 'ram_mirror', activation_review: true, recovery_needs_review: true,
      missing_evidence: [], ram_mirror: { ...policy.ram_mirror, missing_evidence: [] } }
    overrides.set(key, [{ ...base, ram_review_phase: 'before_resume', blockers: [generic, before] }])
    await page.addInitScript(() => Object.defineProperty(navigator, 'language', { configurable: true, value: 'de-DE' }))
    await visit('/vms/vm0?tab=ha')
    async function check(message) {
      await notice.getByText(message).waitFor()
      assert.equal(await notice.getByRole('alert').count(), 1)
      for (const raw of [generic, before, sent]) assert.equal(await main.getByText(raw, { exact: true }).count(), 0)
      assert.equal(await button('Power On').count(), 0)
      assert(await button('Save policy').isDisabled())
      assert(await main.getByLabel('Change policy').isDisabled())
      await checkWidth(page)
    }
    await check(/vor dem Fortsetzen.*CoreSAN-Schreibrechte/)
    for (const [phase, language, message] of [
      ['activation_sent', 'de-DE', /Versandphase.*Weder Zustellung.*ACK.*beiden Hosts/],
      ['before_resume', 'en-US', /before the VM resumed.*exclusive CoreSAN write access/],
      ['activation_sent', 'en-US', /send phase.*neither delivery nor acknowledgement.*both hosts/],
      ['future', 'en-US', /Activation is uncertain/],
    ]) {
      await page.evaluate(value => { Object.defineProperty(navigator, 'language', { configurable: true, value }) }, language)
      overrides.set(key, [{ ...base, ram_review_phase: phase, blockers: [generic, phase === 'before_resume' ? before : sent] }])
      await refresh.press('Enter')
      await check(message)
      assert(await refresh.evaluate(el => el === document.activeElement))
    }
    // A partial response may contain only one journal blocker. A conflicting
    // phase must not replace the warning with a specific claim about resume.
    for (const partial of [
      { activation_review: undefined, recovery_needs_review: false, blockers: [before] },
      { activation_review: false, recovery_needs_review: false, blockers: [sent] },
      { ram_review_phase: 'before_resume', blockers: [sent] },
      { ram_review_phase: 'activation_sent', blockers: [before, sent] },
    ]) {
      const previous = await notice.elementHandle()
      overrides.set(key, [{ ...base, ...partial }])
      await refresh.press('Enter')
      await previous.waitForElementState('hidden')
      await check(/Check both hosts.*exclusive CoreSAN write access/)
      assert.equal(await notice.getByText(/before the VM resumed|send phase|ACK/).count(), 0)
      assert(await refresh.evaluate(el => el === document.activeElement))
    }
    await page.evaluate(() => { Object.defineProperty(navigator, 'language', { configurable: true, value: 'de-DE' }) })
    overrides.set(key, [{ ...base, activation_review: false, recovery_needs_review: false,
      ram_review_phase: 'activation_sent', blockers: [] }])
    await refresh.press('Enter')
    await check(/beiden Hosts.*CoreSAN-Schreibrechte/)
    assert.equal(await notice.getByText(/Versandphase|Fortsetzen|ACK/).count(), 0)
    overrides.set(key, [{ ...base, vm_id: 'vm1', ram_review_phase: 'activation_sent' }])
    await refresh.press('Enter')
    await main.getByText(/Cannot read HA policy/).waitFor()
    assert.equal(await notice.count(), 0)
    assert.equal(await button('Power On').count(), 0)
    await main.getByRole('link', { name: 'Recent VM tasks' }).press('Enter')
    await page.waitForURL(origin + '/operations/tasks?vm=vm0')
    assert(protectionRequests.every(([, path, method]) => path === key && method === 'GET'))
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'HA RAM review phases in German and English, neutral unknown, foreign VM ignored')
    return
  }
  if (cluster && process.argv.includes('--ha-task-links')) {
    const main = page.locator('main')
    const de = width !== 390
    await page.addInitScript(value => Object.defineProperty(navigator, 'language', { value }), de ? 'de-DE' : 'en-US')
    const twins = ['vm0', 'vm1'].map(id => ({ ...vms[0], id }))
    overrides.set('vms', [twins])
    overrides.set('tasks', [twins.map((vm, i) => ({ ...datasets.tasks[0], id: 'job-' + i, target_id: vm.id,
      task_type: i ? 'vm.ha_restore' : 'vm.ha_restart', status: 'completed' }))])
    for (const vm of twins) {
      overrides.set('vms/' + vm.id, [{ vm, config: { ...vm, disk_images: ['/vmm/san/archive/' + vm.id + '.raw'] } }])
      overrides.set('vms/' + vm.id + '/ha', [{ ...policy, vm_id: vm.id, recovery_needs_review: true,
        activation_review: true, missing_evidence: [], ram_mirror: { ...policy.ram_mirror, missing_evidence: [] } }])
    }
    await visit('/operations/tasks')
    for (const review of [false, true]) for (const { id } of twins) {
      const link = await taskHaLink(page, id, review)
      const vmLink = main.getByRole('link', { name: 'VM · ' + id, exact: true })
      await vmLink.focus()
      await page.keyboard.press('Tab')
      await link.and(page.locator(':focus')).waitFor()
      assert.equal(await link.getAttribute('lang'), de ? 'de' : 'en')
      assert.equal(await link.getAttribute('href'), '/vms/' + id + '?tab=ha')
      await checkWidth(page)
      await page.keyboard.press('Enter')
      await page.waitForURL(origin + '/vms/' + id + '?tab=ha')
      await main.locator('#ha-heading:focus').waitFor()
      await main.getByText('VM ID · ' + id, { exact: true }).waitFor()
      await main.getByRole('region', { name: 'RAM activation' }).getByRole('alert').waitFor()
      await page.goBack()
      await page.waitForURL(origin + '/operations/tasks')
      await (await taskHaLink(page, id, true)).waitFor()
    }
    role = 'viewer'
    await visit('/operations/tasks')
    await main.getByTitle('job-0').waitFor()
    assert.equal(await main.locator('a[href$="?tab=ha"]').count(), 0)
    assert.deepEqual(protectionRequests.map(([, path, method]) => [path, method]),
      ['vm0', 'vm1', 'vm0', 'vm1'].map(id => ['vms/' + id + '/ha', 'GET']))
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'HA task links identify same-name VMs, preserve keyboard targets and respect viewer access')
    return
  }
  if (cluster && process.argv.includes('--ha-task-switch')) {
    const main = page.locator('main')
    const current = main.getByRole('region', { name: 'Current HA check' })
    const tasks = datasets.tasks.slice(0, 2).map(task => ({ ...task, task_type: 'vm.ha_restore', status: 'completed', error: null }))
    overrides.set('tasks', [tasks])
    for (const task of tasks) overrides.set('tasks/' + task.id, [task])
    const selected = (vm_id, host_id, review) => ({ ...policy, vm_id, recovery_needs_review: review,
      missing_evidence: [{ code: 'atomic_activation', role: 'target', host_id }] })
    let release, finished
    const delayed = new Promise(resolve => { release = resolve })
    const settled = new Promise(resolve => { finished = resolve })
    await page.route(origin + '/api/vms/vm0/ha', async route => {
      if (route.request().method() !== 'GET') return route.fallback()
      await delayed
      try { await route.fulfill({ json: selected('vm0', 'h1', false) }) }
      finally { finished() }
    })
    overrides.set('vms/vm1', [{ vm: vms[1], config: { ...vms[1], disk_images: ['/vmm/san/archive/gateway.raw'] } }])
    overrides.set('vms/vm1/ha', [selected('vm1', 'h0', true)])
    const loading = page.waitForRequest(origin + '/api/vms/vm0/ha')
    await visit('/operations/tasks?id=0')
    await loading
    await current.getByText('Current destination · Checking…').waitFor()
    await button('Show all recent tasks').press('Enter')
    await main.locator('a[href="/operations/tasks?id=1"]').press('Enter')
    await page.waitForURL(origin + '/operations/tasks?id=1')
    const known = current.getByText('Current destination · berlin-01 (h0)')
    await known.waitFor()
    await current.getByRole('alert').filter({ hasText: /Activation is uncertain/ }).waitFor()
    release()
    await settled
    await checkWidth(page)
    await known.waitFor()
    assert.equal(await current.getByText(/berlin-02/).count(), 0)
    await button('Show all recent tasks').press('Enter')
    const review = await taskHaLink(page, 'vm1', true)
    await review.waitFor()
    assert.equal(await review.getAttribute('href'), '/vms/vm1?tab=ha')
    await review.press('Enter')
    await page.waitForURL(origin + '/vms/vm1?tab=ha')
    await main.locator('#ha-heading:focus').waitFor()
    await main.getByText(/Activation is uncertain/).waitFor()
    assert(protectionRequests.every(([, , method]) => method === 'GET'))
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'late first HA read cannot replace second VM destination or remove its hold')
    return
  }
  if (cluster && (process.argv.includes('--ha-activation') || process.argv.includes('--ha-activation-compat'))) {
    const compat = process.argv.includes('--ha-activation-compat')
    const warning = compat ? /Die Aktivierung ist ungeklärt/ : /Activation is uncertain/
    await page.addInitScript(language => Object.defineProperty(navigator, 'language', { value: language }),
      compat ? 'de-DE' : 'en-US')
    const key = 'vms/vm0/ha'
    const main = page.locator('main')
    const restart = main.getByRole('region', { name: 'Previous HA restart' })
    const activation = main.getByRole('region', { name: 'RAM activation' })
    function status(reserved, uncertain) {
      const gaps = reserved ? [{ role: 'cluster', code: 'unresolved_restart_reservation' }] : []
      const blockers = []
      if (reserved) blockers.push('Restart reservation unresolved. Verify the activation and storage ownership before retrying.')
      // Both reasons use the short release wording. Activation alone is boolean-only.
      if (uncertain && !compat) blockers.push('HA writer transition or activation uncertain. Verify both hosts and storage ownership before retrying.')
      if (uncertain && compat && reserved) blockers.push('HA activation uncertain. Verify both hosts and storage ownership before retrying.')
      const signal = compat && !(reserved && uncertain) ? { activation_review: uncertain } : {}
      overrides.set(key, [{ ...policy, ...signal, recovery_needs_review: true, blockers, missing_evidence: gaps,
        ram_mirror: { ...policy.ram_mirror, missing_evidence: gaps } }])
    }
    async function check(reserved, uncertain) {
      if (reserved) await restart.waitFor()
      if (uncertain) await activation.waitFor()
      assert.equal(await restart.count(), Number(reserved))
      assert.equal(await activation.count(), Number(uncertain))
      assert.equal(await main.getByText(warning).count(), Number(uncertain))
      assert.equal(await main.getByText(/before retrying|unresolved_restart_reservation/).count(), 0)
      assert.equal(await button('Power On').count(), 0)
      await checkWidth(page)
    }
    status(true, true)
    await visit('/vms/vm0?tab=ha')
    await check(true, true)
    for (const [reserved, uncertain] of [[false, true], [true, false]]) {
      status(reserved, uncertain)
      const previous = await (reserved ? activation : restart).elementHandle()
      await button('Refresh HA').press('Enter')
      await previous.waitForElementState('hidden')
      await check(reserved, uncertain)
    }
    const task = { ...datasets.tasks[0], task_type: 'vm.ha_restore', status: 'needs_review', progress_pct: 100,
      details_json: JSON.stringify({ source_host: 'h0', target_host: 'h1', missing_evidence_at_selection: [] }) }
    overrides.set('tasks', [[task]])
    overrides.set('tasks/0', [task])
    status(true, true)
    await main.getByRole('link', { name: 'Recent VM tasks' }).press('Enter')
    await main.locator('a[href="/operations/tasks?id=0"]').press('Enter')
    await main.getByRole('region', { name: 'Current HA check' }).waitFor()
    await check(true, true)
    status(true, false)
    await activation.waitFor({ state: 'hidden' })
    await check(true, false)
    status(false, true)
    await check(false, true)
    assert(protectionRequests.every(([, path, method]) => path === key && method === 'GET'))
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, compat ? 'release and boolean only' : 'legacy writer transition', 'independent HA restart and RAM activation blockers in policy and destination checks')
    return
  }
  if (cluster && process.argv.includes('--ha-restart')) {
    await page.addInitScript(value => Object.defineProperty(navigator, 'language', { value }), width === 390 ? 'en-US' : 'de-DE')
    const main = page.locator('main')
    const key = 'vms/vm0/ha'
    const restart = { code: 'unresolved_restart_reservation', role: 'cluster' }
    const close = { code: 'verify_coresan_flush_and_close', role: 'source', host_id: 'h0' }
    const reason = 'Restart reservation unresolved. Verify the activation and storage ownership before retrying.'
    const report = gaps => ({ ...policy, recovery_needs_review: true, missing_evidence: gaps,
      blockers: gaps.includes(restart) ? [reason] : [], ram_mirror: { ...policy.ram_mirror, missing_evidence: gaps } })
    overrides.set(key, [report([restart, close])])
    const task = { ...datasets.tasks[0], task_type: 'vm.ha_restart', status: 'completed', progress_pct: 100,
      details_json: JSON.stringify({ source_host: 'h0', target_host: 'h1', missing_evidence_at_selection: [] }) }
    overrides.set('tasks', [[task]])
    overrides.set('tasks/0', [task])
    const notice = main.getByRole('region', { name: 'Previous HA restart' })
    const handover = main.getByRole('region', { name: 'CoreSAN handover' })
    async function checkNotice() {
      await notice.getByRole('alert').filter({ hasText: /Previous HA restart unconfirmed.*Do not start or activate/ }).waitFor()
      await notice.getByText(/each host.*running copy.*exclusive CoreSAN write access/).waitFor()
      assert.equal(await notice.count(), 1)
      assert.equal(await main.getByText(/unresolved_restart_reservation|before retrying/).count(), 0)
      for (const name of ['Power On', 'Cold migrate', 'Save policy']) assert.equal(await button(name).count(), 0)
      await checkWidth(page)
    }
    await visit('/vms/vm0')
    await button('HA policy').press('Enter')
    await handover.waitFor()
    await checkNotice()
    await button('Refresh HA').focus()
    await page.keyboard.press('Tab')
    await main.getByRole('link', { name: 'Recent VM tasks' }).and(page.locator(':focus')).waitFor()
    await page.keyboard.press('Enter')
    await main.getByRole('link', { name: /^HA restart$/i }).press('Enter')
    const current = main.getByRole('region', { name: 'Current HA check' })
    await main.getByText('Recorded destination · h1').waitFor()
    await current.getByText('Current destination · Host unknown').waitFor()
    await current.getByText(/CoreSAN handover unresolved/).waitFor()
    await checkNotice()
    overrides.set(key, [report([restart])])
    await main.getByRole('link', { name: 'VM · vm0', exact: true }).press('Enter')
    await openHold(page, 'both')
    await checkNotice()
    assert.equal(await handover.count(), 0)
    await button('General').press('Enter')
    await openHold(page, 'review')
    await checkNotice()
    overrides.set(key, [report([close])])
    await button('Refresh HA').press('Enter')
    await handover.waitFor()
    assert.equal(await notice.count(), 0)
    await button('General').press('Enter')
    await holdButton(page, 'both')
    assert.equal(await button('Power On').count(), 0)
    assert(protectionRequests.every(([role, path, method]) => role === 'admin' && path === key && method === 'GET'))
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'unconfirmed restart, independent CLOSE, historical target and read-only keyboard navigation')
    return
  }
  if (cluster && (process.argv.includes('--cvg1') || process.argv.includes('--ha-target'))) {
    if (process.argv.includes('--cvg1')) await cvgChecks(page, visit, button, overrides)
    else await haTargetChecks(page, visit, button, overrides)
    assert(protectionRequests.every(([role, , method]) => role === 'admin' && method === 'GET'))
    assert(diagnoses.every(([role, , method]) => role === 'admin' && method === 'GET'))
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    return
  }
  if (cluster && process.argv.includes('--scope')) {
    await clusterIdentityChecks(page, visit, button, overrides)
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    return
  }
  if (process.argv.includes('--vdrs-font') || process.argv.includes('--vdrs') || process.argv.includes('--vdrs-switch')) {
    await allocationChecks(page, visit, button, overrides, gpuPath, gpuKey)
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    return
  }
  if (process.argv.includes('--vgpu-mixed') || process.argv.includes('--vgpu-ambiguous') || process.argv.includes('--vgpu') || process.argv.includes('--vgpu-units') || process.argv.includes('--vgpu-rows')) {
    await vgpuChecks(page, visit, button, overrides, gpuPath, gpuKey)
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    return
  }
  if (cluster && process.argv.includes('--firmware')) {
    await firmwareChecks(page, visit, button, overrides)
    assert(protectionRequests.every(([role, , method]) => role === 'admin' && method === 'GET'))
    assert(diagnoses.every(([role, , method]) => role === 'admin' && method === 'GET'))
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    return
  }
  if (cluster && (process.argv.includes('--disk-fields') || process.argv.includes('--disk-conflict') || !process.argv.slice(2).length)) {
    await diskConflictChecks(page, visit, button, overrides, storagePosts)
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    if (process.argv.includes('--disk-fields') || process.argv.includes('--disk-conflict')) return
  }
  if (cluster && process.argv.includes('--migration') && process.argv.includes('--disk-link')) {
    role = 'operator'
    await migrationChecks(page, visit, button, overrides)
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(width, 'direct migration diagnosis to read-only disk list')
    return
  }
  if (cluster && process.argv.includes('--close')) {
    await closeChecks(page, visit, button, overrides)
    role = 'operator'
    await migrationChecks(page, visit, button, overrides)
    assert(protectionRequests.every(([role, , method]) => role === 'admin' && method === 'GET'))
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    console.log(width, 'HA close hold, keyboard transition, stop checkpoint and legacy data')
    return
  }
  if (cluster && (process.argv.includes('--power') || !process.argv.slice(2).length)) {
    await managedStartChecks(page, visit, button, overrides, storagePosts)
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    if (process.argv.includes('--power')) return
  }
  if (cluster && (process.argv.includes('--storage') || !process.argv.slice(2).length)) {
    await storageChecks(page, visit, button, overrides, storagePosts, value => { role = value })
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    if (process.argv.includes('--storage')) return
  }
  if (cluster && (process.argv.includes('--migration') || !process.argv.slice(2).length)) {
    role = 'operator'
    await migrationPolling(page, visit, button, overrides)
    if (width === 320) await migrationChecks(page, visit, button, overrides)
    role = 'admin'
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    if (width === 320 && process.argv.includes('--migration')) return
  }
  if (cluster && (process.argv.includes('--ha') || !process.argv.slice(2).length)) {
    const before = diagnoses.length
    const priorHA = protectionRequests.length
    await closeChecks(page, visit, button, overrides)
    assert(protectionRequests.splice(priorHA).every(([role, key, method]) =>
      role === 'admin' && key === 'vms/vm0/ha' && method === 'GET'))
    assert(diagnoses.splice(before).every(([role, key, method]) =>
      role === 'admin' && key === 'vms/vm0/migration/status' && method === 'GET'))
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    if (width === 320 && process.argv.slice(2).length) return
  }
  if (width === 320) {
    if (!process.argv.includes('--gpu')) await mobileChecks(page, visit, button, overrides, cluster)
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    if (!process.argv.includes('--mobile')) await gpuChecks()
    return
  }
  if (!['--migration', '--setup', '--ha'].some(arg => process.argv.includes(arg))) {
    role = 'viewer'
    await linkChecks(page, visit, button, overrides, cluster)
    role = 'admin'
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    if (process.argv.includes('--links')) return
  }
  if (cluster && !process.argv.includes('--migration') && !process.argv.includes('--setup')) {
    await protectionChecks(page, visit, button, overrides, protectionRequests, value => { role = value })
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    if (process.argv.includes('--ha')) return
  }
  if (cluster && !process.argv.includes('--migration')) {
    await setupChecks(page, visit, button, overrides, setupResponses, setupPosts)
    assert.deepEqual(setupResponses, [])
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    if (process.argv.includes('--setup')) return
  }
  if (cluster) {
    role = 'operator'
    reviewAfterStart = await migrationChecks(page, visit, button, overrides)
    role = 'viewer'
    await visit('/vms/vm0')
    await page.locator('main h1').waitFor()
    assert.equal(await button('Migration diagnosis').count(), 0)
    await visit('/operations/tasks?id=older-task')
    await page.getByText('Task ID older-task').waitFor()
    assert.equal(await button('Refresh diagnosis').count(), 0)
    assert(diagnoses.length > 0 && diagnoses.every(([role, key, method]) =>
      role === 'operator' && key === 'vms/vm0/migration/status' && method === 'GET'))
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    role = 'admin'
    if (process.argv.includes('--migration')) return
  }

  async function gpuChecks() {
    const gpu = {
      model: 'NVIDIA GeForce RTX 5090', bdf: '0000:01:00.0', vendor: '10de', device: '2b85',
      driver: 'nvidia', vram_bytes: 32 * GiB, profiles: [], iommu_group: 0,
      group_members: ['0000:01:00.0', '0000:01:00.1'], exclusive_blockers: ['DriverNotVfioPci', 'GroupNotExclusive'],
    }
    overrides.set(gpuKey, [{ devices: [gpu] }])
    await visit(gpuPath)
    await button('GPU diagnostics').press('Enter')
  await buttonDetails(page)
    await page.getByRole('heading', { name: /RTX 5090 · 0000:01:00/ }).waitFor()
    await page.getByText('No manufacturer profiles reported.').waitFor()
    await page.getByText(/independently of manufacturer profiles.*performance is not guaranteed|unabhängig von Herstellerprofilen.*nicht garantiert/).waitFor()
    await page.getByText(/not bound to the vfio-pci/).waitFor()
    await page.getByRole('region', { name: /vGPU allocation|vGPU-Zuteilung/ }).getByRole('alert').waitFor()
    assert.deepEqual(gpuRequests, [[gpuKey, 'GET'], [gpuKey + '/' + encodeURIComponent(gpu.bdf) + '/allocation', 'GET']])
    const compute = page.getByLabel('GPU time (%)')
    const memory = page.getByLabel('VRAM', { exact: true })
    const unit = page.getByLabel('VRAM unit')
    const check = button('Check profile budget')
    const blocker = page.getByText('A compute share cannot be guaranteed.')
    async function checkBudget(percent, bytes, profile = '') {
      const request = page.waitForRequest(req => req.method() === 'POST' && req.url().endsWith(gpuKey + '/check'))
      await check.press('Enter')
      assert.deepEqual((await request).postDataJSON(), {
        mode: 'shared', bdf: gpu.bdf, profile, compute_percent: percent, vram_bytes: bytes,
      })
      await blocker.waitFor()
      await checkWidth(page)
    }

    assert(await check.isDisabled())
    await memory.fill('4')
    assert(await check.isDisabled())
    for (const invalid of ['0', '101', '1.5', '-5', 'abc']) {
      await compute.fill(invalid)
      await page.getByText(/Enter a whole GPU percentage/).waitFor()
      assert(await check.isDisabled())
    }
    await compute.fill('20')
    for (const invalid of ['0', '-2', 'NaN', '1e100', '32.1']) {
      await memory.fill(invalid)
      await page.getByText(invalid === '32.1' ? /exceeds the total VRAM/ : /Enter a positive VRAM/).waitFor()
      assert(await check.isDisabled())
    }
    assert.equal(gpuRequests.filter(([, method]) => method === 'POST').length, 0)
    await memory.fill('4')
    await checkBudget(20, 4 * GiB)
    await page.getByText(/No manufacturer profile is available for this check/).waitFor()
    await compute.fill('37')
    assert.equal(await blocker.count(), 0)
    assert.equal(await memory.inputValue(), '4')
    await checkBudget(37, 4 * GiB)
    await memory.fill('2,5')
    assert.equal(await blocker.count(), 0)
    assert.equal(await compute.inputValue(), '37')
    await checkBudget(37, 2.5 * GiB)
    await unit.selectOption('MiB')
    assert.equal(await blocker.count(), 0)
    await compute.fill('75')
    await memory.fill('1536')
    await checkBudget(75, 1536 * 1024 ** 2)
    overrides.set(gpuKey + '/check', [{ error: 'ProfilesUnreadable' }, 503])
    await check.press('Enter')
    const failure = page.getByText(/Check failed.*could not read manufacturer profiles/)
    await failure.waitFor()
    assert.equal(await blocker.count(), 0)
    await memory.fill('')
    assert.equal(await failure.count(), 0)
    assert(await check.isDisabled())

    const profiles = ['A', 'B'].map(id => ({ id, name: null, available_instances: null }))
    overrides.set(gpuKey, [{ devices: [{ ...gpu, model: 'Test GPU', profiles, vram_bytes: null }] }])
    overrides.set(gpuKey + '/check', [{ blockers: ['ComputeGuaranteeMissing'] }])
    await button('Refresh GPUs').click()
    const profile = page.getByLabel('Hardware profile')
    await profile.waitFor()
    await compute.fill('100')
    await memory.fill('8')
    await checkBudget(100, 8 * GiB, 'A')
    await profile.selectOption('B')
    assert.equal(await blocker.count(), 0)
    await checkBudget(100, 8 * GiB, 'B')
    overrides.set(gpuKey, [{}, 503])
    await button('Refresh GPUs').click()
    await page.getByText(/Cannot read GPU inventory/).waitFor()
    overrides.set(gpuKey, [{ devices: [] }])
    await button('Refresh GPUs').click()
    await page.getByText(/No GPU devices/).waitFor()
    assert.deepEqual(writes, [])
    assert.deepEqual(errors, [])
    console.log(mode, 'RTX 5090 profile check, retry and empty inventory')
  }

  const routes = ['/', '/machines/list', '/vms/vm0', '/storage/overview', '/vms/create']
  if (cluster) routes.push('/cluster/hosts', '/cluster/hosts/h0', '/cluster/datastores', '/operations/tasks', '/cluster/detail/c1', '/cluster/setup')
  for (const path of routes) {
    await visit(path)
    await page.locator('main h1').waitFor()
    if (path === '/machines/list') await page.getByLabel('Resource group').waitFor()
    if (path === '/storage/overview') await page.locator('main').getByText('Local pool').waitFor()
    await page.evaluate(() => document.fonts.ready.then(() => undefined))
    const overflow = await page.locator('main').evaluate(el => Math.max(el.scrollWidth - el.clientWidth, document.body.scrollWidth - innerWidth))
    assert(overflow <= 1, `${mode} ${width} ${path} overflow ${overflow}px`)
    assert.deepEqual(errors, [])
    console.log(mode, width, path)
    if (path === '/machines/list') {
      const search = page.getByLabel('Search virtual machines')
      const expectRows = async expected => {
        await page.waitForFunction(count => document.querySelectorAll('main .inventory tbody tr').length === count, expected)
        assert.equal(await page.locator('main .inventory tbody tr').count(), expected)
      }
      await search.fill('billing')
      await expectRows(1)
      await page.getByTitle('Delete VM').click()
      await button('Cancel').click()
      await search.fill('')
      await page.getByLabel('Filter virtual machines by status').selectOption('running')
      await expectRows(4)
      await page.getByLabel('Resource group').selectOption('1')
      // The URL and the inventory update in a React Router transition.
      await page.waitForURL('**/machines/list?rg=1')
      await expectRows(2)
      assert.deepEqual(await page.locator('main .inventory td:first-child a').allTextContents(), ['build-runner', 'mail'])
    }
  }

  if (width >= 1024) {
    await page.evaluate(() => localStorage.setItem('vmm_ui', JSON.stringify({ theme: 'light' })))
    gpuRequests.length = 0
    for (role of ['operator', 'viewer']) {
      await visit(gpuPath)
      await page.locator('main h1').waitFor()
      assert.equal(await button('GPU diagnostics').count(), 0)
      assert.deepEqual(gpuRequests, [])
      await visit('/machines/list')
      await page.locator('tbody tr').first().waitFor()
      assert.equal(await page.getByTitle('Delete VM').count(), role === 'viewer' ? 0 : 2)
      if (cluster) {
        await visit('/cluster/hosts')
        await page.locator('tbody tr').first().waitFor()
        assert.equal(await button('Add Host').count(), 0)
        await visit('/vms/vm0')
        await page.locator('main h1').waitFor()
        assert.equal(await button('HA policy').count(), 0)
      }
    }
    assert.deepEqual(errors, [])
    return
  }

  await navigationChecks(page, button)
  if (cluster) {
    await button('Open navigation').click()
    await expandClusterInventory(page)
    await page.locator('aside').getByTitle('berlin-01', { exact: true }).click()
    await page.waitForURL('**/cluster/hosts/h0')
    await visit('/cluster/setup')
    await button('Next').click()
    await page.getByRole('alert').waitFor()
    await page.getByLabel('Cluster name').fill('Test cluster')
    await button('Next').click()
    await button('Next').click()
    await button('Create cluster').waitFor()
    await button('Back').click()
    await button('Cancel').click()
  }

  await visit('/vms/create')
  await button('Next').click()
  await page.getByText('Enter a machine name.').waitFor()
  await page.getByLabel('Machine Name').fill('test-machine')
  if (cluster) await page.getByLabel('Cluster', { exact: true }).selectOption('c1')
  await button('Next').click()
  await page.getByLabel('CPU Cores').fill('33')
  await button('Next').click()
  await page.getByText('Choose 1 to 32 CPU cores.').waitFor()
  await page.getByLabel('CPU Cores').fill('2')
  await button('Back').click()
  await button('Expert mode').click()
  assert.equal(await page.getByLabel('Machine Name').inputValue(), 'test-machine')
  await button('Guided setup').click()
  for (let i = 0; i < 4; i++) await button('Next').click()
  await button('Create machine').waitFor()
  await button('Cancel').click()
  assert.deepEqual(writes, [])

  await visit('/vms/vm0')
  await button('Power On').click()
  await page.getByText(/Test action denied/).waitFor()
  if (cluster) {
    await button('HA policy').click()
    await page.getByLabel('Change policy').selectOption('restart')
    await button('Save policy').click()
    await page.getByText('Disk inventory missing').waitFor()
    await button('General').press('Enter')
    await button('Cold migrate').click()
    const target = page.getByLabel('Destination host')
    await target.selectOption('h1')
    assert.equal(await target.locator('option[value="h0"]').count(), 0)
    await button('Next').click()
    assert(await button('Start cold migration').isDisabled())
    await button('Back').click()
    await button('Expert mode').click()
    await page.keyboard.press('Escape')
    await page.getByRole('dialog').waitFor({ state: 'hidden' })
    await button('Cold migrate').click()
    await target.selectOption('h1')
    await button('Next').click()
    await page.getByRole('checkbox').check()
    await button('Start cold migration').click()
    const task = page.getByRole('link', { name: 'View task' })
    await task.waitFor()
    assert.equal(await task.getAttribute('href'), '/operations/tasks?id=older-task')
    assert.equal(writes.filter(key => key === 'vms/vm0/migrate').length, 1)
    await task.press('Enter')
    await page.getByText(/Check the source and destination/).waitFor()
    await visit('/operations/tasks?id=missing')
    await page.getByText(/Task not found/).waitFor()
    failTasks = true
    await visit('/operations/tasks')
    await page.getByText(/Cannot load tasks/).waitFor()
    failTasks = false
    await page.getByText('Host offline').waitFor()
  }
  empty = true
  await visit('/machines/list')
  await page.locator('main .inventory p').waitFor()
  empty = false
  assert.deepEqual(errors, [])
}

async function linkChecks(page, visit, button, overrides, cluster) {
  const hostPath = '/cluster/hosts/h1'
  const taskPath = '/operations/tasks?id=0'
  const main = page.locator('main')
  if (!cluster) {
    const unexpected = []
    const capture = req => {
      if (/\/api\/(hosts|tasks)(\/|\?|$)/.test(req.url())) unexpected.push(req.url())
    }
    page.on('request', capture)
    for (const path of [hostPath, taskPath]) {
      await visit(path)
      await page.reload()
      await main.getByText(/Open this link on the cluster controller/).waitFor()
      await main.getByRole('link', { name: 'Return to local overview' }).press('Enter')
      await main.getByRole('heading', { name: 'Overview', exact: true }).waitFor()
      await page.goBack()
      await main.getByText(/Open this link on the cluster controller/).waitFor()
      await checkWidth(page)
    }
    page.off('request', capture)
    assert.deepEqual(unexpected, [])
    return
  }

  async function checkCopy(kind, path) {
    const copy = button('Copy ' + kind + ' link')
    // Test only the disposable page. Do not touch the system clipboard.
    await page.evaluate(() => Object.defineProperty(navigator, 'clipboard', { configurable: true, value: {
      writeText: async url => { window.copiedPortalUrl = url },
    } }))
    await copy.press('Enter')
    await main.getByText('Link copied.').waitFor()
    assert.equal(await page.evaluate(() => window.copiedPortalUrl), origin + path)
    await page.evaluate(() => Object.defineProperty(navigator, 'clipboard', { value: undefined }))
    await copy.press('Enter')
    const field = page.getByLabel(kind + ' link', { exact: true })
    await field.waitFor()
    await page.keyboard.press('Tab')
    assert(await field.evaluate(el => el === document.activeElement && el.selectionEnd - el.selectionStart === el.value.length))
    assert.equal(await field.inputValue(), origin + path)
    await checkWidth(page)
  }

  await visit('/cluster/hosts')
  await main.locator('a[href="' + hostPath + '"]').press('Enter')
  await page.waitForURL(origin + hostPath)
  await page.reload()
  const heading = main.getByRole('heading', { name: 'berlin-02', exact: true })
  await heading.waitFor()
  assert.equal(await button('Enter Maintenance').count(), 0)
  await checkCopy('host', hostPath)
  await button('Back to hosts').press('Enter')
  await page.waitForURL(origin + '/cluster/hosts')
  await page.goBack()
  await heading.waitFor()
  await page.goBack()
  await main.getByRole('heading', { name: 'Hosts', exact: true }).waitFor()
  await page.goForward()
  await heading.waitFor()
  overrides.set('hosts', [[]])
  await page.reload()
  await main.getByText(/Host not found/).waitFor()
  assert.equal(await button('Copy host link').count(), 0)
  overrides.set('hosts', [{}, 403])
  await page.reload()
  await main.getByText(/permission to view this host/).waitFor()
  assert.equal(await heading.count(), 0)
  overrides.delete('hosts')

  await visit('/operations/tasks')
  await main.locator('a[href="' + taskPath + '"]').press('Enter')
  await page.waitForURL(origin + taskPath)
  await page.reload()
  await main.getByText('Task ID 0').waitFor()
  await checkCopy('task', taskPath)
  await button('Show all recent tasks').press('Enter')
  await main.getByText(/Latest 50 tasks/).waitFor()
  await page.goBack()
  await main.getByText('Task ID 0').waitFor()
  await page.goBack()
  await main.getByText(/Latest 50 tasks/).waitFor()
  await page.goForward()
  await main.getByText('Task ID 0').waitFor()
  overrides.set('tasks/0', [{}, 403])
  await page.reload()
  await main.getByText(await page.evaluate(() => navigator.language.startsWith('de'))
    ? 'Sie dürfen diese Aufgabe nicht ansehen.' : 'You do not have permission to view this task.', { exact: true }).waitFor()
  assert.equal(await button('Copy task link').count(), 0)
  overrides.set('tasks/0', [{}, 404])
  await page.reload()
  await main.getByText(/Task not found/).waitFor()
  assert.equal(await main.getByText('Task ID 0').count(), 0)
  overrides.delete('tasks/0')
  console.log(page.viewportSize().width, 'host and task links, copy, reload, history, 403 and deleted objects')
}

async function navigationChecks(page, button) {
  await button('Open navigation').focus()
  await page.keyboard.press('Enter')
  await button('Close navigation').waitFor()
  await page.keyboard.press('Escape')
  await button('Close navigation').waitFor({ state: 'hidden' })
  await page.waitForFunction(() => document.activeElement === document.querySelector('header button[aria-label="Open navigation"]'))
}

async function clusterIdentityChecks(page, visit, button, overrides) {
  const groups = [{ id: 'c1', name: 'Berlin' }, { id: 'c2', name: 'Berlin' }]
  const volume = { id: datasets['storage/datastores'][0].mount_source.slice('coresan://'.length), name: 'archive',
    status: 'online', total_bytes: 64 * GiB, free_bytes: 40 * GiB, ftt: 0, backend_count: 1, local_raid: 'stripe' }
  const main = page.locator('main')
  const selected = 'Cluster · Berlin · c1'
  const choice = page.getByLabel('CoreSAN cluster')
  const disk = 'Select volume archive ' + volume.id
  const scopes = []
  page.on('request', req => {
    const url = new URL(req.url())
    if (url.pathname === '/api/san/volumes') scopes.push(url.searchParams.get('cluster_id'))
  })
  overrides.set('clusters', [groups])
  overrides.set('hosts', [hosts.map(h => ({ ...h, san_node_id: h.id, san_enabled: true }))])
  overrides.set('san/status', [[{ running: true, volumes: [], node_id: 'h0', hostname: 'berlin-01', _host_id: 'h0' }]])
  overrides.set('san/volumes:c1', [[volume]])
  overrides.set('san/volumes:c2', [[]])
  overrides.set('storage/images', [[{ ...datasets['storage/images'][0], pool_id: 'ds1', path: 'billing.raw' }]])
  await visit('/storage/wizard')
  const form = main.locator('form')
  await form.getByRole('combobox', { name: 'Cluster', exact: true }).selectOption({ label: 'Berlin · c1' })
  await form.getByLabel('CoreSAN volume').selectOption(volume.id)
  await form.getByLabel('Datastore name').fill('Archive')
  await form.getByRole('checkbox', { name: /berlin-01/ }).press('Space')
  await button('Review registration').press('Enter')
  await form.getByText(selected).waitFor()
  await button('Back').press('Enter')
  await main.getByRole('link', { name: 'Open CoreSAN to manage volumes' }).press('Enter')
  await button(disk).waitFor()
  assert.equal(await choice.inputValue(), 'c1')
  await button(disk).press('Enter')
  await button('Edit Volume').press('Enter')
  await page.getByRole('dialog').getByText(selected).waitFor()
  await checkWidth(page)
  await page.keyboard.press('Escape')
  await main.getByRole('link', { name: 'billing-db · vm0' }).press('Enter')
  const back = main.getByRole('link', { name: /Return to CoreSAN.*Berlin.*c1/ })
  await back.press('Enter')
  await button('Edit Volume').waitFor()
  assert.equal(await choice.inputValue(), 'c1')
  overrides.set('clusters', [[groups[1]]])
  await button('Refresh CoreSAN').press('Enter')
  await main.getByText(/Cluster c1 is unavailable/).waitFor()
  assert.equal(await choice.inputValue(), '')
  assert.equal(await button('Edit Volume').count(), 0)
  assert(scopes.length && scopes.every(value => value === 'c1'))
  await checkWidth(page)
  overrides.set('clusters', [groups])
  await visit('/vms/create')
  await page.getByLabel('Machine Name').fill('scope')
  const cluster = page.getByLabel('Cluster', { exact: true })
  await cluster.locator('option[value=c1]').waitFor({ state: 'attached' })
  assert.equal(await cluster.inputValue(), '')
  await cluster.selectOption('c1')
  for (let i = 0; i < 3; i++) await button('Next').press('Enter')
  await button('Browse CoreSAN').press('Enter')
  await page.getByRole('dialog').getByText(selected).waitFor()
  await page.keyboard.press('Escape')
  await button('Create SAN Disk').press('Enter')
  await page.getByRole('dialog').getByText(selected).waitFor()
  await checkWidth(page)
  await page.keyboard.press('Escape')
  await button('Next').press('Enter')
  await main.getByText(/Berlin · c1 · Automatic/).waitFor()
  console.log(page.viewportSize().width, 'identical cluster labels, wizard and picker context, removed selection')
}

async function nativeStartChecks(page, visit, button, overrides, posts, cluster) {
  const main = page.locator('main')
  const reason = 'VM start rejected: DeviceUnavailable'
  const rejected = cluster ? [{ error: JSON.stringify({ error: reason }) }, 502] : [{ error: reason }, 500]
  const missing = cluster ? [{ error: 'Connection failed: agent timeout' }, 502] : [{ error: 'VM thread exited before confirming startup' }, 500]
  for (const [path, name] of [['/machines/list', 'Power on billing-db'], ['/vms/vm0', 'Power On']]) {
    await visit(path)
    for (const [response, expected] of [[rejected, /Native start failed.*VM start rejected/], [missing, /Start unconfirmed.*No reliable response/]]) {
      overrides.set('managed-start', response)
      await button(name).press('Enter')
      const alert = main.getByRole('alert').filter({ hasText: expected })
      await alert.waitFor()
      assert(await alert.evaluate(el => el === document.activeElement))
      assert.equal(await main.getByText('starting', { exact: true }).count(), 0)
      if (response === missing) assert.equal(await main.getByText(/Native start failed/).count(), 0)
      await page.keyboard.press('Tab')
      const link = alert.getByRole('link', { name: cluster ? 'Open cluster events' : 'Open VM activity' })
      assert(await link.evaluate(el => el === document.activeElement))
      await checkWidth(page)
      if (response === missing) {
        await page.keyboard.press('Enter')
        await main.getByRole('heading', { name: cluster ? 'Events' : 'VM Activity Log', exact: true }).waitFor()
      }
      assert.deepEqual(posts.splice(0), [['vms/vm0/start', 'POST']])
    }
  }
  console.log(page.viewportSize().width, 'native rejection, missing response, keyboard diagnosis and no retry')
}

async function sanStopChecks(page, visit, button, overrides) {
  const id = datasets['storage/datastores'][0].mount_source.slice('coresan://'.length)
  const volume = { id, name: 'archive', status: 'online', total_bytes: 100 * GiB, free_bytes: 64 * GiB,
    ftt: 0, backend_count: 1, local_raid: 'stripe', chunk_size_bytes: 1048576 }
  overrides.set('san/status', [[{ running: true, volumes: [], node_id: 'node1', hostname: 'berlin-01', quorum_status: 'active', _host_id: 'h0' }]])
  overrides.set('san/volumes:c1', [[volume]])
  overrides.set('san/volumes/' + id + '/browse', [[]])
  await visit('/storage/coresan?cluster_id=c1')
  await button('Select volume archive ' + id).press('Enter')
  await button('Browse').press('Enter')
  const dialog = page.getByRole('dialog')
  await dialog.getByText('No files in this volume').waitFor()

  // Simulate the transport before send(). No PUT leaves this page, and the
  // read-only route handler independently rejects unexpected writes.
  await page.evaluate(() => {
    window.testTransfers = []
    window.XMLHttpRequest = class extends XMLHttpRequest {
      open(method, url, ...rest) {
        this.testUpload = method === 'PUT'
        super.open(method, url, ...rest)
      }
      send(body) {
        if (!this.testUpload) return super.send(body)
        const mock = { name: body.name, aborted: 0, timeout: this.timeout }
        this.mock = mock
        mock.reply = () => {
          Object.defineProperty(this, 'status', { value: 200 })
          this.dispatchEvent(new Event('load'))
        }
        window.testTransfers.push(mock)
      }
      abort() {
        if (!this.mock) return super.abort()
        this.mock.aborted++
        this.dispatchEvent(new Event('abort'))
      }
    }
  })
  const transfers = () => page.evaluate(() => window.testTransfers.map(({ name, aborted, timeout }) => [name, aborted, timeout]))
  const reply = index => page.evaluate(async i => {
    window.testTransfers[i].reply()
    await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))
  }, index)
  const recheck = process.argv.includes('--san-recheck')
  const names = ['one.raw', (recheck ? ' ' : '') + 'archive'.repeat(12) + '.raw', 'three.raw']
  const upload = dialog.locator('input[type=file]')
  const choose = () => upload.setInputFiles(names.map(name => ({ name, mimeType: 'application/octet-stream', buffer: Buffer.from('fixture') })))
  const report = dialog.getByRole('region', { name: 'Upload results' })
  const status = report.getByRole('status')
  const state = (i, label) => report.getByRole('listitem').filter({ hasText: names[i] }).getByText(label, { exact: true }).waitFor()
  const focused = item => item.and(page.locator(':focus')).waitFor()
  const key = value => page.keyboard.press(value)
  if (recheck) {
    const created = 'release-images'
    const posts = []
    const base = '/api/san/volumes/' + id
    await page.route(url => url.origin === origin && url.pathname === base + '/mkdir', route => {
      const req = route.request()
      posts.push([req.method(), new URL(req.url()).search, req.postDataJSON()])
      return route.abort('connectionfailed')
    })
    await button('New Folder').press('Enter')
    const field = dialog.getByLabel('Folder name')
    await focused(field)
    await field.fill(created)
    await key('Enter')
    await dialog.getByRole('alert').filter({ hasText: /unconfirmed/ }).waitFor()
    await focused(field)
    assert(await button('Create').isDisabled())
    await key('Enter')
    await key('Tab')
    await focused(button('Refresh folder'))
    overrides.set('san/volumes/' + id + '/browse', [[{ name: created, is_dir: true }]])
    const reading = page.waitForRequest(req => req.method() === 'GET' && new URL(req.url()).pathname === base + '/browse')
    await key('Enter')
    assert.equal(new URL((await reading).url()).search, '?cluster_id=c1')
    await dialog.getByText(/Folder already listed/).waitFor()
    await focused(field)
    assert.equal(await field.inputValue(), created)
    assert(await button('Create').isDisabled())
    await key('Enter')
    await checkWidth(page)
    await dialog.getByRole('button', { name: 'Cancel' }).press('Enter')
    await focused(button('New Folder'))
    assert.deepEqual(posts, [['POST', '?cluster_id=c1', { path: created }]])

    await key('Tab')
    await focused(upload)
    const chooser = page.waitForEvent('filechooser')
    await key('Enter')
    await (await chooser).setFiles(names.map(name => ({ name, buffer: Buffer.from('fixture'), mimeType: 'application/octet-stream' })))
    await state(0, 'Awaiting confirmation')
    await reply(0)
    const error = report.getByRole('alert')
    await error.waitFor()
    assert((await error.textContent()).includes(JSON.stringify(names[1])))
    assert.match(await error.textContent(), /whitespace.*following files were not sent/)
    await state(0, 'Confirmed')
    await state(1, 'Not sent')
    await state(2, 'Not sent')
    assert.deepEqual(await transfers(), [[names[0], 0, 0]])
    await checkWidth(page)
    console.log(page.viewportSize().width, 'CoreSAN lost mkdir reply, read-only recheck and invalid file name stops queue')
    return
  }
  async function stop() {
    await focused(button('Stop upload'))
    await key('Enter')
    await focused(status)
    await status.filter({ hasText: /Nothing is retried automatically/ }).waitFor()
    assert.equal(await button('Stop upload').count(), 0)
    assert(await upload.isEnabled())
    await checkWidth(page)
  }

  let release
  overrides.set('san/volumes:c1', new Promise(resolve => { release = resolve }))
  const checking = page.waitForRequest(req => new URL(req.url()).pathname === '/api/san/volumes')
  await choose()
  await checking
  await state(0, 'Checking volume · Not sent')
  await focused(status)
  await key('Tab')
  await stop()
  release([[volume]])
  overrides.set('san/volumes:c1', [[volume]])
  await state(0, 'Not sent')
  assert.deepEqual(await transfers(), [])
  await key('Escape')
  await focused(button('Browse'))

  await button('Browse').press('Enter')
  await dialog.getByText('No files in this volume').waitFor()
  await choose()
  await state(0, 'Awaiting confirmation')
  await reply(0)
  await state(0, 'Confirmed')
  await state(1, 'Awaiting confirmation')
  await state(2, 'Not sent')
  await checkWidth(page)
  await key('Escape')
  await stop()
  await state(1, 'Unconfirmed')
  await status.filter({ hasText: /server may have received data/ }).waitFor()
  await reply(1)
  await state(0, 'Confirmed')
  await state(1, 'Unconfirmed')
  await state(2, 'Not sent')
  assert.deepEqual(await transfers(), [[names[0], 0, 0], [names[1], 1, 0]])
  await key('Escape')
  await focused(button('Browse'))
  console.log(page.viewportSize().width, 'CoreSAN stop during verification and pending XHR, late success ignored, no retry')
}

async function sanWriteChecks(page, visit, button, overrides) {
  const id = datasets['storage/datastores'][0].mount_source.slice('coresan://'.length)
  const volume = { id, name: 'archive', status: 'online', total_bytes: 100 * GiB, free_bytes: 64 * GiB,
    ftt: 0, backend_count: 1, local_raid: 'stripe', chunk_size_bytes: 1048576 }
  const base = 'san/volumes/' + id
  const root = base + '/browse'
  overrides.set('san/status', [[{ running: true, volumes: [], node_id: 'node1', hostname: 'berlin-01', quorum_status: 'active', _host_id: 'h0' }]])
  overrides.set('san/volumes:c1', [[volume]])
  overrides.set(root, [[{ name: 'source', is_dir: true }, { name: 'other', is_dir: true }]])
  overrides.set(root + '/source', [[]])
  overrides.set(root + '/other', [[]])
  const calls = []
  let release
  const delayed = new Promise(resolve => { release = resolve })
  await page.route(url => url.origin === origin && url.pathname.startsWith('/api/' + base + '/'), async route => {
    const req = route.request()
    if (!['POST', 'PUT'].includes(req.method())) return route.fallback()
    const url = new URL(req.url())
    calls.push([req.method(), url.pathname.slice(('/api/' + base).length), url.search,
      req.method() === 'POST' ? req.postDataJSON().path : null])
    if (req.method() === 'POST') return route.abort('connectionfailed')
    if (calls.length === 3) {
      await delayed
      return route.fulfill({ status: 502, json: { error: 'Test failure' } })
    }
    return route.fulfill({ json: { success: true } })
  })
  await visit('/storage/coresan?cluster_id=c1')
  await button('Select volume archive ' + id).press('Enter')
  await button('Browse').press('Enter')
  const dialog = page.getByRole('dialog')
  const contents = dialog.getByRole('group', { name: 'Folder contents' })
  const field = dialog.getByLabel('Folder name')
  const focused = item => item.and(page.locator(':focus')).waitFor()
  const enter = item => item.press('Enter')
  const openFolder = async name => {
    await enter(contents.getByRole('button', { name, exact: true }))
    await contents.getByText('Empty directory').waitFor()
    await focused(contents)
  }
  await openFolder('source')
  await enter(button('New Folder'))
  await focused(field)
  await field.fill('old-draft')
  await enter(button('Up'))
  await openFolder('other')
  assert.equal(await field.count(), 0)
  await enter(button('New Folder'))
  await focused(field)
  assert.equal(await field.inputValue(), '')
  const draft = 'directory'.repeat(9)
  await field.fill(draft)
  await page.keyboard.press('Enter')
  await dialog.getByRole('alert').filter({ hasText: /unconfirmed/ }).waitFor()
  assert.equal(await field.inputValue(), draft)
  await checkWidth(page)
  await enter(dialog.getByRole('button', { name: 'Cancel' }))
  await focused(button('New Folder'))
  assert.deepEqual(calls, [['POST', '/mkdir', '?cluster_id=c1', 'other/' + draft]])
  await enter(button('Up'))
  await openFolder('source')
  const names = ['one.raw', 'nightly'.repeat(13) + ' two.raw', 'three.raw']
  const upload = dialog.locator('input[type=file]')
  await upload.setInputFiles(names.map(name => ({ name, mimeType: 'application/octet-stream', buffer: Buffer.from('fixture') })))
  const report = dialog.getByRole('region', { name: 'Upload results' })
  const row = i => report.getByRole('listitem').filter({ hasText: '/source/' + names[i] })
  await row(1).getByText('Awaiting confirmation').waitFor()
  await row(0).getByText('Confirmed', { exact: true }).waitFor()
  await row(2).getByText('Not sent').waitFor()
  await checkWidth(page)
  await enter(button('Up'))
  await openFolder('other')
  release()
  await row(1).getByText('Unconfirmed').waitFor()
  await row(2).getByText('Not sent').waitFor()
  await report.getByRole('status').filter({ hasText: /Nothing is retried/ }).waitFor()
  await checkWidth(page)
  assert.equal(await upload.inputValue(), '')
  assert.deepEqual(calls.slice(1), names.slice(0, 2).map(name =>
    ['PUT', '/files/' + encodeURIComponent('source/' + name), '?cluster_id=c1', null]))
  console.log(page.viewportSize().width, 'CoreSAN draft isolation, unconfirmed mkdir, mocked XHR and unsent queue')
}

async function sanDeleteChecks(page, visit, button, overrides) {
  const id = datasets['storage/datastores'][0].mount_source.slice('coresan://'.length)
  const volume = { id, name: 'archive', status: 'online', total_bytes: 100 * GiB, free_bytes: 64 * GiB,
    ftt: 0, backend_count: 1, local_raid: 'stripe', chunk_size_bytes: 1048576 }
  const first = 'backup-A'
  const second = 'backup-B'
  const name = 'nightly'.repeat(10) + ' #2.raw'
  const file = { name, is_dir: false, size_bytes: GiB, updated_at: '2026-03-16T13:20:00Z' }
  const root = 'san/volumes/' + id + '/browse'
  overrides.set('san/status', [[{ running: true, volumes: [], node_id: 'node1', hostname: 'berlin-01', quorum_status: 'active', _host_id: 'h0' }]])
  overrides.set('san/volumes:c1', [[volume]])
  overrides.set(root, [[first, second].map(folder => ({ name: folder, is_dir: true }))])
  overrides.set(root + '/' + first, [[file]])
  overrides.set(root + '/' + second, [[file]])
  await visit('/storage/coresan?cluster_id=c1')
  await button('Select volume archive ' + id).press('Enter')
  await button('Browse').press('Enter')
  const dialog = page.getByRole('dialog')
  const contents = dialog.getByRole('group', { name: 'Folder contents' })
  const prompt = dialog.getByRole('group', { name: 'Confirm file deletion' })
  const trigger = button('Delete ' + name)
  const focused = item => item.and(page.locator(':focus')).waitFor()
  const key = value => page.keyboard.press(value)
  async function folder(value) {
    await contents.getByRole('button', { name: value, exact: true }).press('Enter')
    await trigger.waitFor()
    assert.equal(await prompt.count(), 0)
  }
  async function confirm(value) {
    await trigger.press('Enter')
    await focused(prompt)
    await prompt.getByText('Cluster · c1', { exact: true }).waitFor()
    await prompt.getByText('Volume · archive · ' + id, { exact: true }).waitFor()
    await prompt.getByText('/' + value + '/' + name, { exact: true }).waitFor()
    await checkWidth(page)
    assert(await prompt.evaluate(el => el.scrollWidth <= el.clientWidth + 1))
    await key('Tab')
    await focused(prompt.getByRole('button', { name: 'Cancel', exact: true }))
  }
  function gate() {
    let release
    const wait = new Promise(resolve => { release = resolve })
    return { wait, release }
  }
  const deletes = []
  const sent = gate()
  let check = gate()
  let checks = 0
  // Only this synthetic origin can receive the fake DELETE. The fixture's
  // default read-only handler aborts every other non-GET request.
  await page.route(url => url.origin === origin && url.pathname.startsWith('/api/san/volumes'), async route => {
    const req = route.request()
    const url = new URL(req.url())
    if (req.method() === 'DELETE') {
      deletes.push(url.pathname + url.search)
      await sent.wait
      return route.fulfill({ json: { success: true } })
    }
    if (req.method() === 'GET' && url.pathname === '/api/san/volumes') {
      checks++
      await check.wait
      return route.fulfill({ json: [volume] })
    }
    return route.fallback()
  })
  async function startCheck() {
    const request = page.waitForRequest(req => req.method() === 'GET' && new URL(req.url()).pathname === '/api/san/volumes')
    await key('Tab')
    await focused(prompt.getByRole('button', { name: 'Delete', exact: true }))
    await key('Enter')
    await request
    await prompt.getByText(/Checking the original volume/).waitFor()
    await key('Enter')
    await key('Enter')
  }
  await folder(first)
  await confirm(first)
  await key('Enter')
  await focused(trigger)
  await confirm(first)
  await button('Up').press('Enter')
  await folder(second)
  await confirm(second)
  await startCheck()
  await button('Up').press('Enter')
  await folder(first)
  await confirm(first)
  check.release()
  await key('Enter')
  await focused(trigger)
  assert.equal(checks, 1)
  assert.deepEqual(deletes, [])

  check = gate()
  await confirm(first)
  await startCheck()
  await key('Escape')
  await focused(button('Browse'))
  check.release()
  await button('Browse').press('Enter')
  await folder(second)
  assert.equal(checks, 2)
  assert.deepEqual(deletes, [])

  check = gate()
  await confirm(second)
  await startCheck()
  const pending = page.waitForRequest(req => req.method() === 'DELETE')
  check.release()
  await pending
  await prompt.getByText(/Deletion request sent/).waitFor()
  await focused(prompt.getByRole('button', { name: 'Delete', exact: true }))
  await key('Enter')
  await key('Enter')
  overrides.set(root + '/' + second, [[]])
  sent.release()
  await contents.getByText('Empty directory').waitFor()
  await focused(contents)
  assert.equal(await prompt.count(), 0)
  assert.equal(checks, 3)
  assert.deepEqual(deletes, ['/api/san/volumes/' + id + '/files/' + encodeURIComponent(second + '/' + name) + '?cluster_id=c1'])
  console.log(page.viewportSize().width, 'CoreSAN file deletion bound to original folder, cancellation, stale checks and one intercepted DELETE')
}

async function sanPathChecks(page, visit, button, overrides) {
  const id = datasets['storage/datastores'][0].mount_source.slice('coresan://'.length)
  const volume = { id, name: 'archive', status: 'online', total_bytes: 100 * GiB, free_bytes: 64 * GiB,
    ftt: 0, backend_count: 1, local_raid: 'stripe', chunk_size_bytes: 1048576 }
  const prefix = 'installation'.repeat(7)
  const first = prefix + 'A'
  const second = prefix + 'B'
  const files = [prefix + '1.iso', prefix + '2.iso']
  const updated_at = '2026-03-16T13:20:00Z'
  const folder = name => ({ name, is_dir: true, size_bytes: 0, updated_at })
  const root = 'san/volumes/' + id + '/browse'
  overrides.set('san/status', [[{ running: true, volumes: [], node_id: 'node1', hostname: 'berlin-01', quorum_status: 'active', _host_id: 'h0' }]])
  overrides.set('san/volumes:c1', [[volume]])
  overrides.set(root, [[folder(first), folder(second)]])
  overrides.set(root + '/' + first, [[folder(second)]])
  overrides.set(root + '/' + encodeURIComponent(first + '/' + second), [files.map((name, i) =>
    ({ name, is_dir: false, size_bytes: (i + 1) * GiB, updated_at }))])
  const dialog = page.getByRole('dialog')
  const contents = dialog.getByRole('group', { name: 'Folder contents' })
  const focused = item => item.and(page.locator(':focus')).waitFor()
  const key = value => page.keyboard.press(value)
  async function checkLayout() {
    await checkWidth(page)
    const clipped = await dialog.locator('button, span, td, table, [role=group]').evaluateAll(nodes =>
      nodes.filter(el => el.clientWidth && el.scrollWidth > el.clientWidth + 1).map(el => el.tagName + ' ' + el.textContent))
    assert.deepEqual(clipped, [])
  }
  async function readFolders(admin) {
    await contents.getByRole('button', { name: first, exact: true }).press('Enter')
    await focused(contents)
    const next = contents.getByRole('button', { name: second, exact: true })
    await next.waitFor()
    await key('Tab')
    await focused(next)
    await key('Enter')
    await focused(contents)
    const date = await page.evaluate(value => new Date(value).toLocaleString(), updated_at)
    for (const [i, name] of files.entries()) {
      const row = contents.locator(admin ? 'tr' : 'button').filter({ hasText: name })
      await row.getByText(name, { exact: true }).waitFor()
      assert((await row.innerText()).includes((i + 1) + '.0 GB'))
      if (admin) assert((await row.innerText()).includes(date))
    }
    await dialog.getByRole('button', { name: first, exact: true }).waitFor()
    await dialog.getByRole('button', { name: second, exact: true }).waitFor()
    await checkLayout()
  }
  await visit('/vms/create')
  await page.getByLabel('Cluster', { exact: true }).selectOption('c1')
  await button('Browse').press('Enter')
  await readFolders(false)
  for (const name of files) {
    await key('Tab')
    await focused(contents.getByRole('button').filter({ hasText: name }))
  }
  await key('Enter')
  await dialog.waitFor({ state: 'hidden' })
  assert.equal(await page.getByLabel('ISO Image', { exact: true }).inputValue(),
    '/vmm/san/archive/' + first + '/' + second + '/' + files[1])
  await visit('/storage/coresan?cluster_id=c1')
  await button('Select volume archive ' + id).press('Enter')
  await button('Browse').press('Enter')
  await readFolders(true)
  await button('Up').press('Enter')
  await focused(contents)
  await contents.getByRole('button', { name: second, exact: true }).waitFor()
  await checkLayout()
  await key('Escape')
  await focused(button('Browse'))
  console.log(page.viewportSize().width, 'CoreSAN long paths, distinct ISO names, admin metadata and keyboard navigation')
}

async function pickerRetryChecks(page, visit, button, overrides, cluster) {
  const first = datasets['storage/datastores'][0]
  const id = first.mount_source.slice('coresan://'.length)
  const other = '91a7a755-4674-4f66-990d-c94d1453ab28'
  overrides.set('clusters', [[...datasets.clusters, { id: 'c2', name: 'Lab', host_count: 1 }]])
  overrides.set('hosts', [[...hosts, { ...hosts[0], id: 'h2', cluster_id: 'c2' }]])
  overrides.set('storage/datastores', [[first, { ...first, id: 'ds2', cluster_id: 'c2',
    mount_source: 'coresan://' + other, host_mounts: [{ host_id: 'h2', mounted: true }] }]])
  const base = cluster ? origin + '/api/san/volumes' : 'http://portal.test:7443/api/volumes'
  const root = '/' + id + '/browse'
  const file = name => ({ name, is_dir: false, size_bytes: GiB })
  const volume = { id, name: 'archive', status: 'online' }
  const calls = []
  const replies = new Map()
  const respond = (path, json, status = 200) => replies.set(path, { json, status })
  function delay(path) {
    let release, finish
    replies.set(path, new Promise(resolve => { release = resolve }))
    const sent = new Promise(resolve => { finish = resolve })
    return async () => {
      release({ json: [file('stale.raw')], finish })
      await sent
      await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))))
    }
  }
  await page.route(base + '**', async route => {
    const req = route.request()
    if (req.method() !== 'GET') return route.fallback()
    const url = new URL(req.url())
    const path = url.pathname.slice(new URL(base).pathname.length)
    const cid = url.searchParams.get('cluster_id')
    calls.push([path, Object.fromEntries(url.searchParams)])
    const reply = cid === 'c2' && !path ? { json: [{ ...volume, id: other }] } : await replies.get(path)
    try {
      await route.fulfill({ json: reply?.json ?? [], status: reply?.status ?? 200,
        headers: { 'Access-Control-Allow-Origin': origin } })
    } finally { reply?.finish?.() }
  })
  respond('', { error: 'Offline' }, 503)
  respond(root, [{ name: 'images', is_dir: true }])
  const folder = root + '/images'
  respond(folder, { error: 'Access denied' }, 403)
  await visit('/vms/create')
  await button('Expert mode').press('Enter')
  const main = page.locator('main')
  const open = async cid => {
    if (cluster) await page.getByLabel('Cluster', { exact: true }).selectOption(cid)
    await main.getByRole('button', { name: 'Storage', exact: true }).press('Enter')
    await button(cluster ? 'Browse CoreSAN' : 'Browse SAN').press('Enter')
  }
  await open('c1')
  const dialog = page.getByRole('dialog')
  const focused = item => item.and(page.locator(':focus')).waitFor()
  const contents = dialog.getByRole('group', { name: 'Folder contents' })
  const enter = () => page.keyboard.press('Enter')
  await focused(button('Retry volumes'))
  await checkWidth(page)
  respond('', [volume])
  await enter()
  await button('images').waitFor()
  await focused(cluster ? contents : dialog.getByRole('group', { name: 'CoreSAN file browser' }))
  await button('images').press('Enter')
  await focused(button('Retry folder'))
  await checkWidth(page)
  const lateFolder = delay(folder)
  const pending = page.waitForRequest(req => req.url().split('?')[0] === base + folder)
  await enter()
  await pending
  await focused(contents)
  await button('Parent folder').press('Enter')
  await button('images').waitFor()
  await lateFolder()
  assert.equal(await dialog.getByText('stale.raw').count(), 0)
  respond(folder, { error: 'Unavailable' }, 503)
  await button('images').press('Enter')
  await focused(button('Retry folder'))
  respond(folder, [file('chosen.raw'), file('skip.iso')])
  await enter()
  await dialog.getByText('chosen.raw').waitFor()
  await focused(contents)
  await enter()
  assert.equal(await dialog.getByText('skip.iso').count(), 0)
  await page.keyboard.press('Tab')
  await focused(dialog.getByRole('button', { name: /chosen\.raw/ }))
  await checkWidth(page)
  if (cluster) {
    const lateRoot = delay(root)
    const pendingRoot = page.waitForRequest(req => req.url().split('?')[0] === base + root)
    await button('Parent folder').press('Enter')
    await pendingRoot
    await page.keyboard.press('Escape')
    await main.getByText(/No disks attached/).waitFor()
    await main.getByRole('button', { name: 'General', exact: true }).press('Enter')
    respond('/' + other + '/browse', [file('lab.raw')])
    await open('c2')
    await dialog.getByText('lab.raw').waitFor()
    await lateRoot()
    assert.equal(await dialog.getByText(/stale.raw|chosen.raw/).count(), 0)
    await dialog.getByRole('button', { name: /lab\.raw/ }).press('Enter')
  } else await enter()
  await main.getByText('/vmm/san/archive/' + (cluster ? 'lab.raw' : 'images/chosen.raw'), { exact: true }).waitFor()
  assert.equal(await button('Detach').count(), 1)
  const expected = ['', '', root, folder, folder, root, folder, folder].map(path =>
    [path, !cluster ? {} : path ? { cluster_id: 'c1', volume_name: 'archive' } : { cluster_id: 'c1' }])
  if (cluster) expected.push([root, { cluster_id: 'c1', volume_name: 'archive' }], ['', { cluster_id: 'c2' }],
    ['/' + other + '/browse', { cluster_id: 'c2', volume_name: 'archive' }])
  assert.deepEqual(calls, expected)
  console.log(cluster ? 'cluster' : 'standalone', page.viewportSize().width, 'CoreSAN picker retries, focus and explicit selection only')
}

async function vgpuGuideEdgeChecks(page, visit, button, overrides, path, key) {
  const { width } = page.viewportSize()
  const bdf = '0000:03:00.0'
  overrides.set(key, [{ devices: [{ model: 'Plan device', bdf, vendor: '10de', device: '2b85', driver: 'nvidia',
    profiles: [], group_members: [], exclusive_blockers: [], iommu_group: null, vram_bytes: 64 * GiB }] }])
  await visit(path)
  await button('GPU diagnostics').press('Enter')
  await buttonDetails(page)
  await button('Guide me').press('Enter')
  await button('Next').press('Enter')
  const plan = page.getByRole('form', { name: 'CoreVM vGPU budget' })
  const field = name => plan.getByLabel(name, { exact: true })
  const add = button('Add VM to plan')
  const review = button('Review plan')
  const focused = async item => item.and(page.locator(':focus')).waitFor()
  async function fill(n, name, memory) {
    await field('VM ID ' + n).fill(name)
    await field('Time limit ' + n + ' (%)').fill('2')
    await field('Video memory ' + n).fill(memory)
  }
  if (width !== 390) {
    const expected = []
    for (let i = 1; i <= 32; i++) {
      if (i > 1) await add.press('Enter')
      await fill(i, 'worker-' + i, i === 32 ? '2' : '1')
      expected.push(['worker-' + i, '2', i === 32 ? '2' : '1', 'GiB'])
    }
    const limit = plan.getByText(/limit of 32 VMs/)
    await limit.waitFor()
    assert(await add.isDisabled())
    assert.equal(await add.getAttribute('aria-describedby'), await limit.getAttribute('id'))
    await button('Remove VM 32').focus()
    await page.keyboard.press('Tab')
    await focused(button('Cancel guide'))
    await button('Remove VM 31').press('Enter')
    await focused(field('VM ID 31'))
    assert.equal(await field('VM ID 31').inputValue(), 'worker-32')
    assert.equal(await limit.count(), 0)
    assert(await add.isEnabled())
    await add.press('Enter')
    await focused(field('VM ID 32'))
    assert.equal(await field('VM ID 32').inputValue(), '')
    await fill(32, 'replacement', '3')
    expected.splice(30, 1)
    expected.push(['replacement', '2', '3', 'GiB'])
    assert.deepEqual(await plan.locator('fieldset').evaluateAll(nodes =>
      nodes.map(node => Array.from(node.querySelectorAll('input,select'), el => el.value))), expected)
    const ids = await plan.locator('[id]').evaluateAll(nodes => nodes.map(node => node.id))
    assert.equal(new Set(ids).size, ids.length)
    assert(await add.isDisabled())
    await limit.waitFor()
    await checkWidth(page)
    await review.press('Enter')
    await plan.getByText('Proposed limits · 32 VMs').waitFor()
    assert.equal(await plan.getByRole('listitem').count(), 32)
    await checkWidth(page)
    console.log(width, 'guided limit notice, remove and re-add without duplicate IDs or changed rows')
    return
  }
  await fill(1, 'draft', '1,5')
  await review.press('Enter')
  const check = button('Check CoreVM budget')
  const failure = plan.getByText(/Plan unconfirmed. Your entries are unchanged/)
  const expected = { mode: 'corevm_vgpu', bdf, assignments: [{ vm_id: 'draft', time_percent: 2, vram_bytes: 1.5 * GiB }] }
  async function submitReview() {
    await focused(page.getByRole('heading', { name: /Review and check/ }))
    for (const target of [button('Cancel guide'), button('Back'), check]) {
      await page.keyboard.press('Tab')
      await focused(target)
    }
    await page.keyboard.press('Enter')
  }
  const requests = []
  page.on('request', req => { if (req.method() === 'POST') requests.push(req.postDataJSON()) })
  for (const timeout of [false, true]) {
    let release
    overrides.set(key + '/check', new Promise(resolve => { release = resolve }))
    await submitReview()
    await plan.getByText(/Checking the plan/).waitFor()
    await focused(check)
    assert.equal(await check.getAttribute('aria-disabled'), 'true')
    await page.keyboard.press('Enter')
    await page.keyboard.press('Enter')
    if (!timeout) release([{ error: 'Unavailable' }, 503])
    await failure.waitFor({ timeout: 23000 })
    if (timeout) release([{ error: 'Late reply' }, 503])
    assert.match(await failure.innerText(), timeout ? /timed out after 15 seconds/ : /HTTP 503/)
    assert.match(await failure.innerText(), /Use Back to edit the plan.*Check CoreVM budget/)
    await focused(check)
    assert.equal(await check.getAttribute('aria-disabled'), 'false')
    assert.deepEqual(requests, Array(timeout ? 2 : 1).fill(expected))
    await page.keyboard.press('Shift+Tab')
    await focused(button('Back'))
    await page.keyboard.press('Enter')
    await focused(page.getByRole('heading', { name: /Set VM limits/ }))
    assert.equal(await field('Video memory 1').inputValue(), '1,5')
    await review.press('Enter')
    await failure.waitFor()
    await checkWidth(page)
  }
  overrides.set(key + '/check', [{ planning_only: true, blockers: [], total_time_percent: 2, total_vram_bytes: 1.5 * GiB }])
  await submitReview()
  await plan.getByText(/No budget conflict reported/).waitFor()
  assert.equal(await failure.count(), 0)
  assert.deepEqual(requests, Array(3).fill(expected))
  console.log(width, 'guided 503 and timeout, retained draft, repeated Enter ignored and explicit retry')
}

async function vgpuGuideChecks(page, visit, button, overrides, path, key) {
  const bdf = '0000:03:00.0'
  const other = '0000:05:00.0'
  const gpu = { model: 'Studio accelerator', vendor: '10de', device: '2b85', driver: 'nvidia',
    profiles: [], group_members: [], exclusive_blockers: [], iommu_group: null }
  const known = { ...gpu, bdf, vram_bytes: 12 * GiB }
  const unknown = { ...gpu, bdf: other, vram_bytes: null }
  overrides.set(key, [{ devices: [known, unknown] }])
  await visit(path)
  await button('GPU diagnostics').press('Enter')
  await buttonDetails(page)
  const plan = page.getByRole('form', { name: 'CoreVM vGPU budget' })
  const field = name => plan.getByLabel(name, { exact: true })
  const select = page.getByRole('combobox', { name: 'GPU for budget planning' })
  const check = button('Check CoreVM budget')
  const guide = button('Guide me')
  const total = plan.getByText(/Plan total/)
  const posts = []
  page.on('request', req => { if (req.method() !== 'GET') posts.push(req.url()) })
  const focused = async item => item.and(page.locator(':focus')).waitFor()
  const step = async name => {
    await focused(page.getByRole('heading', { name }))
    await checkWidth(page)
  }
  await field('VM ID 1').fill('graphics-a')
  await field('Time limit 1 (%)').fill('29')
  await field('Video memory 1').fill('1,')
  await guide.press('Enter')
  await step(/Choose a GPU/)
  await page.locator('p').filter({ hasText: 'Studio accelerator · ' + bdf + ' · 12 GiB reported VRAM' }).waitFor()
  await page.keyboard.press('Tab')
  await focused(select)
  await page.keyboard.press('ArrowDown')
  await focused(select)
  await plan.getByText(/VRAM capacity unknown/).waitFor()
  await page.keyboard.press('ArrowUp')
  await button('Next').press('Enter')
  await step(/Set VM limits/)
  assert.equal(await field('Video memory 1').inputValue(), '1,')
  assert(await button('Review plan').isDisabled())
  assert.equal(await check.count(), 0)
  await button('Go to first error').press('Enter')
  await focused(field('Video memory 1'))
  await field('Video memory 1').fill('1,25')
  await button('Add VM to plan').press('Enter')
  await focused(field('VM ID 2'))
  await field('VM ID 2').fill('graphics-b')
  await field('Time limit 2 (%)').fill('43')
  await field('Memory unit 2').press('ArrowDown')
  await field('Video memory 2').fill('768')
  await button('Review plan').press('Enter')
  await step(/Review and check/)
  const summary = plan.getByRole('region', { name: 'Planned VM limits' })
  assert.deepEqual(await summary.getByRole('listitem').allTextContents(), [
    'graphics-a · 29% of scheduled GPU time · 1,25 GiB VRAM',
    'graphics-b · 43% of scheduled GPU time · 768 MiB VRAM',
  ])
  await plan.getByText(/28% of scheduled time left/).waitFor()
  await plan.getByText(/10 GiB of reported VRAM left/).waitFor()
  await button('Back').press('Enter')
  await step(/Set VM limits/)
  await button('Cancel guide').press('Enter')
  await focused(guide)
  assert.equal(await field('Video memory 2').inputValue(), '768')
  assert.equal(await field('Memory unit 2').inputValue(), 'MiB')
  await field('Time limit 1 (%)').fill('61')
  await field('Video memory 1').fill('11,5')
  await guide.press('Enter')
  await button('Next').press('Enter')
  await button('Review plan').press('Enter')
  await step(/Review and check/)
  assert.deepEqual(posts, [])
  const timeLink = button('Review time limits')
  const memoryLink = button('Review VRAM limits')
  await plan.getByText(/Time limit exceeded by 4 percentage points/).waitFor()
  await plan.getByText(/Memory limit exceeded by 256 MiB/).waitFor()
  overrides.set(key + '/check', [{ planning_only: true, blockers: ['TimeOverbooked', 'VramOverbooked'],
    total_time_percent: 104, total_vram_bytes: 12.25 * GiB }])
  const request = page.waitForRequest(req => req.method() === 'POST' && req.url().endsWith('/api/' + key + '/check'))
  await check.press('Enter')
  assert.deepEqual((await request).postDataJSON(), { mode: 'corevm_vgpu', bdf, assignments: [
    { vm_id: 'graphics-a', time_percent: 61, vram_bytes: 11.5 * GiB },
    { vm_id: 'graphics-b', time_percent: 43, vram_bytes: 768 * 1024 ** 2 },
  ] })
  await plan.getByText('Plan total · 104% GPU time · 12544 MiB').waitFor()
  await plan.getByText(/No hardware was reserved/).waitFor()
  await plan.getByText(/GPU time exceeds 100%/).waitFor()
  await plan.getByText(/exceeds the reported VRAM/).waitFor()
  async function preserved() {
    assert.deepEqual(await plan.locator('fieldset input, fieldset select').evaluateAll(fields => fields.map(el => el.value)),
      ['graphics-a', '61', '11,5', 'GiB', 'graphics-b', '43', '768', 'MiB'])
    assert.deepEqual(posts, [origin + '/api/' + key + '/check'])
    await checkWidth(page)
  }
  for (const target of ['Time limit 1 (%)', 'Video memory 1']) {
    await check.focus()
    await page.keyboard.press('Tab')
    await focused(timeLink)
    if (target === 'Video memory 1') {
      await page.keyboard.press('Tab')
      await focused(memoryLink)
    }
    await page.keyboard.press('Enter')
    await focused(field(target))
    await page.getByRole('heading', { name: /Set VM limits/ }).waitFor()
    await preserved()
    await button('Review plan').press('Enter')
    await step(/Review and check/)
    await total.waitFor()
  }
  await button('Direct entry').press('Enter')
  await focused(guide)
  await total.waitFor()
  await timeLink.press('Enter')
  await focused(field('Time limit 1 (%)'))
  await memoryLink.press('Enter')
  await focused(field('Video memory 1'))
  await preserved()
  assert.equal(await select.inputValue(), bdf)
  await select.press('ArrowDown')
  assert.equal(await select.inputValue(), other)
  await plan.getByText('Plan balance · ' + other).waitFor()
  await plan.getByText(/VRAM capacity unknown/).waitFor()
  assert.equal(await total.count(), 0)
  assert.equal(await plan.getByText(/No budget conflict|of reported VRAM left|Memory limit exceeded|exceeds the reported VRAM/).count(), 0)
  assert.equal(await memoryLink.count(), 0)
  await timeLink.waitFor()
  assert.equal(await field('VM ID 1').inputValue(), 'graphics-a')
  assert.equal(await field('Video memory 2').inputValue(), '768')
  await field('Time limit 2 (%)').fill('38')
  await plan.getByText('1% of scheduled time left in this plan.', { exact: true }).waitFor()
  assert.equal(await timeLink.count(), 0)
  const refresh = button('Refresh GPUs')
  const warning = page.getByText(/Refreshing the inventory clears unsaved vGPU plans|Beim Aktualisieren gehen ungespeicherte Zuteilungen/)
  await warning.waitFor({ state: 'visible' })
  const description = await warning.getAttribute('id')
  assert(description)
  assert.equal(await refresh.getAttribute('aria-describedby'), description)
  let release
  overrides.set(key, new Promise(resolve => { release = resolve }))
  await refresh.press('Enter')
  await page.getByText('Loading GPUs…').waitFor()
  await focused(refresh)
  assert.equal(await plan.count(), 0)
  assert.equal(await select.count(), 0)
  release([{ devices: [unknown, known] }])
  await plan.getByText(/VRAM capacity unknown/).waitFor()
  await focused(refresh)
  assert.equal(await select.inputValue(), other)
  for (const name of ['VM ID 1', 'Time limit 1 (%)', 'Video memory 1']) {
    assert.equal(await field(name).inputValue(), '')
  }
  assert.equal(await field('Video memory 2').count(), 0)
  assert.equal(await plan.getByText(/Plan total|Plan balance|No budget conflict|of reported VRAM left/).count(), 0)
  assert(await check.isDisabled())
  assert.deepEqual(posts, [origin + '/api/' + key + '/check'])
  await checkWidth(page)
}

async function gpuSwitchChecks(page, visit, button, overrides, path, key) {
  const large = '0000:01:00.0'
  const small = '0000:02:00.0'
  const gpu = { model: 'Test GPU', vendor: '10de', device: '2b85', driver: 'nvidia', profiles: [],
    group_members: [], exclusive_blockers: [], iommu_group: null }
  overrides.set(key, [{ devices: [{ ...gpu, bdf: large, vram_bytes: 16 * GiB }, { ...gpu, bdf: small, vram_bytes: 8 * GiB }] }])
  await visit(path)
  await button('GPU diagnostics').press('Enter')
  await buttonDetails(page)
  const select = page.getByRole('combobox', { name: 'GPU for budget planning' })
  const plan = page.getByRole('form', { name: 'CoreVM vGPU budget' })
  const field = name => plan.getByLabel(name, { exact: true })
  const check = button('Check CoreVM budget')
  const total = plan.getByText(/Plan total/)
  const active = locator => locator.evaluate(el => el === document.activeElement)
  if (process.argv.includes('--vgpu-first-error')) {
    const first = button('Go to first error')
    const add = button('Add VM to plan')
    async function jump(name, pattern) {
      await add.focus()
      await page.keyboard.press('Tab')
      assert(await active(first))
      await page.keyboard.press('Enter')
      const input = field(name)
      await input.and(page.locator(':focus')).waitFor()
      assert.equal(await input.getAttribute('aria-invalid'), 'true')
      const hint = await input.evaluate(el => document.getElementById(el.getAttribute('aria-describedby'))?.textContent)
      assert.match(hint, pattern)
      await checkWidth(page)
    }
    await field('VM ID 1').fill('render-a')
    await field('Time limit 1 (%)').fill('37')
    await field('Video memory 1').fill('6,5')
    await add.press('Enter')
    await field('VM ID 2').fill('render-b')
    await field('Time limit 2 (%)').fill('63')
    await field('Memory unit 2').press('ArrowDown')
    await field('Video memory 2').fill('1536')
    await select.press('ArrowDown')
    await plan.getByText('Plan balance · ' + small).waitFor()
    await plan.getByText('0% of scheduled time left in this plan.', { exact: true }).waitFor()
    await plan.getByText('0 GiB of reported VRAM left in this plan.', { exact: true }).waitFor()
    assert.equal(await first.count(), 0)
    await add.press('Enter')
    await field('VM ID 3').fill('render-c')
    await jump('Time limit 3 (%)', /whole time percentage/)
    await field('Time limit 3 (%)').fill('9')
    await field('Video memory 3').fill('1')
    await jump('Time limit 3 (%)', /above 100%/)
    await field('Time limit 2 (%)').fill('54')
    await jump('Video memory 3', /remaining VRAM/)
    assert.equal(await field('Memory unit 3').isEnabled(), true)
    await select.press('ArrowUp')
    await plan.getByText('Plan balance · ' + large).waitFor()
    assert.equal(await first.count(), 0)
    await field('Video memory 2').fill('2048')
    await select.press('ArrowDown')
    await jump('Video memory 2', /remaining VRAM/)
    assert.deepEqual(await plan.locator('fieldset input, fieldset select').evaluateAll(fields => fields.map(el => el.value)),
      ['render-a', '37', '6,5', 'GiB', 'render-b', '54', '2048', 'MiB', 'render-c', '9', '1', 'GiB'])
    await button('Guide me').press('Enter')
    await button('Next').press('Enter')
    await jump('Video memory 2', /remaining VRAM/)
    assert(await check.count() === 0)
    console.log(page.viewportSize().width, key, 'first empty or over-budget field, same-model switch, no POST')
    return
  }
  const response = (time, blockers) => [{ planning_only: true, total_time_percent: time, total_vram_bytes: 9 * GiB, blockers }]
  async function submit(bdf, time, reply) {
    overrides.set(key + '/check', reply)
    const request = page.waitForRequest(req => req.method() === 'POST' && req.url().endsWith('/api/' + key + '/check'))
    await check.press('Enter')
    assert.deepEqual((await request).postDataJSON(), { mode: 'corevm_vgpu', bdf, assignments: [
      { vm_id: 'a', time_percent: 35, vram_bytes: 2 * GiB },
      { vm_id: 'b', time_percent: time, vram_bytes: 7 * GiB },
    ] })
  }
  async function switchTo(bdf, time) {
    await select.press(bdf === small ? 'ArrowDown' : 'ArrowUp')
    await plan.getByText('Plan balance · ' + bdf, { exact: true }).waitFor()
    assert(await active(select))
    assert.equal(await total.count(), 0)
    assert.equal(await field('VM ID 2').inputValue(), 'b')
    assert.equal(await field('Time limit 2 (%)').inputValue(), String(time))
    assert.equal(await field('Video memory 2').inputValue(), '7168')
    assert.equal(await field('Memory unit 2').inputValue(), 'MiB')
    await checkWidth(page)
  }
  await field('VM ID 1').fill('a')
  await field('Time limit 1 (%)').fill('35')
  await field('Video memory 1').fill('2')
  await button('Add VM to plan').press('Enter')
  await field('VM ID 2').fill('b')
  await field('Time limit 2 (%)').fill('47')
  await field('Video memory 2').fill('7')
  await field('Memory unit 2').selectOption('MiB')
  assert.equal(await field('Video memory 2').inputValue(), '7168')
  await submit(large, 47, response(82, []))
  await plan.getByText(/No budget conflict/).waitFor()
  await plan.getByText(/7 GiB of reported VRAM left/).waitFor()
  await switchTo(small, 47)
  await plan.getByText(/Memory limit exceeded by 1 GiB/).waitFor()
  assert.equal(await button('Review time limits').count(), 0)
  await field('Time limit 2 (%)').fill('75')
  await submit(small, 75, response(110, ['TimeOverbooked', 'VramOverbooked']))
  await plan.getByText(/Time limit exceeded by 10 percentage points/).waitFor()
  await plan.getByText(/GPU time exceeds/).waitFor()
  await plan.getByText(/exceeds the reported VRAM/).waitFor()
  await page.keyboard.press('Tab')
  assert(await active(button('Review time limits')))
  await page.keyboard.press('Tab')
  assert(await active(button('Review VRAM limits')))
  await page.keyboard.press('Enter')
  assert(await active(field('Video memory 1')))
  await button('Review time limits').press('Enter')
  assert(await active(field('Time limit 1 (%)')))
  let release
  await submit(small, 75, new Promise(resolve => { release = resolve }))
  await switchTo(large, 75)
  release(response(110, ['TimeOverbooked', 'VramOverbooked']))
  assert.equal(await button('Review VRAM limits').count(), 0)
  await submit(large, 75, response(110, ['TimeOverbooked']))
  await total.waitFor()
  assert.equal(await plan.getByText(/exceeds the reported VRAM/).count(), 0)
  await checkWidth(page)
  console.log(page.viewportSize().width, key, 'GPU switch, unchanged VM rows, keyboard limit review and stale reply')
}

async function gpuLossChecks(page, visit, button, overrides, path, key, cluster) {
  const gpu = { model: 'RTX 5090', bdf: '0000:01:00.0', vendor: '10de', device: '2b85', driver: 'nvidia',
    profiles: [], vram_bytes: 32 * GiB, group_members: [], exclusive_blockers: [], iommu_group: null }
  const plan = page.getByRole('form', { name: 'CoreVM vGPU budget' })
  const refresh = button('Refresh GPUs')
  const positive = page.getByText(/No budget conflict reported/)
  const inventory = [{ devices: [gpu] }]
  overrides.set(key, inventory)
  overrides.set(key + '/check', [{ planning_only: true, blockers: [], total_time_percent: 36, total_vram_bytes: 2 * GiB }])
  await visit(path)
  await button('GPU diagnostics').press('Enter')
  await buttonDetails(page)
  async function submit() {
    await plan.getByLabel('VM ID 1').fill('budget-a')
    await plan.getByLabel('Time limit 1 (%)').fill('36')
    await plan.getByLabel('Video memory 1').fill('2')
    await button('Check CoreVM budget').press('Enter')
    await plan.getByText(/Plan total/).waitFor()
  }
  for (const [response, text] of [
    [[{}, 503], /Cannot read GPU inventory.*connectivity/],
    [[{ devices: [] }], /No GPU devices reported/],
    [[{ devices: [{ ...gpu, vram_bytes: null }] }], /VRAM capacity unknown/],
  ]) {
    await submit()
    await positive.waitFor()
    let release
    overrides.set(key, new Promise(resolve => { release = resolve }))
    await refresh.press('Enter')
    await page.getByText('Loading GPUs…').waitFor()
    assert.equal(await positive.count(), 0)
    release(response)
    await page.getByText(text).waitFor()
    assert(await refresh.evaluate(el => el === document.activeElement))
    assert.equal(await page.getByText(/Plan total/).count(), 0)
    assert.equal(await positive.count(), 0)
    if (await plan.count()) {
      assert.equal(await plan.getByLabel('VM ID 1').inputValue(), '')
      await submit()
      await plan.getByText('Memory budget unconfirmed.').waitFor()
      assert.equal(await positive.count(), 0)
    }
    await checkWidth(page)
    overrides.set(key, inventory)
    await refresh.press('Enter')
    await plan.waitFor()
  }
  if (cluster) {
    await submit()
    await positive.waitFor()
    overrides.set('hosts', [[{ ...hosts[0], connection_state: 'disconnected' }, hosts[1]]])
    await refreshHostInventory(page, button)
    await page.getByText(/Host connection unavailable.*Refresh GPUs/).waitFor()
    assert.equal(await positive.count(), 0)
    assert.equal(await plan.count(), 0)
    overrides.set('hosts', [hosts])
    await refresh.press('Enter')
    await plan.waitFor()
    assert(await refresh.evaluate(el => el === document.activeElement))
    assert.equal(await plan.getByLabel('VM ID 1').inputValue(), '')
    await checkWidth(page)
  }
  console.log(page.viewportSize().width, key, 'GPU disappearance, connectivity, missing VRAM and keyboard recovery')
}

async function buttonDetails(page) {
  const details = page.getByRole('button', { name: /Details und Expertenplanung|Details and expert planning/ })
  await details.waitFor()
  if (await details.getAttribute('aria-expanded') === 'false') await details.press('Enter')
}

async function allocationChecks(page, visit, button, overrides, path, key) {
  const width = page.viewportSize().width
  const de = width === 320
  const t = (german, english) => de ? german : english
  await page.addInitScript(lang => Object.defineProperty(navigator, 'language', { value: lang }), t('de-DE', 'en-US'))
  const bdf = '0000:01:00.0'
  const gpu = { bdf, model: 'Test GPU', vendor: '10de', device: '2b85', driver: 'test', profiles: [],
    vram_bytes: 8 * GiB, group_members: [], exclusive_blockers: [], iommu_group: null }
  const other = { ...gpu, bdf: '0000:02:00.0' }
  overrides.set(key, [{ devices: [other, gpu, { ...other, vram_bytes: GiB }] }])
  const vms = [{ id: 'alpha', name: 'Design' }, { id: 'beta', name: 'Rendering' },
    { id: 'gamma', name: 'Research-' + 'abcdef'.repeat(14) }]
  const inactive = { state: 'inactive', sessions: [] }
  const pending = { state: 'pending', sessions: [] }
  const off = { mode: 'off' }
  const dynamic = { mode: 'vdrs', vm_ids: ['alpha', 'beta'] }
  const fixed = { mode: 'fixed', assignments: [
    { vm_id: 'alpha', time_percent: 35, vram_bytes: 1.5 * GiB },
    { vm_id: 'beta', time_percent: 65, vram_bytes: 2 * GiB },
  ] }
  let snapshot = { bdf, revision: 0, vms, policy: off, runtime: inactive }
  const url = '/api/' + key + '/' + encodeURIComponent(bdf) + '/allocation'
  if (process.argv.includes('--vdrs-switch')) {
    const nextKey = key.startsWith('hosts/') ? 'hosts/h1/gpus' : key
    const next = nextKey === key ? other : gpu
    const nextUrl = '/api/' + nextKey + '/' + encodeURIComponent(next.bdf) + '/allocation'
    overrides.set(key, [{ devices: [gpu] }])
    const target = { bdf: next.bdf, revision: 12, vms: Array.from({ length: 33 }, (_, i) => ({
      id: 'guest-' + i, name: 'Guest ' + i,
    })), policy: off, runtime: inactive }
    let release
    const hold = new Promise(resolve => { release = resolve })
    const sent = []
    await page.route(u => u.hostname === 'portal.test' && u.pathname.endsWith('/allocation'), async route => {
      const req = route.request()
      const path = new URL(req.url()).pathname
      if (req.method() === 'GET') return route.fulfill({ json: path === url ? snapshot : target })
      sent.push([req.method(), path, req.postDataJSON()])
      await hold
      await route.fulfill({ json: { ...snapshot, policy: { mode: 'vdrs', vm_ids: ['alpha'] }, revision: 1, runtime: pending } })
    })
    await visit(path)
    await button('GPU diagnostics').press('Enter')
    await page.getByRole('radio', { name: 'vDRS' }).press('Space')
    await page.getByRole('checkbox', { name: 'Design' }).press('Space')
    const started = page.waitForRequest(req => req.method() === 'PUT')
    await button(t('Zuteilung speichern', 'Save allocation')).press('Enter')
    await started
    overrides.set(nextKey, [{ devices: [next] }])
    if (nextKey === key) await button('Refresh GPUs').press('Enter')
    else {
      if (width < 1024) await button('Open navigation').press('Enter')
      await expandClusterInventory(page)
      await page.locator('aside').getByTitle('berlin-02', { exact: true }).press('Enter')
      await page.waitForURL('**/cluster/hosts/h1')
      await page.getByRole('heading', { name: 'berlin-02', exact: true }).waitFor()
      await button('GPU diagnostics').press('Enter')
    }
    const panel = page.getByRole('region', { name: t('vGPU-Zuteilung', 'vGPU allocation') + ' · ' + next.bdf })
    await panel.getByRole('radio', { name: 'vDRS' }).press('Space')
    const first = panel.getByRole('checkbox', { name: 'Guest 0', exact: true })
    await first.press('Space')
    release()
    await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))))
    await first.and(page.locator(':focus')).waitFor()
    assert(await first.isChecked())
    for (let i = 1; i < 32; i++) await panel.getByRole('checkbox', { name: 'Guest ' + i, exact: true }).press('Space')
    assert(await panel.getByRole('checkbox', { name: 'Guest 32' }).isDisabled())
    assert.match(await panel.innerText(), /32 \/ 32/)
    assert.doesNotMatch(await panel.innerText(), /Pending|Ausstehend|Design|Changes saved|Änderungen gespeichert/)
    assert.deepEqual(sent, [['PUT', url, { revision: 0, policy: { mode: 'vdrs', vm_ids: ['alpha'] } }]])
    await checkWidth(page)
    console.log(width, key, 'late allocation cannot cross host or GPU, 32 VM limit')
    return
  }
  const largeText = process.argv.includes('--vdrs-font')
  if (largeText) {
    snapshot = { ...snapshot, policy: fixed, runtime: pending }
    await page.addInitScript(() => document.addEventListener('DOMContentLoaded', () => {
      document.documentElement.style.fontSize = '200%'
    }, { once: true }))
  }
  const requests = []
  let respond
  await page.route(u => u.hostname === 'portal.test' && u.pathname.endsWith('/allocation'), async route => {
    const req = route.request()
    requests.push([new URL(req.url()).pathname, req.method(), req.postData() && req.postDataJSON()])
    if (req.method() === 'GET') return route.fulfill({ json: snapshot })
    if (!respond) return route.abort()
    const reply = respond
    respond = null
    return route.fulfill(await reply)
  })
  await visit(path)
  await button('GPU diagnostics').press('Enter')
  const box = page.getByRole('region', { name: t('vGPU-Zuteilung', 'vGPU allocation') + ' · ' + bdf })
  const radio = name => box.getByRole('radio', { name, exact: true })
  const save = button(t('Zuteilung speichern', 'Save allocation'))
  const reload = () => box.getByRole('button', { name: /Neu laden|neu laden|Reload|reload/ })
  const press = key => page.keyboard.press(key)
  const status = box.getByRole('status')
  const message = box.getByRole('alert')
  const get = () => requests.filter(([, method]) => method === 'GET')
  const puts = () => requests.filter(([, method]) => method === 'PUT').map(([, , body]) => body)
  const input = (name, label) => box.getByRole('textbox', { name: name + ' · ' + label })
  const time = t('GPU-Zeit (%)', 'GPU time (%)')
  const vram = 'VRAM (GiB)'
  const disabled = async () => assert(await save.isDisabled())
  const waitPending = async () => {
    await status.getByText(de ? /Laufzeit.*Ausstehend/ : /Runtime.*Pending/).waitFor()
    assert.doesNotMatch(await status.innerText(), /Aktiv|Active/)
  }
  if (largeText) {
    const manual = radio(t('Fest', 'Fixed'))
    await manual.waitFor()
    assert.equal(await page.evaluate(() => getComputedStyle(document.documentElement).fontSize), '32px')
    const capture = async mode => {
      if (process.env.PORTAL_CAPTURE) await page.screenshot({path: process.env.PORTAL_CAPTURE + '/' + mode + '-' + key.split('/')[0] + '-' + width + '.png'})
      await checkWidth(page)
      assert.deepEqual(await box.locator('fieldset,label,button,input[type=text]').evaluateAll(nodes =>
        nodes.filter(el => el.clientWidth && el.scrollWidth > el.clientWidth + 1).map(el => el.innerText)), [])
    }
    await input('Design', time).fill('33')
    await input('Design', vram).fill('2.25')
    await manual.focus()
    await capture('fixed')
    await press('ArrowRight')
    await radio('vDRS').and(page.locator(':focus')).waitFor()
    await capture('dynamic')
    assert.equal(await box.getByRole('textbox').count(), 0)
    await press('Tab')
    await press('Tab')
    await box.getByRole('checkbox', {name:'Rendering'}).and(page.locator(':focus')).waitFor()
    await press('Space')
    await press('Tab')
    await press('Tab')
    await save.and(page.locator(':focus')).waitFor()
    await capture('changes')
    assert.equal(await save.isEnabled(), true)
    assert.match(await save.getAttribute('aria-describedby') || '', /changes/)
    const preview = box.locator('[id$="-changes"]')
    for (const element of [preview, save]) assert.ok(await element.evaluate(el => {
      const area = el.closest('main').getBoundingClientRect()
      const box = el.getBoundingClientRect()
      return box.top >= area.top && box.bottom <= area.bottom
    }))
    await preview.getByText(t('Nach dem Speichern', 'After saving')).waitFor()
    await preview.getByText(t('vDRS statt fester Budgets', 'vDRS replaces fixed budgets')).waitFor()
    await preview.getByText(t('Ohne Zuteilung', 'No allocation')).waitFor()
    await preview.getByText('Rendering', {exact:true}).waitFor()
    await preview.getByText('Design', {exact:true}).waitFor()
    await radio('vDRS').press('ArrowLeft')
    await manual.and(page.locator(':focus')).waitFor()
    assert.equal(await input('Design', time).inputValue(), '33')
    assert.equal(await input('Design', vram).inputValue(), '2.25')
    assert.equal(await input('Rendering', time).count(), 0)
    assert.doesNotMatch(await preview.innerText(), /Design/)
    await box.getByRole('checkbox', {name:'Rendering'}).press('Space')
    assert.equal(await input('Rendering', time).inputValue(), '65')
    await manual.press('ArrowLeft')
    await preview.getByText('Rendering', {exact:true}).waitFor()
    await preview.getByText('Design', {exact:true}).waitFor()
    await button(t('Abbrechen', 'Cancel')).press('Enter')
    await manual.and(page.locator(':focus')).waitFor()
    assert.equal(await input('Design', time).inputValue(), '35')
    assert.equal(await input('Design', vram).inputValue(), '1.5')
    assert.equal(await preview.count(), 0)
    assert.deepEqual(puts(), [])
    assert.equal(get().length, 1)
    return
  }
  await radio(t('Aus', 'Off')).waitFor()
  assert.equal(await page.getByRole('region', { name: /vGPU allocation|vGPU-Zuteilung/ }).count(), 1)
  assert.equal(await page.getByRole('form', { name: 'CoreVM vGPU budget' }).count(), 0)
  assert.doesNotMatch(await page.locator('main').innerText(), /PCI ID|Manufacturer profiles|Exclusive passthrough/)
  await disabled()
  await radio(t('Aus', 'Off')).focus()
  await press('ArrowRight')
  await press('ArrowRight')
  assert(await radio('vDRS').isChecked())
  await disabled()
  await press('Tab')
  await press('Space')
  await press('Tab')
  await press('Space')
  assert.equal(await box.getByRole('checkbox', { checked: true }).count(), 2)
  assert.equal(await box.getByRole('textbox').count(), 0)
  assert.match(await box.innerText(), /vDRS verteilt GPU-Zeit|vDRS automatically shares/)
  await checkWidth(page)
  await radio('vDRS').press('ArrowLeft')
  await input('Design', time).fill('37')
  await input('Design', vram).fill('2')
  await radio(t('Fest', 'Fixed')).press('ArrowRight')
  assert.equal(await box.getByRole('textbox').count(), 0)
  await radio('vDRS').press('ArrowLeft')
  assert.equal(await input('Design', time).inputValue(), '37')
  assert.equal(await input('Design', vram).inputValue(), '2')
  await button(t('Abbrechen', 'Cancel')).press('Enter')
  await radio(t('Aus', 'Off')).and(page.locator(':focus')).waitFor()
  assert.equal(puts().length, 0)
  await radio(t('Aus', 'Off')).press('ArrowRight')
  await box.getByRole('checkbox', { name: 'Design' }).press('Space')
  await box.getByRole('checkbox', { name: 'Rendering' }).press('Space')
  assert.equal(await input('Design', time).inputValue(), '')
  await input('Design', time).fill('37')
  await input('Design', vram).fill('2')
  await radio(t('Fest', 'Fixed')).press('ArrowRight')
  let release
  respond = new Promise(resolve => { release = resolve })
  const sent = page.waitForRequest(r => r.method() === 'PUT' && r.url().endsWith(url))
  await save.press('Enter')
  await sent
  await press('Enter')
  assert.deepEqual(puts(), [{ revision: 0, policy: dynamic }])
  snapshot = { ...snapshot, policy: dynamic, revision: 1, runtime: pending }
  release({ json: snapshot })
  await waitPending()
  await disabled()
  await radio('vDRS').press('ArrowLeft')
  assert(await radio(t('Fest', 'Fixed')).isChecked())
  await input('Design', time).fill('35')
  await input('Design', vram).fill(t('1,5', '1.5'))
  await input('Rendering', time).fill('66')
  await input('Rendering', vram).fill('2')
  await disabled()
  await input('Rendering', time).fill('65')
  await input('Rendering', vram).fill('7')
  await disabled()
  await input('Rendering', vram).fill('2')
  await checkWidth(page)
  respond = { status: 422, json: { error: 'invalid' } }
  await save.press('Enter')
  await message.filter({ hasText: /abgelehnt|rejected/ }).waitFor()
  assert.deepEqual(puts()[1], { revision: 1, policy: fixed })
  await disabled()
  assert.equal(await input('Rendering', time).inputValue(), '65')
  await input('Rendering', time).fill('60')
  respond = { status: 409, json: { error: 'conflict' } }
  await save.press('Enter')
  await message.filter({ hasText: /Konflikt|Allocation conflict/ }).waitFor()
  await disabled()
  snapshot = { ...snapshot, revision: 2 }
  await reload().press('Enter')
  await waitPending()
  assert(await radio('vDRS').isChecked())
  await radio('vDRS').press('ArrowLeft')
  for (const [name, percent, amount] of [['Design', '35', '1.5'], ['Rendering', '65', '2']]) {
    await input(name, time).fill(percent)
    await input(name, vram).fill(amount)
  }
  snapshot = { ...snapshot, revision: 3, policy: fixed }
  respond = { json: snapshot }
  await save.press('Enter')
  await status.getByText(/Gespeichert.*Fest|Saved.*Fixed/).waitFor()
  await waitPending()
  assert.deepEqual(puts()[3], { revision: 2, policy: fixed })
  snapshot = { ...snapshot, policy: dynamic, revision: 4, runtime: { state: 'active', sessions: [{ ...fixed.assignments[0], used_bytes: GiB }] } }
  await reload().press('Enter')
  await status.getByText(de ? /Laufzeit.*Aktiv/ : /Runtime.*Active/).waitFor()
  await box.getByText(/Design.*35%.*1 GiB.*1[.,]5 GiB/).waitFor()
  assert.match(await box.innerText(), de ? /gemessener Anteil.*Puffer belegt/ : /measured share.*Buffer used/)
  assert(await radio('vDRS').isDisabled())
  await box.locator('summary').press('Enter')
  assert.match(await box.innerText(), de ? /nächsten VM-Start.*VirtIO-GPU.*Gast muss CVG1.*nicht garantiert/ : /next VM start.*VirtIO-GPU.*guest needs CVG1.*not guaranteed/)
  await checkWidth(page)
  snapshot = { ...snapshot, runtime: inactive }
  await reload().press('Enter')
  await status.getByText(de ? /Laufzeit.*Inaktiv/ : /Runtime.*Inactive/).waitFor()
  await radio('vDRS').press('ArrowLeft')
  await radio(t('Fest', 'Fixed')).press('ArrowLeft')
  assert.equal(await box.getByRole('checkbox').count(), 0)
  respond = { json: { ...snapshot, revision: 5, policy: off, runtime: inactive, bdf: other.bdf } }
  await save.press('Enter')
  await message.filter({ hasText: /nicht bestätigt|unconfirmed/ }).waitFor()
  await disabled()
  assert.deepEqual(puts()[4], { revision: 4, policy: off })
  assert.equal(puts().length, 5)
  assert.equal(get().length, 4)
  assert(requests.every(([target, method]) => target === url && ['GET', 'PUT'].includes(method)))
  await checkWidth(page)
  console.log(width, key, 'shared allocation modes, pending, live sessions, revision conflict and invalid receipts')
}

async function vgpuChecks(page, visit, button, overrides, path, key) {
  const de = page.viewportSize().width === 320
  if (process.argv.includes('--vgpu-mixed') || process.argv.includes('--vgpu-ambiguous')) {
    await page.addInitScript(lang => Object.defineProperty(navigator, 'language', { value: lang }), de ? 'de-DE' : 'en-US')
  }
  const bdf = '0000:01:00.0'
  const gpu = { model: 'RTX 5090', bdf, vendor: '10de', device: '2b85', driver: 'nvidia', profiles: [],
    vram_bytes: 32 * GiB, group_members: [], exclusive_blockers: [], iommu_group: null }
  overrides.set(key, [{ devices: [gpu] }])
  await visit(path)
  await button('GPU diagnostics').press('Enter')
  await buttonDetails(page)
  await page.getByText('No manufacturer profiles reported.').waitFor()
  const plan = page.getByRole('form', { name: 'CoreVM vGPU budget' })
  const field = name => plan.getByLabel(name, { exact: true })
  const check = button('Check CoreVM budget')
  const total = plan.getByText(/Plan total/)
  const a = { vm_id: 'a', time_percent: 35, vram_bytes: 2 * GiB }
  async function submit(assignments, blockers) {
    const time = assignments.reduce((sum, item) => sum + item.time_percent, 0)
    const memory = assignments.reduce((sum, item) => sum + item.vram_bytes, 0)
    overrides.set(key + '/check', [{ planning_only: true, total_time_percent: time, total_vram_bytes: memory, blockers }])
    const sent = page.waitForRequest(req => req.method() === 'POST' && req.url().endsWith(key + '/check'))
    await check.press('Enter')
    assert.deepEqual((await sent).postDataJSON(), { mode: 'corevm_vgpu', bdf, assignments })
    await total.waitFor()
    assert((await total.innerText()).includes(time + '% GPU time'))
    assert.equal(await plan.getByText(/GPU time exceeds/).count(), Number(blockers.includes('TimeOverbooked')))
    assert.equal(await plan.getByText(/exceeds the reported VRAM/).count(), Number(blockers.includes('VramOverbooked')))
    await checkWidth(page)
  }
  if (process.argv.includes('--vgpu-mixed')) {
    const second = { ...gpu, bdf: '0000:02:00.0', vram_bytes: 8 * GiB }
    const duplicate = { ...second, vram_bytes: GiB }
    const refresh = button('Refresh GPUs')
    const select = page.getByRole('combobox', { name: 'GPU for budget planning' })
    const requests = []
    page.on('request', req => {
      if (req.method() === 'POST' && req.url().endsWith(key + '/check')) requests.push(req.postDataJSON())
    })
    async function inventory(devices, unique, repeated) {
      overrides.set(key, [{ devices }])
      await refresh.press('Enter')
      const card = page.getByRole('article').filter({ has: page.getByRole('heading', { name: unique.model + ' · ' + unique.bdf }) })
      await card.getByText('No manufacturer profiles reported.').waitFor()
      assert.match(await card.innerText(), new RegExp('VRAM ' + (unique.vram_bytes / GiB) + ' GiB'))
      assert.equal(await page.getByRole('heading', { name: repeated.model + ' · ' + repeated.bdf }).count(), 0)
      await page.getByRole('alert').filter({ hasText: repeated.bdf }).waitFor()
      assert.deepEqual(await select.locator('option').evaluateAll(options => options.map(o => o.value)), ['', unique.bdf])
      assert.equal(await select.inputValue(), '')
      assert.equal(await field('VM ID 1').inputValue(), '')
      assert.equal(await total.count(), 0)
      assert.equal(await plan.count(), 1)
      await field('VM ID 1').fill('a')
      await field('Time limit 1 (%)').fill('35')
      await field('Video memory 1').fill('2')
      assert(await check.isDisabled())
      await field('Video memory 1').press('Enter')
      assert.doesNotMatch(await plan.innerText(), /of reported VRAM left|Memory limit exceeded|VRAM capacity unknown/)
      await checkWidth(page)
    }
    await inventory([second, gpu, duplicate], gpu, second)
    await select.focus()
    await page.keyboard.press('ArrowDown')
    assert.equal(await select.inputValue(), bdf)
    assert.equal(await field('Video memory 1').inputValue(), '2')
    await plan.getByText('30 GiB of reported VRAM left in this plan.').waitFor()
    await submit([a], [])
    await plan.getByText(/No budget conflict reported/).waitFor()
    await inventory([gpu, duplicate, second], gpu, second)
    await select.focus()
    await page.keyboard.press('ArrowDown')
    assert.equal(await select.inputValue(), bdf)
    await inventory([second, gpu, { ...gpu, vram_bytes: GiB }], second, gpu)
    assert.deepEqual(requests, [{ mode: 'corevm_vgpu', bdf, assignments: [a] }])
    console.log(page.viewportSize().width, key, 'mixed inventory keeps unique diagnostics, explicit selection and reset')
    return
  }
  if (process.argv.includes('--vgpu-ambiguous')) {
    const time = field('Time limit 1 (%)')
    const memory = field('Video memory 1')
    const conflict = plan.getByRole('alert').filter({ hasText: de ? /PCI-Adresse 0000:01:00.0 ist mehrfach/ : /PCI address 0000:01:00.0 more than once/ })
    const requests = []
    page.on('request', req => {
      if (req.method() === 'POST' && req.url().endsWith(key + '/check')) requests.push(req.postDataJSON())
    })
    await field('VM ID 1').fill('a')
    await time.fill('35')
    await memory.fill('2')
    await button('Add VM to plan').press('Enter')
    await page.keyboard.type('b')
    await page.keyboard.press('Tab')
    await page.keyboard.type('75')
    await page.keyboard.press('Tab')
    await page.keyboard.type('1')
    await submit([a, { vm_id: 'b', time_percent: 75, vram_bytes: GiB }], ['TimeOverbooked', 'AmbiguousDevice'])
    async function visibleHelp() {
      await conflict.and(page.locator(':focus')).waitFor()
      assert(await conflict.evaluate(el => {
        const r = el.getBoundingClientRect()
        return r.left >= 0 && r.right <= innerWidth && r.top >= 0 && r.bottom <= innerHeight &&
          el.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2))
      }))
    }
    await visibleHelp()
    assert.match(await conflict.innerText(), de ? /VRAM-Kapazität ist unklar.*Refresh GPUs.*löscht.*genau einmal/ : /VRAM capacity is unconfirmed.*Refresh GPUs.*clears the draft.*only once/)
    assert.doesNotMatch(await plan.innerText(), /Unrecognized|of reported VRAM left|No budget conflict/)
    await button('Review time limits').press('Enter')
    await time.and(page.locator(':focus')).waitFor()
    await page.keyboard.press('Control+a')
    await page.keyboard.type('20')
    assert.equal(await memory.inputValue(), '2')
    await page.keyboard.press('Tab')
    await page.keyboard.press('Control+a')
    await page.keyboard.type('8')
    assert.equal(await time.inputValue(), '20')
    assert.equal(await memory.inputValue(), '8')
    await plan.getByText('5% of scheduled time left in this plan.').waitFor()
    assert.equal(await conflict.count(), 1)
    assert.equal(await total.count(), 0)
    assert(await check.isDisabled())
    await checkWidth(page)
    overrides.set(key, [{ devices: [gpu, { ...gpu, vram_bytes: GiB }] }])
    await button('Refresh GPUs').press('Enter')
    await field('VM ID 2').waitFor({ state: 'detached' })
    await conflict.waitFor()
    assert.equal(await page.getByLabel('GPU for budget planning').count(), 0)
    assert.equal(await field('VM ID 1').inputValue(), '')
    await field('VM ID 1').fill('draft')
    await time.fill('38')
    await memory.fill('7')
    assert(await check.isDisabled())
    await memory.press('Enter')
    assert.doesNotMatch(await plan.innerText(), /of reported VRAM left|Memory limit exceeded/)
    assert.match(await plan.innerText(), /Performance is not guaranteed/)
    await checkWidth(page)
    overrides.set(key, [{ devices: [gpu] }])
    await button('Refresh GPUs').press('Enter')
    await page.getByText('No manufacturer profiles reported.').waitFor()
    assert.equal(await conflict.count(), 0)
    assert.equal(requests.length, 1)
    await field('VM ID 1').fill('a')
    await time.fill('35')
    await memory.fill('2')
    await submit([a], ['AmbiguousDevice'])
    await visibleHelp()
    assert.doesNotMatch(await plan.innerText(), /No budget conflict|Unrecognized|of reported VRAM left|Plan and inventory disagree/)
    assert.equal(requests.length, 2)
    console.log(page.viewportSize().width, key, 'ambiguous GPU budget and duplicate inventory, no automatic device or check')
    return
  }
  if (process.argv.includes('--vgpu-rows')) {
    const next = button('Go to first error')
    const add = button('Add VM to plan')
    const vm = n => field('VM ID ' + n)
    const time = n => field('Time limit ' + n + ' (%)')
    const memory = n => field('Video memory ' + n)
    const focused = async item => assert(await item.evaluate(el => el === document.activeElement))
    async function hint(item, pattern) {
      const feedback = await item.evaluate(el => {
        const description = document.getElementById(el.getAttribute('aria-describedby'))
        return el.getAttribute('aria-invalid') === 'true' && description &&
          el.closest('fieldset').contains(description) && { id: description.id, text: description.textContent }
      })
      assert(feedback)
      assert.match(feedback.text, pattern)
      return feedback.id
    }
    await add.focus()
    await page.keyboard.press('Tab')
    await focused(next)
    await page.keyboard.press('Enter')
    await focused(vm(1))
    await hint(vm(1), /Enter a VM ID/)
    await vm(1).fill('render-01')
    await time(1).fill('5')
    await memory(1).fill('1')
    await add.press('Enter')
    await vm(2).fill('render-01')
    await time(2).fill('101')
    await memory(2).fill('1,')
    assert(await check.isDisabled())
    assert.equal(new Set(await Promise.all([
      hint(vm(1), /only once/), hint(vm(2), /only once/),
      hint(time(2), /percentage/), hint(memory(2), /positive memory/),
    ])).size, 4)
    await next.press('Enter')
    await focused(vm(1))
    await vm(2).fill('render-02')
    for (const n of [1, 2]) assert.equal(await vm(n).getAttribute('aria-describedby'), null)
    await next.press('Enter')
    await focused(time(2))
    await time(2).fill('5')
    await next.press('Enter')
    await focused(memory(2))
    await memory(2).fill('1')
    assert.equal(await next.count(), 0)
    const rows = Array.from({ length: 12 }, (_, i) => ({
      vm_id: 'render-' + String(i + 1).padStart(2, '0'), time_percent: 5,
      vram_bytes: (i === 5 ? 2 : i === 6 ? 3 : 1) * GiB,
    }))
    for (let n = 3; n <= rows.length; n++) {
      await add.press('Enter')
      await focused(vm(n))
      await vm(n).fill(rows[n - 1].vm_id)
      await time(n).fill('5')
      await memory(n).fill(String(rows[n - 1].vram_bytes / GiB))
    }
    await submit(rows, [])
    await plan.getByText('Plan total · 60% GPU time · 15 GiB').waitFor()
    let release
    overrides.set(key + '/check', new Promise(resolve => { release = resolve }))
    const sent = page.waitForRequest(req => req.method() === 'POST' && req.url().endsWith(key + '/check'))
    await check.press('Enter')
    const pending = await sent
    await plan.getByText(/Checking the plan/).waitFor()
    const aborted = page.waitForEvent('requestfailed', req => req === pending)
    const following = await vm(7).getAttribute('id')
    await button('Remove VM 6').press('Enter')
    await focused(vm(6))
    assert.equal(await vm(6).getAttribute('id'), following)
    assert.equal(await vm(6).inputValue(), 'render-07')
    assert.equal(await memory(6).inputValue(), '3')
    assert.equal(await time(6).inputValue(), '5')
    assert.equal(await total.count(), 0)
    await plan.getByText(/19 GiB of reported VRAM left/).waitFor()
    await submit(rows.filter((_, i) => i !== 5), [])
    release([{ planning_only: true, total_time_percent: 60, total_vram_bytes: 15 * GiB, blockers: ['DeviceNotFound'] }])
    await aborted
    await plan.getByText('Plan total · 55% GPU time · 13 GiB').waitFor()
    assert.equal(await plan.getByText(/no longer listed|60% GPU time|Plan unconfirmed/).count(), 0)
    await checkWidth(page)
    console.log(page.viewportSize().width, key, 'vGPU field errors, 12 rows, keyboard removal, aborted stale plan and recalculated totals')
    return
  }
  if (process.argv.includes('--vgpu-units')) {
    const memory = field('Video memory 1')
    const unit = field('Memory unit 1')
    const other = field('Video memory 2')
    const otherUnit = field('Memory unit 2')
    const posts = []
    page.on('request', req => { if (req.method() !== 'GET') posts.push(new URL(req.url()).pathname) })
    await field('VM ID 1').fill('a')
    await field('Time limit 1 (%)').fill('35')
    await memory.fill('1,')
    assert(await unit.isDisabled())
    assert(await check.isDisabled())
    await plan.getByText(/Complete or clear the amount in GiB/).waitFor()
    assert.equal(await memory.inputValue(), '1,')
    await page.keyboard.type('1')
    await button('Add VM to plan').press('Enter')
    await page.keyboard.type('b')
    await page.keyboard.press('Tab')
    await page.keyboard.type('47')
    await page.keyboard.press('Tab')
    assert(await other.evaluate(el => el === document.activeElement))
    await page.keyboard.press('Tab')
    assert(await otherUnit.evaluate(el => el === document.activeElement))
    await page.keyboard.press('ArrowDown')
    assert.equal(await other.inputValue(), '')
    await page.keyboard.press('Shift+Tab')
    await page.keyboard.type('1536')
    const assignments = [
      { vm_id: 'a', time_percent: 35, vram_bytes: 1181116006 },
      { vm_id: 'b', time_percent: 47, vram_bytes: 1.5 * GiB },
    ]
    assert.deepEqual(posts, [])
    await submit(assignments, [])
    for (const [arrow, expected, amount] of [['ArrowDown', 'MiB', '1126,4'], ['ArrowUp', 'GiB', '1,1']]) {
      await memory.focus()
      await page.keyboard.press('Tab')
      assert(await unit.evaluate(el => el === document.activeElement))
      await page.keyboard.press(arrow)
      assert(await unit.evaluate(el => el === document.activeElement))
      assert.equal(await unit.inputValue(), expected)
      assert.equal(await memory.inputValue(), amount)
      assert.equal(await field('Time limit 1 (%)').inputValue(), '35')
      assert.equal(await field('Time limit 2 (%)').inputValue(), '47')
      assert.equal(await other.inputValue(), '1536')
      assert.equal(await otherUnit.inputValue(), 'MiB')
      assert.equal(await total.count(), 0)
      await submit(assignments, [])
    }
    await otherUnit.press('ArrowUp')
    assert.equal(await other.inputValue(), '1.5')
    assert.equal(await memory.inputValue(), '1,1')
    await submit(assignments, [])
    assert.deepEqual(posts, Array(4).fill('/api/' + key + '/check'))
    console.log(page.viewportSize().width, key, 'vGPU unit keyboard round trip, comma, draft and four identical planning requests')
    return
  }
  assert(await check.isDisabled())
  await field('VM ID 1').fill('a')
  await field('Time limit 1 (%)').fill('35')
  await field('Video memory 1').fill('2')
  await submit([a], [])
  await button('Add VM to plan').press('Enter')
  assert(await field('VM ID 2').evaluate(el => el === document.activeElement))
  assert.equal(await total.count(), 0)
  await field('VM ID 2').fill('a')
  await field('Time limit 2 (%)').fill('75')
  await field('Video memory 2').fill('1.5')
  await field('Memory unit 2').selectOption('MiB')
  assert.equal(await field('Video memory 2').inputValue(), '1536')
  assert(await check.isDisabled())
  await field('VM ID 2').fill('b')
  await submit([a, { vm_id: 'b', time_percent: 75, vram_bytes: 1.5 * GiB }], ['TimeOverbooked'])
  await field('Memory unit 2').selectOption('GiB')
  await field('Video memory 2').fill('31')
  assert.equal(await total.count(), 0)
  await submit([a, { vm_id: 'b', time_percent: 75, vram_bytes: 31 * GiB }], ['TimeOverbooked', 'VramOverbooked'])
  await field('Time limit 2 (%)').fill('25')
  await submit([a, { vm_id: 'b', time_percent: 25, vram_bytes: 31 * GiB }], ['VramOverbooked'])
  await button('Remove VM 1').press('Enter')
  assert.equal(await field('VM ID 1').inputValue(), 'b')
  assert(await field('VM ID 1').evaluate(el => el === document.activeElement))
  assert.equal(await total.count(), 0)
  await submit([{ vm_id: 'b', time_percent: 25, vram_bytes: 31 * GiB }], [])
  overrides.set(key + '/check', [{ planning_only: false, blockers: [] }])
  await check.press('Enter')
  await plan.getByText(/Plan unconfirmed/).waitFor()
  assert.equal(await total.count(), 0)
  if (key === 'hosts/h0/gpus') {
    // Same PCI address on two hosts. Keep the first response pending through the transition.
    const other = 'hosts/h1/gpus'
    overrides.set(other, [{ devices: [{ ...gpu, model: 'Other host GPU', vram_bytes: 8 * GiB }] }])
    await button('Add VM to plan').press('Enter')
    await field('VM ID 2').fill('pending')
    await field('Time limit 2 (%)').fill('10')
    await field('Video memory 2').fill('1')
    let release
    overrides.set(key + '/check', new Promise(resolve => { release = resolve }))
    const sent = page.waitForRequest(req => req.method() === 'POST' && req.url().endsWith(key + '/check'))
    await check.press('Enter')
    assert.equal((await sent).postDataJSON().assignments.length, 2)
    if (page.viewportSize().width < 1024) await button('Open navigation').press('Enter')
    await expandClusterInventory(page)
    await page.locator('aside').getByTitle('berlin-02', { exact: true }).press('Enter')
    await page.waitForURL('**/cluster/hosts/h1')
    // Layout keys the workspace by pathname. Each host opens on Overview.
    await page.getByRole('heading', { name: 'berlin-02', exact: true }).waitFor()
    assert.equal(await button('Overview').getAttribute('aria-pressed'), 'true')
    assert.equal(await plan.count(), 0)
    const inventory = page.waitForRequest(req => req.method() === 'GET' && req.url().endsWith('/api/' + other))
    await button('GPU diagnostics').press('Enter')
  await buttonDetails(page)
    await inventory
    assert.equal(await button('GPU diagnostics').getAttribute('aria-pressed'), 'true')
    await page.getByRole('heading', { name: 'Other host GPU · ' + bdf, exact: true }).waitFor()
    release([{ planning_only: true, total_time_percent: 35, total_vram_bytes: 32 * GiB, blockers: [] }])
    assert.equal(await field('VM ID 2').count(), 0)
    for (const label of ['VM ID 1', 'Time limit 1 (%)', 'Video memory 1']) assert.equal(await field(label).inputValue(), '')
    assert(await check.isDisabled())
    assert.equal(await page.getByText(/RTX 5090/).count(), 0)
    await field('VM ID 1').fill('fresh')
    await field('Time limit 1 (%)').fill('60')
    await field('Video memory 1').fill('3')
    assert.equal(await total.count(), 0)
    overrides.set(other + '/check', [{ planning_only: true, total_time_percent: 60, total_vram_bytes: 3 * GiB, blockers: [] }])
    const fresh = page.waitForRequest(req => req.method() === 'POST' && req.url().endsWith(other + '/check'))
    await check.press('Enter')
    assert.deepEqual((await fresh).postDataJSON().assignments, [{ vm_id: 'fresh', time_percent: 60, vram_bytes: 3 * GiB }])
    await plan.getByText('Plan total · 60% GPU time · 3 GiB').waitFor()
    await checkWidth(page)
  }
  console.log(page.viewportSize().width, key, 'profile-independent vGPU planning, keyboard and both limits')
}

function installedSnapshot() {
  const steps = ['reserved', 'target_absent', 'check_target_intent', 'target_checked', 'check_source_intent',
    'source_checked', 'preflight_running', 'stop_intent', 'stop_accepted', 'source_stopped', 'fence_intent',
    'source_fenced', 'install_intent', 'target_installed']
  const side = (node, pending, local_start) => ({ host_id: node, local_start, error: null, fence_matches_task: null,
    observation: { node, vm: 'vm0', defined: true, runtime: 'stopped', fence: { state: 'clear' }, writer_handoff_pending: pending } })
  return {
    vm_id: 'vm0', migration_type: 'cold', migration_id: 8, status: 'needs_review', migration_blocked: true,
    vm_operation_active: false, owner_host_id: 'h0', task: { task_id: 'transfer', task_status: 'failed', progress_pct: 65 },
    last_confirmed_step: 'target_installed', pending_step: null,
    ack_journal: { format: 'v1', entries: steps.map((step, i) => ({ seq: i + 1, step, recorded_at: '2026-03-01T10:01:00Z' })) },
    source: { host_id: 'h0', observation: null, error: 'not_connected' }, target: side('h1', true, 'blocked'),
    recovery: { cluster_start_blocked: true, ha_blocked: false, target_start: 'unconfirmed',
      next_checks: [{ code: 'verify_coresan_writer_handoff', host_id: 'h1' }, { code: 'verify_target_runtime', host_id: 'h1' }] },
  }
}

async function targetStartChecks(page, visit, button, overrides) {
  const key = 'vms/vm0/migration/status'
  const main = page.locator('main')
  const target = main.getByRole('heading', { name: 'Destination · berlin-02 (h1)' }).locator('..')
  const source = main.getByRole('heading', { name: 'Source · berlin-01 (h0)' }).locator('..')
  const refresh = button('Refresh diagnosis')
  const snapshot = installedSnapshot()
  overrides.set(key, [snapshot])
  await visit('/vms/vm0')
  await button('Migration diagnosis').press('Enter')
  await target.getByText('Destination start · Unconfirmed.', { exact: false }).waitFor()
  await target.getByText('Runtime · stopped').waitFor()
  assert.equal(await source.getByText(/Destination start/).count(), 0)
  async function show(data, text) {
    overrides.set(key, [data])
    const response = page.waitForResponse(r => r.url().endsWith('/api/' + key))
    await refresh.press('Enter')
    await response
    await target.getByText(text).waitFor()
    assert(await refresh.evaluate(el => el === document.activeElement))
    // The confirmation and its localized timestamp share one definition list value.
    const last = main.getByText('Last confirmation', { exact: true }).locator('..').locator('dd')
    await last.waitFor()
    const recorded = data.ack_journal.entries.at(-1).recorded_at
    const confirmation = await last.evaluate((dd, time) => ({
      label: dd.firstChild?.textContent,
      timestampMatches: dd.querySelector('div')?.textContent === new Date(time).toLocaleString(),
    }), recorded)
    assert.deepEqual(confirmation, { label: 'Destination definition installed', timestampMatches: true })
    await main.getByText('No pending request recorded', { exact: true }).waitFor()
    assert.equal(await button('Power On').count(), 0)
    assert.equal(await main.getByRole('button', { name: /retry|start/i }).count(), 0)
    await checkWidth(page)
  }
  const absent = { ...snapshot.target, local_start: 'unknown', observation: { ...snapshot.target.observation, runtime: 'absent' } }
  await show({ ...snapshot, target: absent }, /Absent. This does not confirm a stop/)
  await target.getByText(/Destination start · Unconfirmed/).waitFor()
  const missing = { ...absent, local_start: 'undefined', observation: { ...absent.observation, defined: false } }
  await show({ ...snapshot, target: missing, recovery: { ...snapshot.recovery, target_start: 'definition_missing',
    next_checks: [snapshot.recovery.next_checks[0], { code: 'verify_target_definition', host_id: 'h1' }] } }, /Destination definition missing/)
  assert.equal(await target.getByText(/Unconfirmed/).count(), 0)
  await show({ ...snapshot, target: missing }, /Conflicting evidence/)
  await show({ ...snapshot, recovery: { ...snapshot.recovery, target_start: null } }, 'Destination start · Status unknown')
  assert.equal(await target.getByText(/Unconfirmed|Destination definition missing/).count(), 0)
  await show({ ...snapshot, target: { host_id: 'h1', observation: null, error: 'not_connected' },
    recovery: { ...snapshot.recovery, target_start: null, next_checks: [] } }, 'Host disconnected.')
  await target.getByText('Destination start · Status unknown').waitFor()
  const legacy = { ...snapshot.target, local_start: 'possible',
    observation: { ...snapshot.target.observation, writer_handoff_pending: undefined } }
  await show({ ...snapshot, target: legacy, recovery: { cluster_start_blocked: true, ha_blocked: false,
    next_checks: [{ code: 'missing_writer_handoff_status', host_id: 'h1' }] } }, /Status missing/)
  await target.getByText('Destination start · Status unknown').waitFor()
  assert.equal(await target.getByText(/Technically possible|Unconfirmed|Destination definition missing/).count(), 0)
  await button('General').press('Enter')
  assert.equal(await button('Power On').count(), 0)
  console.log(page.viewportSize().width, 'explicit target start, absent process, missing definition, null and old agent')
}

function completedSnapshot(data) {
  const tail = ['target_assigned', 'start_intent', 'start_accepted', 'target_running', 'retire_intent', 'source_retired']
  const entries = data.ack_journal.entries
  const side = (node, defined) => ({ host_id: node, local_start: defined ? 'active' : 'undefined', error: null, fence_matches_task: null,
    observation: { node, vm: 'vm0', defined, runtime: defined ? 'running' : 'absent', fence: { state: 'clear' }, writer_handoff_pending: false } })
  return { ...data, status: 'completed', migration_blocked: false, owner_host_id: 'h1',
    task: { ...data.task, task_status: 'completed', progress_pct: 100 }, last_confirmed_step: 'source_retired',
    ack_journal: { format: 'v1', entries: [...entries, ...tail.map((step, i) =>
      ({ seq: entries.length + i + 1, step, recorded_at: '2026-03-01T10:01:01Z' }))] },
    source: side('h0', false), target: side('h1', true),
    recovery: { ha_blocked: false, cluster_start_blocked: false, target_start: null, next_checks: [] } }
}

function historicalSnapshot() {
  const id = 'a0b1c2d3-1111-4333-8111-0123456789ab'
  const later = 'a0b1c2d3-1111-4333-8111-0123456789ac'
  const completed = completedSnapshot(installedSnapshot())
  const checkpoint = { checkpoint_id: '32a0f410-b66b-40cb-82ac-5495aabc05cf', stop_seq: 8,
    target_prepared: true, source_closed: true, target_verified: true, uncertain: false, last_confirmed_phase: 'bind_target' }
  const task = { ...completed.task, target_vm_start_id: id }
  const snapshot = { ...completed, task, stop_checkpoint: checkpoint,
    recovery: { ...completed.recovery, target_vm_start_id: later },
    target: { ...completed.target, observation: { ...completed.target.observation, vm_start_id: later } } }
  return { id, later, snapshot, task, checkpoint, completed }
}

async function receiptRaceChecks(page, visit, button, overrides) {
  const { snapshot, id, later } = historicalSnapshot()
  const key = 'vms/vm0/migration/status'
  const job = 'tasks/transfer'
  const task = { ...datasets.tasks[0], id: 'transfer', status: 'completed', progress_pct: 100,
    details_json: JSON.stringify({ target_vm_start_id: later }) }
  const main = page.locator('main')
  const refresh = button('Refresh diagnosis')
  const proof = main.getByText(id, { exact: true })
  overrides.set(job, [task])
  overrides.set(key, [snapshot])
  await visit('/operations/tasks?id=transfer')
  await proof.waitFor()
  for (const change of [{ target_id: 'vm1' }, { status: 'running' }]) {
    let release
    overrides.set(key, new Promise(resolve => { release = resolve }))
    const pending = page.waitForRequest(req => req.url().endsWith('/api/' + key))
    await refresh.press('Enter')
    await pending
    await main.getByText(/Reading migration records/).waitFor()
    assert.equal(await proof.count(), 0)
    overrides.set(job, [{ ...task, ...change }])
    release([snapshot])
    await main.getByText(/Task status or VM changed/).waitFor()
    assert.equal(await proof.count(), 0)
    assert.equal(await main.getByText(later).count(), 0)
    assert(await refresh.evaluate(el => el === document.activeElement))
    overrides.set(job, [task])
    overrides.set(key, [snapshot])
    await page.keyboard.press('Enter')
    await proof.waitFor()
    assert(await refresh.evaluate(el => el === document.activeElement))
    await checkWidth(page)
  }
  overrides.set(key, [{ ...snapshot, task: { ...snapshot.task, task_status: 'running' } }])
  await refresh.press('Enter')
  await main.getByText(/Task status or VM changed/).waitFor()
  assert.equal(await proof.count(), 0)
}

async function startReceiptChecks(page, visit, button, overrides) {
  const key = 'vms/vm0/migration/status'
  const main = page.locator('main')
  const history = main.getByRole('region', { name: 'Historical destination start' })
  const refresh = button('Refresh diagnosis')
  const { id, later, task, snapshot, checkpoint, completed } = historicalSnapshot()
  const entries = completed.ack_journal.entries
  const accepted = { ...snapshot, status: 'needs_review', migration_blocked: true,
    task: { ...task, task_status: 'failed', progress_pct: 75 }, last_confirmed_step: 'start_accepted',
    ack_journal: { format: 'v1', entries: entries.slice(0, 17) },
    recovery: { ...snapshot.recovery, cluster_start_blocked: true, target_start: 'unconfirmed' } }
  overrides.set(key, [accepted])
  await visit('/vms/vm0?tab=migration')
  await history.getByText('Confirmed by the destination agent for this migration').waitFor()
  await history.getByText(id, { exact: true }).waitFor()
  await history.getByText(/cannot confirm which VM instance is running now/).waitFor()
  await main.getByText(/Start request accepted. Running state not confirmed/).waitFor()
  assert.equal(await main.getByText(later).count(), 0)
  assert.equal(await main.getByRole('button', { name: /retry|start|power on/i }).count(), 0)
  await checkWidth(page)
  async function update(data) {
    overrides.set(key, [data])
    const old = await history.elementHandle()
    await refresh.press('Enter')
    await old.waitForElementState('hidden')
    await history.waitFor()
    assert(await refresh.evaluate(el => el === document.activeElement))
  }
  const stopped = [...entries.slice(0, 6), { ...entries[6], step: 'preflight_stopped' },
    ...entries.slice(9, 15), { ...entries[17], step: 'target_stopped' }, ...entries.slice(18)]
    .map((entry, index) => ({ ...entry, seq: index + 1 }))
  for (const data of [
    { ...snapshot, task: completed.task },
    { ...snapshot, ack_journal: { format: 'v1', entries: stopped }, stop_checkpoint: null },
    ...[null, id.toUpperCase(), ' ' + id, '00000000-0000-0000-0000-000000000000', 42]
      .map(value => ({ ...snapshot, task: { ...task, target_vm_start_id: value } })),
    { ...snapshot, ack_journal: { format: 'legacy' } },
    { ...snapshot, ack_journal: { format: 'v1', entries: entries.filter(e => e.step !== 'start_accepted') } },
    { ...accepted, last_confirmed_step: 'target_assigned', pending_step: 'start',
      ack_journal: { format: 'v1', entries: entries.slice(0, 16) } },
    { ...snapshot, stop_checkpoint: null },
    { ...snapshot, stop_checkpoint: { ...checkpoint, stop_seq: 9 } },
    { ...snapshot, stop_checkpoint: { ...checkpoint, uncertain: true } },
    { ...snapshot, task: { ...task, task_status: 'running' } },
  ]) {
    await update(data)
    await history.getByText(/Unknown. No matching start receipt/).waitFor()
    assert.equal(await history.locator('code').count(), 0)
    assert.equal(await main.getByText(later).count(), 0)
  }
  await update(snapshot)
  await history.getByText(id, { exact: true }).waitFor()
  await checkWidth(page)
  overrides.set('tasks/transfer', [{ ...datasets.tasks[0], id: 'transfer', status: 'completed', progress_pct: 100 }])
  overrides.set(key, [{ ...snapshot, task: { ...task, task_id: 'different-task' } }])
  await main.getByRole('link', { name: 'View migration task' }).press('Enter')
  await main.getByText(/cannot be matched to this task/).waitFor()
  assert.equal(await history.count(), 0)
  assert.equal(await main.getByText(id).count(), 0)
}

async function holdButton(page, reason) {
  const de = await page.evaluate(() => navigator.language.startsWith('de'))
  const name = {
    writer: de ? 'Migration prüfen · Wer hat die CoreSAN-Schreibrechte?' : 'Check migration · Who has CoreSAN write access?',
    review: de ? 'HA prüfen · Aktivierung unklar' : 'Check HA · Activation uncertain',
    close: de ? 'HA prüfen · CoreSAN-Übergabe offen' : 'Check HA · CoreSAN handover pending',
    both: de ? 'HA prüfen · Aktivierung unklar und CoreSAN-Übergabe offen' : 'Check HA · Activation uncertain and CoreSAN handover pending',
  }[reason]
  const action = page.getByRole('button', { name, exact: true })
  await action.waitFor()
  assert.equal(await action.getAttribute('lang'), de ? 'de' : 'en')
  assert(await action.evaluate(el => el.scrollWidth <= el.clientWidth && el.scrollHeight <= el.clientHeight))
  await checkWidth(page)
  return action
}

async function openHold(page, reason) {
  const action = await holdButton(page, reason)
  assert.equal(await page.getByRole('button', { name: 'Power On', exact: true }).count(), 0)
  await action.press('Enter')
  await page.locator(reason === 'writer' ? '#migration-diagnosis:focus' : '#ha-heading:focus').waitFor()
}

async function dualHoldChecks(page, visit, button, overrides) {
  const key = 'vms/vm0/ha'
  const diagnosis = 'vms/vm0/migration/status'
  const main = page.locator('main')
  const hold = main.getByRole('region', { name: 'CoreSAN handover' })
  const review = main.getByText(/Activation is uncertain/)
  function status(close, pending) {
    const gaps = close ? [{ role: 'source', host_id: 'h0', code: 'verify_coresan_flush_and_close' }] : []
    overrides.set(key, [{ ...policy, mode: 'restart', recovery_needs_review: pending,
      missing_evidence: gaps, ram_mirror: { available: false, missing_evidence: gaps } }])
  }
  status(true, true)
  const data = installedSnapshot()
  overrides.set(diagnosis, [data])
  await visit('/vms/vm0')
  await button('HA policy').press('Enter')
  await hold.waitFor()
  await review.waitFor()
  await button('Open migration diagnosis').press('Enter')
  await main.getByText(/HA activation requires review/).waitFor()
  await main.getByText(/Destination start · Unconfirmed/).waitFor()
  const complete = completedSnapshot(data)
  overrides.set(diagnosis, [complete])
  const completedTask = { ...datasets.tasks[0], id: 'transfer', status: 'completed' }
  overrides.set('tasks/transfer', [completedTask])
  overrides.set('tasks', [[completedTask]])
  await button('Refresh diagnosis').press('Enter')
  await main.getByText('Source definition retired').waitFor()
  await main.getByText(/HA activation requires review/).waitFor()
  await main.getByRole('link', { name: 'View migration task' }).press('Enter')
  await main.getByText('Task ID transfer').waitFor()
  await main.getByText(/HA activation requires review/).waitFor()
  const reload = page.waitForRequest(req => req.method() === 'GET' && req.url().endsWith('/api/tasks'))
  await button('Show all recent tasks').press('Enter')
  await reload
  await (await taskHaLink(page, 'vm0', true)).waitFor()
  await main.getByRole('link', { name: 'VM · vm0', exact: true }).press('Enter')
  await holdButton(page, 'both')
  assert.equal(await button('Power On').count(), 0)
  status(false, true)
  await openHold(page, 'both')
  await main.getByLabel('Change policy').waitFor()
  await review.waitFor()
  assert.equal(await hold.count(), 0)
  assert(await main.getByLabel('Change policy').isDisabled())
  await checkWidth(page)
  status(true, true)
  await button('Refresh HA').press('Enter')
  await hold.waitFor()
  await review.waitFor()
  status(true, false)
  await button('Refresh HA').press('Enter')
  await review.waitFor({ state: 'hidden' })
  await hold.waitFor()
  await button('General').press('Enter')
  await holdButton(page, 'close')
  assert.equal(await button('Power On').count(), 0)
  assert.equal(await button('Cold migrate').count(), 0)
  await checkWidth(page)
  console.log(page.viewportSize().width, 'independent HA review and source close across completed migration and task refresh')
}

async function writerChecks(page, visit, button, overrides, posts) {
  await page.addInitScript(value => Object.defineProperty(navigator, 'language', { value }), page.viewportSize().width === 390 ? 'en-US' : 'de-DE')
  const key = 'vms/vm0/migration/status'
  const main = page.locator('main')
  const target = main.getByRole('heading', { name: 'Destination · berlin-02 (h1)' }).locator('..')
  const source = main.getByRole('heading', { name: 'Source · berlin-01 (h0)' }).locator('..')
  const side = (node, pending, local_start) => ({ host_id: node, local_start, error: null, fence_matches_task: null,
    observation: { node, vm: 'vm0', defined: true, runtime: 'stopped', fence: { state: 'clear' }, writer_handoff_pending: pending } })
  function snapshot(pending, local, checks) {
    overrides.set(key, [{ vm_id: 'vm0', migration_type: 'cold', migration_id: 7, status: 'needs_review',
      owner_host_id: 'h0', migration_blocked: true, vm_operation_active: false, task: null,
      source: side('h0', false, 'unknown'), target: side('h1', pending, local),
      recovery: { cluster_start_blocked: true, ha_blocked: false, next_checks: checks } }])
  }
  const check = { code: 'verify_coresan_writer_handoff', host_id: 'h1' }
  const blocked = 'Local start · Blocked by CoreSAN writer handoff'
  overrides.set('managed-start', [{ error: JSON.stringify({
    error: 'CoreSAN stop checkpoint requires verified writer handoff before a new operation' }) }, 502])
  snapshot(true, 'blocked', [check])
  for (const [path, name] of [['/machines/list', 'Power on billing-db'], ['/vms/vm0', 'Power On']]) {
    await visit(path)
    await button(name).press('Enter')
    const alert = main.getByRole('alert').filter({ hasText: 'CoreSAN writer handoff unverified' })
    await alert.waitFor()
    assert(await alert.evaluate(el => el === document.activeElement))
    assert.deepEqual(posts.splice(0), [['vms/vm0/start', 'POST']])
    assert.equal(await button(name).count(), 0)
    if (path === '/machines/list') await main.getByRole('link', { name: 'Review writer handoff' }).press('Enter')
    else await openHold(page, 'writer')
    await target.getByText(blocked).waitFor()
    await target.getByText('Runtime · stopped').waitFor()
    assert.equal(await source.getByText(/CoreSAN writer handoff/).count(), 0)
    await main.locator('li').filter({ hasText: /berlin-02 .*CoreSAN writer handoff pending/ }).waitFor()
    await checkWidth(page)
  }
  const refresh = button('Refresh diagnosis')
  snapshot(undefined, 'possible', [{ code: 'missing_writer_handoff_status', host_id: 'h1' },
    { code: 'missing_target_install_slots', host_id: 'h1' }])
  await refresh.press('Enter')
  await target.getByText(/Status missing/).waitFor()
  await main.getByText(/Installation has no slot evidence/).waitFor()
  assert.equal(await target.getByText(/Technically possible/).count(), 0)
  snapshot(true, 'possible', [check])
  await refresh.press('Enter')
  await target.getByText(/Inconsistent evidence/).waitFor()
  assert.equal(await target.getByText(/Technically possible/).count(), 0)
  snapshot(false, 'possible', [])
  await refresh.press('Enter')
  await target.getByText(/Technically possible. No authorization implied/).waitFor()
  assert(await refresh.evaluate(el => el === document.activeElement))
  await button('General').press('Enter')
  await holdButton(page, 'writer')
  assert.equal(await button('Power On').count(), 0)
  await checkWidth(page)
  console.log(page.viewportSize().width, 'CoreSAN writer handoff, direct diagnosis, no repeated start')
}

async function cvgChecks(page, visit, button, overrides) {
  const key = 'vms/vm0/ha'
  const diagnosis = 'vms/vm0/migration/status'
  const gap = { code: 'verify_cvg1_quiescence', role: 'source', host_id: 'h0' }
  const main = page.locator('main')
  const panel = main.getByRole('region', { name: 'CVG1 checkpoint' })
  const side = host_id => ({ host_id, observation: null, error: 'not_connected' })
  const snapshot = { vm_id: 'vm0', migration_type: 'cold', migration_id: 3, status: 'needs_review',
    migration_blocked: true, vm_operation_active: false, owner_host_id: 'h0', task: null,
    source: side('h0'), target: side('h1') }
  const checks = next_checks => overrides.set(diagnosis, [{ ...snapshot, recovery: {
    cluster_start_blocked: true, ha_blocked: true, next_checks } }])
  await visit('/vms/vm0')
  await button('Cold migrate').press('Enter')
  await button('Expert mode').press('Enter')
  await page.getByRole('dialog').getByText(/CVG1 checkpoint.*cannot authorize RAM recovery/).waitFor()
  await checkWidth(page)
  await page.keyboard.press('Escape')
  await button('HA policy').press('Enter')
  await main.getByLabel('Change policy').waitFor()
  assert.equal(await panel.count(), 0)
  for (const list of [[{ ...gap, host_id: null }], [gap, { ...gap, host_id: 'h1' }], [{ ...gap, slot: 1 }], [gap]]) {
    overrides.set(key, [{ ...policy, ram_mirror: { missing_evidence: list } }])
    await button('Refresh HA').press('Enter')
    await panel.getByText('CVG1 source · ' + (list.length === 1 && list[0] === gap ? 'berlin-01 (h0)' : 'Host unknown')).waitFor()
    assert.equal(await panel.getByText(/Disk slot/).count(), 0)
  }
  assert(await main.getByLabel('Change policy').isEnabled())
  checks([gap])
  await button('Open migration diagnosis').press('Enter')
  await page.waitForFunction(() => document.activeElement?.id === 'migration-diagnosis')
  await main.getByText(/HA CVG1 source · berlin-01 .*cannot authorize RAM recovery/).waitFor()
  await main.locator('li').filter({ hasText: 'CVG1 source · berlin-01 (h0)' }).waitFor()
  assert.equal(await button('Power On').count(), 0)
  await checkWidth(page)
  checks([{ ...gap, host_id: 'h1' }])
  await button('Refresh diagnosis').press('Enter')
  await main.getByText(/Controller checks unavailable or inconsistent/).waitFor()
  console.log(page.viewportSize().width, 'CVG1 source, inconsistent evidence, expert and keyboard')
}

async function quorumChecks(page, visit, button, overrides) {
  const key = 'vms/vm0/ha'
  const main = page.locator('main')
  const view = main.getByRole('region', { name: 'RAM mirroring status' })
  const gap = { code: 'quorum', role: 'cluster' }
  const candidate = { code: 'atomic_activation', role: 'target', host_id: 'h1' }
  const gaps = [gap, candidate]
  const ram = { available: false, blockers: ['No current CoreSAN quorum certificate'], missing_evidence: gaps }
  const configured = { ...policy, mode: 'ram_mirror', recovery_needs_review: true, missing_evidence: gaps, ram_mirror: ram }
  const old = { ...hosts[0], id: 'old', hostname: 'old-agent', last_heartbeat: '2000-01-01 00:00:00' }
  overrides.set('hosts', [[...hosts, old]])
  overrides.set('tasks/0', [{ ...datasets.tasks[0], task_type: 'vm.ha_restore', details_json: JSON.stringify({
    source_host: 'h0', target_host: 'h1', quorum: true, confirmed: true, missing_evidence_at_selection: [] }) }])
  overrides.set(key, [configured])
  await visit('/operations/tasks?id=0')
  await main.getByText('Current destination · berlin-02 (h1)').waitFor()
  await view.getByText('RAM mirroring · Configured').waitFor()
  await view.getByText('Controller prerequisites · Unavailable').waitFor()
  await view.getByText(/Live replication is unconfirmed/).waitFor()
  await view.getByText(/Current CoreSAN quorum proof missing/).waitFor()
  await main.getByText(/Activation is uncertain/).waitFor()
  await checkWidth(page)
  await visit('/vms/vm0')
  await button('Cold migrate').press('Enter')
  await page.getByLabel('Destination host').selectOption('h1')
  await button('Next').press('Enter')
  await page.getByRole('dialog').getByText(/Selecting a destination confirms neither quorum nor active RAM mirroring/).waitFor()
  await page.keyboard.press('Escape')
  await button('HA policy').press('Enter')
  await view.getByText('RAM mirroring · Configured').waitFor()
  await main.getByText('RAM mirroring prerequisites').press('Enter')
  assert.equal(await main.getByText(/Current CoreSAN quorum proof missing/).count(), 1)
  assert(await main.getByLabel('Change policy').isDisabled())
  const refresh = button('Refresh HA')
  for (const [mode, missing_evidence, ram_mirror, label, availability, missing] of [
    ['off', [], ram, 'Disabled', 'Unavailable', true],
    ['restart', [], undefined, 'Restart only', 'Unknown', false],
    ['ram_mirror', gaps, { ...ram, available: true }, 'Configured', 'Conflicting reports', true],
    ['off', [], { available: true, blockers: [], missing_evidence: [] }, 'Disabled', 'Available according to controller', false],
    ['ram_mirror', gaps, ram, 'Configured', 'Unavailable', true],
  ]) {
    overrides.set(key, [{ ...policy, mode, missing_evidence, ram_mirror }])
    await refresh.press('Enter')
    await view.getByText('RAM mirroring · ' + label).waitFor()
    await view.getByText('Controller prerequisites · ' + availability).waitFor()
    assert.equal(await view.getByText(/Current CoreSAN quorum proof missing/).count(), Number(missing))
    await view.getByText(/Live replication is unconfirmed/).waitFor()
    assert(await refresh.evaluate(el => el === document.activeElement))
    assert.equal(await main.getByLabel('Change policy').locator('option[value="ram_mirror"]').count(), 0)
    await checkWidth(page)
  }
  console.log(page.viewportSize().width, 'quorum evidence, historical acknowledgement, policy and current prerequisites')
}

async function refreshHostInventory(page, button) {
  const mobile = page.viewportSize().width < 1024
  if (mobile) await button('Open navigation').press('Enter')
  await button('Manage').press('Enter')
  const inventory = page.waitForRequest(req => req.method() === 'GET' && req.url().endsWith('/api/hosts'))
  await button('Inventory').press('Enter')
  if (mobile) await page.keyboard.press('Escape')
  await inventory
}

async function haInventoryChecks(page, visit, button, overrides) {
  const key = 'vms/vm0/ha'
  const gap = { code: 'atomic_activation', host_id: 'h1', role: 'target' }
  const history = { ...datasets.tasks[0], task_type: 'vm.ha_restore', status: 'needs_review',
    details_json: JSON.stringify({ source_host: 'h0', target_host: 'h1', target_hostname: 'obsolete-host',
      missing_evidence_at_selection: [gap] }) }
  const selected = [{ ...policy, mode: 'restart', recovery_needs_review: true, missing_evidence: [gap] }]
  const current = page.getByRole('region', { name: 'Current HA check' })
  const known = current.getByText('Current destination · berlin-02 (h1)')
  const unknown = current.getByText('Current destination · Host unknown')
  overrides.set('tasks/0', [history])
  overrides.set(key, selected)
  await visit('/operations/tasks?id=0')
  await known.waitFor()
  // Keep the task object unchanged. Only changes to the host inventory can trigger a new HA read.
  let resumePoll
  overrides.set('tasks/0', new Promise(resolve => { resumePoll = resolve }))
  async function change(inventory, response) {
    overrides.set('hosts', [inventory])
    overrides.set(key, response)
    const request = page.waitForRequest(req => req.method() === 'GET' && req.url().endsWith('/api/' + key))
    await refreshHostInventory(page, button)
    await request
  }
  try {
    for (const inventory of [[hosts[0]], [hosts[0], { ...hosts[1], maintenance_mode: true }],
      [hosts[0], { ...hosts[1], status: 'offline' }], [hosts[0], { ...hosts[1], connection_state: 'disconnected' }]]) {
      let release
      await change(inventory, new Promise(resolve => { release = resolve }))
      await current.getByText('Current destination · Checking…').waitFor()
      assert.equal(await known.count(), 0)
      release(selected)
      await unknown.waitFor()
      await change(hosts, selected)
      await known.waitFor()
    }
    let late
    await change([hosts[0], { ...hosts[1], status: 'maintenance' }], new Promise(resolve => { late = resolve }))
    await current.getByText('Current destination · Checking…').waitFor()
    await change([hosts[0]], selected)
    await unknown.waitFor()
    let fresh
    await change(hosts, new Promise(resolve => { fresh = resolve }))
    late(selected)
    await current.getByText('Current destination · Checking…').waitFor()
    assert.equal(await current.getByText(/berlin-02|obsolete-host/).count(), 0)
    fresh([{ ...selected[0], missing_evidence: [{ ...gap, host_id: null }] }])
    await unknown.waitFor()
    await page.getByText('Recorded destination · h1').waitFor()
    await checkWidth(page)
  } finally { resumePoll([history]) }
  console.log(page.viewportSize().width, 'task poll held, live HA destination invalidated on removal, maintenance and offline')
}

async function haTargetChecks(page, visit, button, overrides) {
  const key = 'vms/vm0/ha'
  const main = page.locator('main')
  const firmware = { code: 'verify_persistent_firmware_state', role: 'target', host_id: 'h1' }
  const selected = { ...policy, mode: 'restart', recovery_needs_review: true, missing_evidence: [firmware] }
  const unavailable = { ...selected, missing_evidence: [
    { ...firmware, host_id: null }, { role: 'target', host_id: null, code: 'target_unavailable' },
    { role: 'target', host_id: null, code: 'receipt_verify', slot: 0 }] }
  const history = { ...datasets.tasks[0], task_type: 'vm.ha_restore', status: 'needs_review',
    details_json: JSON.stringify({ source_host: 'h0', target_host: 'h1', target_hostname: 'obsolete-host',
      confirmed: true, missing_evidence_at_selection: [firmware] }) }
  overrides.set('tasks/0', [history])
  let release
  overrides.set(key, new Promise(resolve => { release = resolve }))
  await visit('/operations/tasks?id=0')
  await main.getByText('Recorded destination · h1').waitFor()
  await main.getByText('Current destination · Checking…').waitFor()
  assert.equal(await main.getByText(/obsolete-host|berlin-02/).count(), 0)
  overrides.set(key, [selected])
  release([selected])
  await main.getByText('Current destination · berlin-02 (h1)').waitFor()
  overrides.set(key, [unavailable])
  await main.getByText('Current destination · Host unknown').waitFor()
  await main.getByText('Recorded destination · h1').waitFor()
  assert.equal(await main.getByText(/obsolete-host|berlin-02/).count(), 0)
  await checkWidth(page)
  overrides.set(key, [selected])
  await visit('/vms/vm0')
  await button('HA policy').press('Enter')
  await main.getByText('HA destination · berlin-02 (h1)').waitFor()
  overrides.set(key, new Promise(resolve => { release = resolve }))
  const requested = () => page.waitForRequest(req => req.method() === 'GET' && req.url().endsWith('/api/' + key))
  const old = requested()
  await button('Refresh HA').press('Enter')
  await old
  await main.getByText('Loading HA policy…').waitFor()
  assert.equal(await main.getByText(/berlin-02/).count(), 0)
  overrides.set('hosts', [[hosts[0], { ...hosts[1], maintenance_mode: true }]])
  overrides.set(key, [unavailable])
  const refreshed = requested()
  const mobile = page.viewportSize().width < 1024
  if (mobile) await button('Open navigation').press('Enter')
  await button('Manage').press('Enter')
  await button('Inventory').press('Enter')
  if (mobile) await page.keyboard.press('Escape')
  await refreshed
  await main.getByText('HA destination · Host unknown').waitFor()
  release([selected])
  await main.getByText('Destination · Host unknown · Disk slot 0').waitFor()
  await main.getByText(/Activation is uncertain/).waitFor()
  assert(await main.getByLabel('Change policy').isDisabled())
  assert.equal(await main.getByText(/berlin-02|obsolete-host/).count(), 0)
  await checkWidth(page)
  console.log(page.viewportSize().width, 'historical selection separated from current HA target during maintenance')
}

async function firmwareChecks(page, visit, button, overrides) {
  const key = 'vms/vm0/ha'
  const diagnosis = 'vms/vm0/migration/status'
  const code = 'verify_persistent_firmware_state'
  const side = host_id => ({ host_id, observation: null, error: 'not_connected' })
  const gap = { code, role: 'target', host_id: 'h1' }
  const main = page.locator('main')
  const panel = main.getByRole('region', { name: 'Persistent firmware' })
  const open = button('Open migration diagnosis')
  overrides.set(key, [{ ...policy, blockers: ['Firmware type unavailable'] }])
  await visit('/vms/vm0')
  await button('HA policy').press('Enter')
  await main.getByText('Firmware type unavailable').waitFor()
  assert.equal(await panel.count(), 0)
  assert.equal(await open.count(), 0)
  for (const host_id of ['h1', null]) {
    const evidence = [{ ...gap, host_id }]
    overrides.set(key, [{ ...policy, mode: 'restart', missing_evidence: evidence,
      ram_mirror: { missing_evidence: evidence } }])
    const migrationHost = host_id ? 'historical-host' : 'h1'
    overrides.set(diagnosis, [{ vm_id: 'vm0', migration_type: 'cold', migration_id: 3,
      status: 'needs_review', migration_blocked: true, vm_operation_active: false,
      owner_host_id: 'h0', task: null, source: side('h0'), target: side(migrationHost),
      recovery: { cluster_start_blocked: true, ha_blocked: false,
        next_checks: [{ code, host_id: host_id ? migrationHost : null }] } }])
    await button('Refresh HA').press('Enter')
    const expected = host_id ? 'berlin-02 (h1)' : 'Host unknown'
    await panel.getByText('HA destination · ' + expected, { exact: true }).waitFor()
    assert.equal(await main.getByText(/Unrecognized requirement/).count(), 0)
    await checkWidth(page)
    await open.press('Enter')
    await page.waitForFunction(() => document.activeElement?.id === 'migration-diagnosis')
    await main.getByText('HA firmware destination · ' + expected).waitFor()
    await main.locator('li').filter({ hasText: 'Firmware destination · ' + (host_id ? migrationHost : 'Host unknown') }).waitFor()
    assert.equal(await button('Power On').count(), 0)
    await checkWidth(page)
    await button('HA policy').press('Enter')
    await panel.waitFor()
  }
  overrides.delete(key)
  overrides.delete(diagnosis)
  console.log(page.viewportSize().width, 'firmware destination, null host, older inventory and separate migration context')
}

async function closeChecks(page, visit, button, overrides) {
  const key = 'vms/vm0/ha'
  const diagnosis = 'vms/vm0/migration/status'
  const gap = { role: 'source', code: 'verify_coresan_flush_and_close', host_id: 'h0' }
  const main = page.locator('main')
  const hold = main.getByRole('region', { name: 'CoreSAN handover' })
  overrides.set(key, [{ ...policy, missing_evidence: [gap], ram_mirror: { missing_evidence: [gap] } }])
  await visit('/vms/vm0')
  await button('HA policy').press('Enter')
  await hold.getByText('Migration source · berlin-01 (h0)').waitFor()
  for (const host_id of [null, 'h1', 'host-' + 'w'.repeat(140)]) {
    const gaps = host_id === 'h1' ? [gap, { ...gap, host_id }] : [{ ...gap, host_id }]
    overrides.set(key, [{ ...policy, mode: 'restart', missing_evidence: gaps }])
    await button('Refresh HA').press('Enter')
    await hold.getByText('Migration source · ' + (host_id?.startsWith('host-') ? host_id : 'Host unknown')).waitFor()
    for (const action of ['Power On', 'Cold migrate', 'Save policy']) assert.equal(await button(action).count(), 0)
    await checkWidth(page)
  }
  await button('General').press('Enter')
  // The diagnosis tab also hides power controls. Wait for the general
  // view to render its actual hold before testing it and switching back.
  await main.getByRole('heading', { name: 'Recent Activity' }).waitFor()
  await openHold(page, 'close')
  await hold.waitFor()
  overrides.set(diagnosis, noMigration)
  await button('Open migration diagnosis').press('Enter')
  await page.waitForFunction(() => document.activeElement?.id === 'migration-diagnosis')
  await page.keyboard.press('Tab')
  assert(await button('Refresh diagnosis').evaluate(el => el === document.activeElement))
  assert.equal(await button('Power On').count(), 0)
  await page.getByText('No cold migration found for this VM.').waitFor()
  overrides.delete(diagnosis)
  overrides.delete(key)
}

async function protectionChecks(page, visit, button, overrides, requests, setRole) {
  const key = 'vms/vm0/ha'
  const vm = '/vms/vm0'
  const host = '/cluster/hosts/h0'
  const dialog = page.getByRole('dialog')
  const closeWithEscape = async opener => {
    await page.keyboard.press('Escape')
    await dialog.waitFor({ state: 'hidden' })
    assert(await opener.evaluate(el => document.activeElement === el))
  }
  setRole('operator')
  await visit(vm)
  await button('HA information').press('Enter')
  await page.getByText('Inventory protection flag · Unknown').waitFor()
  assert.equal(await button('Save policy').count(), 0)
  const history = { ...datasets.tasks[0], id: 'recovery', task_type: 'vm.ha_restore', status: 'needs_review' }
  const selection = { source_host: 'h0', target_host: 'h1', missing_evidence_at_selection: [
    { role: 'source', host_id: 'h0', code: 'disk_inventory', slot: 1 },
    { role: 'target', host_id: 'h1', code: 'receipt_verify', slot: 0 },
  ] }
  overrides.set('tasks/recovery', [{ ...history, details_json: JSON.stringify(selection) }])
  await visit('/operations/tasks?id=recovery')
  await page.getByText('Source · h0 · Disk slot 1').waitFor()
  await page.getByText('Destination · h1 · Disk slot 0').waitFor()
  await page.getByText(/Do not start either copy or retry recovery/).waitFor()
  await checkWidth(page)
  for (const raw of [null, '{', JSON.stringify({ ...selection, target_host: 'other' })]) {
    overrides.set('tasks/recovery', [{ ...history, details_json: raw }])
    await visit('/operations/tasks?id=recovery')
    await page.getByText(/Detailed evidence is unavailable/).waitFor()
    assert.equal(await page.getByText(/Disk slot 0/).count(), 0)
  }
  overrides.delete('tasks/recovery')
  await visit(host)
  const preview = button('Maintenance impact')
  await preview.press('Enter')
  await dialog.getByText(/Read-only preview/).waitFor()
  await dialog.getByText('3 assigned · 2 running').waitFor()
  assert(await button('Close').evaluate(el => el === document.activeElement))
  await page.keyboard.press('Tab')
  await page.keyboard.press('ArrowDown')
  await dialog.getByText(/No VM is moved/).waitFor()
  assert.equal(await button('Confirm maintenance').count(), 0)
  await checkWidth(page)
  await closeWithEscape(preview)
  assert.deepEqual(requests, [])

  setRole('admin')
  overrides.set(key, [{ vm_id: 'vm0', mode: 'restart' }])
  await visit(vm)
  await button('HA policy').press('Enter')
  await page.getByText(/Incomplete policy/).waitFor()
  const select = page.getByLabel('Change policy')
  assert(await select.isDisabled())
  const refresh = button('Refresh HA')
  overrides.set(key, [{ ...policy, mode: 'restart', recovery_needs_review: true,
    missing_evidence: [{ role: 'target', code: 'exclusive_writer', host_id: 'host-' + 'a'.repeat(90), slot: 0 }],
    ram_mirror: { blockers: [], missing_evidence: [{ role: 'source', code: 'coresan_identity', host_id: null, slot: 2 }] },
  }])
  await refresh.press('Enter')
  await page.getByText(/Activation is uncertain/).waitFor()
  await page.getByText(/Disk slot 0/).waitFor()
  await page.getByText('Proof of exclusive disk write access').waitFor()
  assert(await refresh.evaluate(el => el === document.activeElement))
  assert(await select.isDisabled())
  await page.getByText('RAM mirroring prerequisites').press('Enter')
  await page.getByText('Source · Host unknown · Disk slot 2').waitFor()
  assert.equal(await select.locator('option[value="ram_mirror"]').count(), 0)
  await checkWidth(page)
  overrides.set(key, [{ ...policy, vm_id: 'other' }])
  await refresh.press('Enter')
  await page.getByText(/Cannot read HA policy/).waitFor()
  overrides.set(key, [policy])
  await refresh.press('Enter')
  await select.selectOption('restart')
  await page.getByText(/Missing isolation or disk evidence/).waitFor()
  overrides.set(key + ':write', [{ ...policy, requested_mode: 'restart', blockers: ['HA conflict'],
    missing_evidence: [{ code: 'host_fence', role: 'source', host_id: 'h0' }] }, 409])
  await button('Save policy').press('Enter')
  await page.getByText('Proof that the source host is isolated').waitFor()
  overrides.set(key + ':write', [{}, 503])
  await button('Save policy').press('Enter')
  await page.getByText(/Change could not be confirmed/).waitFor()
  assert(await select.isDisabled())
  overrides.delete(key + ':write')
  await haVmSwitch(page, visit, button, overrides)
  overrides.delete(key)

  await visit(host)
  const enter = button('Enter Maintenance')
  await enter.press('Enter')
  await dialog.getByText(/Remote cold migration requires confirmed stopped VMs/).waitFor()
  const confirm = button('Confirm maintenance')
  assert(await confirm.isDisabled())
  await dialog.getByRole('checkbox').check()
  await page.getByLabel('Shut down running VMs').check()
  assert(await confirm.isDisabled())
  await dialog.getByRole('checkbox').check()
  overrides.set('hosts/h0/maintenance:write', [{}, 503])
  await confirm.press('Enter')
  await dialog.getByText(/Maintenance change unconfirmed/).waitFor()
  await closeWithEscape(enter)
  await enter.press('Enter')
  await dialog.getByRole('checkbox').check()
  overrides.set('hosts/h0/maintenance:write', [{ ok: true, mode: 'migrate' }])
  overrides.set('hosts', [[{ ...hosts[0], maintenance_mode: true }, hosts[1]]])
  await confirm.press('Enter')
  await page.getByText(/Background work may still fail/).waitFor()
  const exit = button('Exit Maintenance')
  await exit.press('Enter')
  await dialog.getByText(/does not move VMs back/).waitFor()
  assert(await button('Confirm exit').isDisabled())
  await closeWithEscape(exit)
  assert.deepEqual(requests.filter(([, , method]) => method !== 'GET'), [
    ['admin', key, 'PUT', { mode: 'restart' }], ['admin', key, 'PUT', { mode: 'restart' }],
    ['admin', 'hosts/h0/maintenance', 'POST', { mode: 'shutdown' }],
    ['admin', 'hosts/h0/maintenance', 'POST', { mode: 'migrate' }],
  ])
  overrides.delete('hosts')
  overrides.delete('hosts/h0/maintenance:write')
  console.log(page.viewportSize().width, 'HA evidence, maintenance preview, admin confirmation and keyboard focus')
}

async function haVmSwitch(page, visit, button, overrides) {
  const first = 'vms/vm0/ha'
  const second = 'vms/vm1/ha'
  const store = datasets['storage/datastores'][0]
  overrides.set('storage/datastores', [[
    store, { ...store, id: 'ds2', mount_path: '/vmm/san/data', name: 'Data' },
    { ...store, id: 'ds3', mount_path: '/vmm/san/data', cluster_id: 'other', name: 'Foreign' },
    ...['ds4', 'ds5'].map(id => ({ ...store, id, mount_path: '/vmm/san/collision', name: id })),
  ]])
  overrides.set('vms/vm1', [{ vm: { ...vms[1], state: 'stopped' }, config: { ...vms[1],
    disk_images: ['/vmm/san/data/new.raw', '/vmm/san/archive-copy/new.raw', '/vmm/san/collision/disk', '/vmm/san/archive/../old'] } }])
  const writeGaps = [0, 1, 2, 3].map(slot => ({ role: 'target', code: 'exclusive_writer', host_id: 'h0', slot }))
  const current = { ...policy, vm_id: 'vm1', mode: 'restart', ha_protected: true, blockers: ['Gateway protection blocked'],
    missing_evidence: [{ role: 'source', code: 'host_fence', host_id: 'h1' }, ...writeGaps] }
  const main = page.locator('main')
  let release
  overrides.set(first, new Promise(resolve => { release = resolve }))
  overrides.set(second, [current])
  await visit('/vms/vm0')
  const started = page.waitForRequest(req => req.url().endsWith(first))
  await button('HA policy').press('Enter')
  await started
  await page.getByText('Loading HA policy…').waitFor()
  if (page.viewportSize().width < 1024) await button('Open navigation').press('Enter')
  await expandClusterInventory(page)
  await page.locator('aside').getByTitle('gateway', { exact: true }).press('Enter')
  await page.waitForURL('**/vms/vm1')
  await main.getByRole('heading', { name: 'gateway', exact: true }).waitFor()
  await button('HA policy').press('Enter')
  await page.getByText('Gateway protection blocked').waitFor()
  release([{ ...policy, blockers: ['Stale VM response'] }])
  await main.locator('a[href="/cluster/hosts/h1"]').getByText('berlin-02').waitFor()
  const datastore = main.locator('a[href="/cluster/datastores?id=ds2"]')
  await datastore.waitFor()
  assert.equal(await datastore.count(), 1)
  assert.equal(await main.getByText('Datastore unknown').count(), 3)
  assert.equal(await main.getByText('Stale VM response').count(), 0)
  assert.equal(await page.getByLabel('Change policy').inputValue(), '')
  await checkWidth(page)
  overrides.set(second, [{ ...current, missing_evidence: [{ role: 'source', host_id: 'h0', code: 'host_fence' }] }])
  await button('Refresh HA').press('Enter')
  await page.getByText(/Evidence does not match/).waitFor()
  assert(await page.getByLabel('Change policy').isDisabled())
  assert.equal(await datastore.count(), 0)
  overrides.set(second, [{ ...current, missing_evidence: [{ ...writeGaps[0], slot: -1 }] }])
  await button('Refresh HA').press('Enter')
  await page.getByText(/Detailed evidence is unavailable/).first().waitFor()
  assert(await page.getByLabel('Change policy').isDisabled())
  overrides.set(second, [{ ...policy, blockers: ['Wrong VM'] }])
  await button('Refresh HA').press('Enter')
  await page.getByText(/Cannot read HA policy/).waitFor()
  assert.equal(await main.getByText('Wrong VM').count(), 0)
  overrides.delete('vms/vm1')
  overrides.delete(second)
  overrides.delete('storage/datastores')
}

async function setupChecks(page, visit, button, overrides, responses, posts) {
  const name = page.getByLabel('Cluster name')
  const password = page.getByLabel('Password', { exact: true })
  const address = page.getByLabel('Host address', { exact: true })
  const admin = page.getByLabel('Host administrator', { exact: true })
  const registration = button('Register Host')
  const next = () => button('Next').press('Enter')
  const server = 'https://node.example:8443'
  const other = 'https://node2.example:8443'
  const newCluster = { id: 'c2', name: 'West' }
  const { width } = page.viewportSize()
  posts.length = 0
  overrides.set('clusters', [{}, 503])
  await visit('/cluster/setup')
  await page.getByText(/Cannot load clusters/).waitFor()
  overrides.set('clusters', [[]])
  await button('Reload clusters').press('Enter')
  await name.fill('West')
  await next()
  await address.fill(server + '/wrong-path')
  await next()
  await page.getByText(/Enter an HTTPS host address/).waitFor()
  await address.fill(server)
  await next()
  await page.getByText('Enter the host administrator and password.').waitFor()
  await admin.fill('lab-admin')
  await password.fill('mock')
  await next()
  responses.push([{ id: 'c2' }], [{ error: 'Cannot reach host: internal diagnostic' }, 502])
  overrides.set('clusters', [[newCluster]])
  await button('Create cluster and register host').press('Enter')
  await page.getByText(/controller could not contact/).waitFor()
  assert.equal(await page.getByText(/internal diagnostic/).count(), 0)
  assert.equal(await address.inputValue(), server)
  assert.equal(await admin.inputValue(), 'lab-admin')
  assert.equal(await password.inputValue(), '')
  await checkWidth(page)
  await address.fill(other)
  await password.fill('mock')
  await next()
  responses.push([{ id: 'new-host' }])
  await button('Register host').press('Enter')
  await page.waitForURL('**/cluster/detail/c2')
  assert.deepEqual(posts, [['clusters', 'West'], ['hosts', server, 'c2'], ['hosts', other, 'c2']])

  posts.length = 0
  overrides.set('clusters', [[{ id: 'broken' }]])
  overrides.set('discovery/servers', [{}, 503])
  await visit('/cluster/hosts/add?cluster=missing')
  await page.getByText(/Cannot load clusters/).waitFor()
  await page.getByText(/Discovery unavailable/).waitFor()
  assert.equal(await button('Create Cluster').count(), 0)
  const input = page.getByLabel('Host Address', { exact: true })
  await input.fill(server)
  overrides.set('clusters', [[newCluster]])
  await button('Reload clusters').press('Enter')
  await page.getByText(/This cluster is unavailable/).waitFor()
  assert(await registration.isDisabled())
  assert.equal(await input.inputValue(), server)
  await page.getByLabel('Cluster', { exact: true }).selectOption('c2')
  await input.fill(server + ', ')
  await registration.press('Enter')
  await page.getByText(/Check every comma-separated entry/).waitFor()
  await input.fill(server + ', ' + other)
  await page.getByLabel('Username', { exact: true }).fill('lab-admin')
  await registration.press('Enter')
  await page.getByText('Enter the host administrator and password.').waitFor()
  assert.deepEqual(posts, [])
  await password.fill('mock')
  responses.push([{ id: 'node1' }], 'disconnect')
  overrides.set('hosts', [{}, 503])
  await registration.press('Enter')
  await page.getByText(/Registration could not be confirmed/).waitFor()
  await page.waitForFunction(() => document.activeElement.getAttribute('role') === 'alert')
  assert.equal(await input.inputValue(), other)
  assert.equal(await password.inputValue(), '')
  assert.equal(await page.getByLabel('Username', { exact: true }).inputValue(), 'lab-admin')
  await checkWidth(page)
  for (const [response, expected] of [
    [[{}, 422], /Check the host administrator name/],
    [[{}, 409], /already managed/],
    [[{}], /Registration could not be confirmed/],
  ]) {
    responses.push(response)
    await password.fill('mock')
    await registration.press('Enter')
    await page.getByText(expected).waitFor()
    assert.equal(await input.inputValue(), other)
  }
  overrides.delete('hosts')
  overrides.delete('discovery/servers')
  responses.push([{ id: 'node2' }])
  await password.fill('mock')
  await registration.press('Enter')
  await page.waitForURL('**/cluster/hosts')
  assert.deepEqual(posts, [['hosts', server, 'c2'], ...Array(5).fill(['hosts', other, 'c2'])])

  overrides.set('clusters', [[]])
  await visit('/cluster/setup')
  await name.fill('West')
  await next()
  await next()
  overrides.set('clusters', [[newCluster]])
  responses.push([{}])
  await button('Create cluster').press('Enter')
  await page.getByText(/creation could not be confirmed/).waitFor()
  assert.equal(await name.inputValue(), 'West')
  await next()
  await page.getByText(/This cluster already exists/).waitFor()
  assert.deepEqual(posts.filter(([key]) => key === 'clusters'), [['clusters', 'West']])
  overrides.set('clusters', [[]])
  await visit('/cluster/hosts/add')
  await input.fill('plain.example:9444')
  await name.fill('West')
  responses.push([{ id: 'c2' }])
  await button('Create Cluster').press('Enter')
  await page.getByText(/Cluster created. Reload the inventory/).waitFor()
  assert.equal(await button('Create Cluster').count(), 0)
  overrides.set('clusters', [[newCluster]])
  await button('Reload clusters').press('Enter')
  const destination = page.getByLabel('Cluster', { exact: true })
  await destination.waitFor()
  assert.equal(await destination.inputValue(), 'c2')
  assert.equal(await input.inputValue(), 'plain.example:9444')
  await password.fill('mock')
  await registration.press('Enter')
  await page.getByText(/Only HTTP responded/).waitFor()
  await checkWidth(page)
  await input.fill('unreachable.example')
  await password.fill('mock')
  await registration.press('Enter')
  await page.getByText(/Browser detection failed/).waitFor()
  assert.equal(await input.inputValue(), 'unreachable.example')
  assert.equal(await password.inputValue(), '')
  overrides.delete('clusters')
  console.log(width, 'cluster setup and host registration, partial failure, correction and retry')
}

async function managedStartChecks(page, visit, button, overrides, posts) {
  const main = page.locator('main')
  const offline = 'CoreSAN Disk(0) requires an unambiguous online volume'
  const failedOpen = 'CoreSAN Disk(2) failed to open the native disk service: connection refused'
  for (const [path, name] of [['/machines/list', 'Power on billing-db'], ['/vms/vm0', 'Power On']]) {
    await visit(path)
    for (const [response, expected] of [
      [[{ error: JSON.stringify({ error: offline }) }, 502], /Disk slot 0 · No unique online CoreSAN volume/],
      [[{ error: failedOpen }, 502], /Disk slot 2 · CoreSAN OPEN failed/],
      [[{ ok: false, state: 'starting', error: 'Provisioning failed' }], /Host assignment unconfirmed/],
      [[{ ok: true }], /Start unconfirmed/],
    ]) {
      overrides.set('managed-start', response)
      await button(name).press('Enter')
      const alert = main.getByRole('alert').filter({ hasText: expected })
      await alert.waitFor()
      assert(await alert.evaluate(el => el === document.activeElement))
      assert.deepEqual(posts.shift(), ['vms/vm0/start', 'POST'])
      assert(await button(name).isEnabled())
      assert.equal(await main.getByText('starting', { exact: true }).count(), 0)
      if (response[1] === 502) {
        await page.keyboard.press('Tab')
        const link = alert.getByRole('link', { name: 'Open datastores' })
        assert(await link.evaluate(el => el === document.activeElement))
      }
      await checkWidth(page)
    }
  }
  overrides.delete('managed-start')
  assert.deepEqual(posts, [])
  console.log(page.viewportSize().width, 'managed start, offline CoreSAN, UDS OPEN, assignment rejected and missing state')
}

async function migrationPolling(page, visit, button, overrides) {
  const name = 'node-' + 'abcdef'.repeat(28)
  const main = page.locator('main')
  const config = { ...vms[0], bios_type: 'uefi', disk_images: ['/vmm/san/archive/billing.raw'] }
  for (const [changes, text] of [[{}, /UEFI migration is blocked/],
    [{ bios_type: 'seabios', iso_image: '/local/boot.iso' }, /ISO slot requires/],
    [{ bios_type: 'seabios', disk_images: [...config.disk_images, '/local/image'] }, /Disk slot 1 requires/]]) {
    overrides.set('vms/vm0', [{ vm: vms[0], config: { ...config, ...changes } }])
    await visit('/vms/vm0')
    await button('Cold migrate').press('Enter')
    await page.getByText(text).waitFor()
    await page.getByText(/Remote cold migration requires a confirmed stopped source/).waitFor()
    assert(await button('Next').isDisabled())
    await page.getByText(/External TPM state cannot be verified/).waitFor()
    await button('Expert mode').press('Enter')
    assert(await button('Start cold migration').isDisabled())
    await checkWidth(page)
    await page.getByRole('link', { name: 'Open VM settings' }).press('Enter')
    await page.getByRole('heading', { name: 'VM Settings', exact: true }).waitFor()
    assert.equal(new URL(page.url()).pathname, '/vms/vm0/settings')
  }
  overrides.delete('vms/vm0')
  overrides.set('hosts', [hosts.map(h => ({ ...h, hostname: name + h.id }))])
  const tasks = Array.from({ length: 50 }, (_, i) => ({ ...datasets.tasks[0], id: 'bulk-' + i }))
  overrides.set('tasks', [tasks])
  await visit('/operations/tasks')
  const last = main.getByTitle('bulk-49')
  await last.focus()
  await last.evaluate(el => el.scrollIntoView({ block: 'center' }))
  const top = await main.evaluate(el => el.scrollTop)
  assert(top > 0)
  overrides.set('tasks', [tasks.map(t => ({ ...t, progress_pct: 71 }))])
  await main.getByText('71%', { exact: true }).last().waitFor()
  assert(await last.evaluate(el => el === document.activeElement))
  assert.equal(await main.evaluate(el => el.scrollTop), top)
  const key = 'vms/vm0/migration/status'
  const side = host_id => ({ host_id, observation: null, error: 'not_connected' })
  overrides.set(key, [{ vm_id: 'vm0', migration_type: 'cold', migration_id: 1, status: 'needs_review',
    vm_operation_active: false, migration_blocked: true, owner_host_id: 'h0', task: { task_id: 'bulk-49', task_status: 'needs_review' },
    source: side('h0'), target: side('h1') }])
  overrides.set('tasks/bulk-49', [tasks[49]])
  await last.press('Enter')
  await main.getByText('Source · ' + name + 'h0 (h0)').waitFor()
  const refresh = button('Refresh diagnosis')
  await refresh.focus()
  const position = await main.evaluate(el => el.scrollTop)
  overrides.set('tasks/bulk-49', [{ ...tasks[49], status: 'needs_review' }])
  await main.locator('td').getByText(/needs review/i).first().waitFor()
  await main.getByText('Destination · ' + name + 'h1 (h1)').waitFor()
  assert(await refresh.evaluate(el => el === document.activeElement))
  assert.equal(await main.evaluate(el => el.scrollTop), position)
  await checkWidth(page)
  for (const k of ['hosts','tasks','tasks/bulk-49',key]) overrides.delete(k)
  console.log(page.viewportSize().width, 'UEFI, mixed storage, 50 tasks, long hosts, polling, scroll and focus')
}

async function migrationChecks(page, visit, button, overrides) {
  const key = 'vms/vm0/migration/status'
  const side = host => ({
    host_id: host, error: null, fence_matches_task: null,
    observation: { node: host, vm: 'vm0', defined: true, runtime: 'stopped', fence: { state: 'unknown' } },
  })
  const steps = ['reserved', 'target_absent', 'check_target_intent', 'target_checked',
    'check_source_intent', 'source_checked', 'preflight_running', 'stop_intent', 'stop_accepted',
    'source_stopped', 'fence_intent', 'source_fenced', 'install_intent', 'target_installed',
    'target_assigned', 'start_intent', 'start_accepted', 'target_running', 'retire_intent', 'source_retired']
  const journal = sequence => ({ format: 'v1', entries: sequence.map((step, i) =>
    ({ seq: i + 1, step, recorded_at: '2026-03-01T10:01:00.000Z' })) })
  const source = side('h0')
  source.observation.fence = { state: 'held', task: 'older-task' }
  source.fence_matches_task = true
  const target = side('h1')
  target.observation.runtime = 'absent'
  const data = {
    migration_type: 'cold', migration_id: 7, vm_id: 'vm0', status: 'needs_review',
    migration_blocked: true, vm_operation_active: false, owner_host_id: 'h0',
    task: { task_id: 'older-task', task_status: 'failed', progress_pct: 45 },
    source, target, last_confirmed_step: 'source_fenced', pending_step: 'install',
    ack_journal: journal(steps.slice(0, 13)),
  }
  if (process.argv.includes('--migration') && process.argv.includes('--disk-link')) {
    const de = page.viewportSize().width === 320
    await page.addInitScript(lang => Object.defineProperty(navigator, 'language', { value: lang }), de ? 'de-DE' : 'en-US')
    const main = page.locator('main')
    const link = main.getByRole('link', { name: de ? 'Datenträger schreibgeschützt prüfen' : 'Review disks in read-only view' })
    const help = main.getByText(de ? /Vergleichen Sie die vollständigen Pfade/ : /Compare the full paths/)
    const legacy = 'Disk inventory: assigned disk missing from the VM slots'
    const code = 'assigned_disk_missing_from_vm_slots'
    const localized = de ? 'Zuordnung fehlt' : 'Assigned image missing'
    async function checkReason(fields, expected, vm = 'vm0') {
      overrides.set(key, [{ ...data, vm_id: vm, recovery: { cluster_start_blocked: true, ha_blocked: false,
        next_checks: [{ code: 'preserve_legacy_storage_and_review_ownership', host_id: null }], ...fields } }])
      const snapshot = main.getByText(/Snapshot retrieved/)
      if (await snapshot.count()) {
        const previous = await snapshot.elementHandle()
        await button('Refresh diagnosis').press('Enter')
        await page.waitForFunction(old => !old.isConnected, previous)
        await previous.dispose()
      } else await visit('/vms/vm0?tab=migration')
      await snapshot.waitFor()
      if (vm !== 'vm0') await main.getByText(/Inconsistent migration data/).waitFor()
      else if (fields.storage_blocker?.trim()) {
        await main.getByText('Storage blocker · ' + fields.storage_blocker, { exact: true }).waitFor()
        await main.getByText(/Cluster start · Blocked/).waitFor()
      }
      assert.equal(await main.locator('a[href$="?tab=storage"]').count(), Number(expected))
      assert.equal(await help.count(), Number(expected))
      if (expected) assert.equal(await link.getAttribute('href'), '/vms/vm0?tab=storage')
    }
    const back = process.argv.includes('--migration-disk-back')
    if (!back) {
      await checkReason({ storage_blocker: legacy }, true)
      await checkReason({ storage_blocker: legacy + '.' }, false)
      for (const storage_blocker_code of [null, '', ' ', 'unknown']) {
        await checkReason({ storage_blocker: legacy, storage_blocker_code }, false)
      }
      for (const storage_blocker of [null, '', '   ']) {
        await checkReason({ storage_blocker, storage_blocker_code: code }, false)
      }
      await checkReason({ storage_blocker: localized, storage_blocker_code: code }, false, 'vm1')
    }
    await checkReason({ storage_blocker: localized, storage_blocker_code: code }, true)
    await checkWidth(page)
    await link.press('Enter')
    await page.waitForURL(new URL('/vms/vm0?tab=storage', page.url()).href)
    await main.locator('#vm-disks:focus').waitFor()
    await main.getByText('/vmm/san/archive/billing.raw', { exact: true }).waitFor()
    await checkWidth(page)
    if (back) {
      await page.goBack()
      await page.waitForURL(new URL('/vms/vm0?tab=migration', page.url()).href)
      await main.getByRole('heading', { name: 'billing-db', exact: true }).waitFor()
      await main.getByText('Storage blocker · ' + localized, { exact: true }).waitFor()
      assert.equal(await link.getAttribute('href'), '/vms/vm0?tab=storage')
      const heading = main.locator('#migration-diagnosis:focus')
      await heading.waitFor()
      assert(await heading.evaluate(el => {
        const r = el.getBoundingClientRect()
        const area = el.closest('main').getBoundingClientRect()
        return r.top >= Math.max(0, area.top) && r.bottom <= Math.min(innerHeight, area.bottom) &&
          el.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2))
      }), 'Returned diagnosis heading obscured')
      await page.keyboard.press('Tab')
      await button('Refresh diagnosis').and(page.locator(':focus')).waitFor()
      await checkWidth(page)
    }
    return
  }
  const refresh = button('Refresh diagnosis')
  async function show(payload, message, code = 200) {
    overrides.set(key, [payload, code])
    await refresh.press('Enter')
    await page.getByText(message).first().waitFor()
    assert(await refresh.evaluate(el => el === document.activeElement))
    await checkWidth(page)
  }
  const { width } = page.viewportSize()
  overrides.set(key, noMigration)
  await visit('/vms/vm0')
  await button('Migration diagnosis').press('Enter')
  await page.getByText('No cold migration found for this VM.').waitFor()
  for (const name of ['Storage', 'Network', 'Logs', 'HA information', 'Refresh diagnosis']) {
    await page.keyboard.press('Tab')
    assert(await page.getByRole('main').getByRole('button', { name, exact: true }).evaluate(el => el === document.activeElement), 'Expected focus on ' + name)
  }
  const stop = { ...data, last_confirmed_step: 'preflight_running', pending_step: 'stop',
    ack_journal: journal(steps.slice(0, 8)), recovery: { cluster_start_blocked: true, ha_blocked: false,
      next_checks: [{ code: 'verify_coresan_flush_and_close', host_id: 'h0' }] } }
  const checkpoint = { checkpoint_id: '32a0f410-b66b-40cb-82ac-5495aabc05cf', stop_seq: 8,
    target_prepared: true, source_closed: false, target_verified: false }
  await show({ ...stop, stop_checkpoint: checkpoint }, 'Source FLUSH and CLOSE · Awaiting confirmation')
  await page.getByText('Destination preparation · Confirmed').waitFor()
  await page.getByText(/Verify final CoreSAN FLUSH and CLOSE/).waitFor()
  await show({ ...stop, stop_checkpoint: { ...checkpoint, source_closed: true } }, 'Source FLUSH and CLOSE · Confirmed')
  await page.getByText('Destination verification · Awaiting confirmation').waitFor()
  await show({ ...data, stop_checkpoint: { ...checkpoint, source_closed: true, target_verified: true } }, 'Destination verification · Confirmed')
  await show({ ...stop, stop_checkpoint: { ...checkpoint, stop_seq: 9 } }, /Stop checkpoint inconsistent/)
  assert.equal(await page.getByText('Destination verification · Confirmed').count(), 0)
  await show(data, 'Source start lock acknowledged')
  assert.equal(await page.getByRole('region', { name: 'CoreSAN stop checkpoint' }).count(), 0)
  assert.equal(await button('Power On').count(), 0)
  assert.equal(await button('Cold migrate').count(), 0)
  if (width === 320 || process.argv.includes('--close')) { overrides.delete(key); return data }
  await page.getByText('Source · berlin-01 (h0)').waitFor()
  await page.getByText('Install destination definition · No acknowledgement yet').waitFor()
  await page.getByText(/Absent. This does not confirm a stop/).waitFor()
  await page.getByText(/Do not start either copy/).waitFor()
  await page.getByText(/Held by this task/).waitFor()
  await page.getByRole('link', { name: 'View migration task' }).press('Enter')
  await page.getByText('Task ID older-task').waitFor()
  await page.getByText('Manual review required', { exact: false }).waitFor()
  await checkWidth(page)
  const recovery = { cluster_start_blocked: true, ha_blocked: true, next_checks: [
    { code: 'inspect_ha_task', host_id: null },
    { code: 'verify_install_receipt', host_id: 'h1' },
    { code: 'investigate_dual_writer_risk', host_id: null },
  ] }
  const receipt = { node: 'h1', vm: 'vm0', task: 'older-task', cold_v1: 'install' }
  const observed = { ...target, local_start: 'possible', receipt_matches_task: true,
    observation: { ...target.observation, runtime: 'stopped', writer_handoff_pending: false, fence: { state: 'clear' }, receipt } }
  await show({ ...data, recovery, target: observed }, /HA is blocking this VM/)
  await page.getByText(/berlin-02 .*Check the agent receipt for installation/).waitFor()
  await page.getByText(/Possible simultaneous disk writers/).waitFor()
  await page.getByText(/Technically possible. No authorization implied/).waitFor()
  const binding = { code: 'verify_coresan_uds_binding', host_id: 'h1', slot: { disk: 2 } }
  await show({ ...data, recovery: { ...recovery, firmware_blocker: 'UEFI NVRAM unavailable', next_checks: [
    binding, { ...binding, host_id: 'h0', slot: 'iso' }, { code: 'verify_persistent_firmware_state', host_id: 'h1' },
  ] } }, 'Firmware blocker · UEFI NVRAM unavailable')
  await page.getByText(/berlin-02 .*Disk slot 2 .*Verify the CoreSAN socket/).waitFor()
  await page.getByText(/berlin-01 .*ISO .*Verify the CoreSAN socket/).waitFor()
  await show({ ...data, recovery: { ...recovery, storage_blocker: 'Volume identity mismatch', next_checks: [
    { code: 'preserve_legacy_storage_and_review_ownership', host_id: null },
  ] } }, 'Storage blocker · Volume identity mismatch')
  await show({ ...data, recovery: { ...recovery, next_checks: [{ ...binding, slot: { disk: -2 } }] } }, /Controller checks unavailable/)
  await show({ ...data, recovery, target: observed }, /HA is blocking this VM/)
  await page.getByText(/Agent receipt · install · this task/).waitFor()
  await page.getByText(/Install destination definition · No acknowledgement yet/).waitFor()
  await show({ ...data, recovery: { ...recovery, cluster_start_blocked: false },
    target: { ...observed, receipt_matches_task: false } }, /Agent receipt · Inconsistent/)
  await page.getByText(/Controller checks unavailable or inconsistent/).waitFor()
  await show({ ...data, task: { ...data.task, task_id: 'newer-task' } }, /cannot be matched to this task/)
  assert.equal(await page.getByText('Source start lock acknowledged').count(), 0)
  const legacy = { ...data, ack_journal: { format: 'legacy' }, last_confirmed_step: 'source_stopped', pending_step: null }
  await show(legacy, 'Source confirmed stopped')
  await page.getByText(/Legacy task checkpoint only/).waitFor()
  await show({ ...legacy, last_confirmed_step: null }, await journalTitle(page))
  assert.equal(await page.getByText('Source confirmed stopped').count(), 0)
  const gap = journal(steps.slice(0, 13))
  gap.entries[4].seq = 6
  for (const diff of [
    { ack_journal: gap }, { ack_journal: journal([]) }, { ack_journal: { format: 'unavailable' } },
    { pending_step: 'start' }, { last_confirmed_step: 'target_installed' },
  ]) {
    await show({ ...data, ...diff }, await journalTitle(page))
    assert.equal(await page.getByText(/Install destination definition/).count(), 0)
  }
  await show({ ...data, source: { ...source, observation: null, error: 'not_connected' } }, /Host disconnected/)
  await page.getByText(/Absent. This does not confirm a stop/).waitFor()
  await show({ ...data, target: { ...target, observation: { ...target.observation, vm: 'wrong' } } }, /No reliable host observation/)
  const running = host => ({ ...host, observation: { ...host.observation, runtime: 'running' } })
  await show({ ...data, source: running(source), target: running(target) },
    await page.evaluate(() => navigator.language.startsWith('de')) ? /Beide Hosts melden eine aktive VM/ : /Both hosts report an active VM/)
  await show({ ...data, pending_step: null, ack_journal: journal(steps.slice(0, 17)), last_confirmed_step: 'start_accepted' },
    /Start request accepted. Running state not confirmed/)
  await show({ ...data, pending_step: null, ack_journal: journal(steps), last_confirmed_step: 'source_retired' }, 'Source definition retired')
  await page.getByText(/Do not start either copy/).waitFor()
  const stopped = [...steps.slice(0, 6), 'preflight_stopped', ...steps.slice(9, 15), 'target_stopped', ...steps.slice(18)]
  await show({ ...data, ack_journal: journal(stopped), status: 'completed', migration_blocked: false,
    task: { ...data.task, task_status: 'completed', progress_pct: 100 }, owner_host_id: 'h1',
    pending_step: null, last_confirmed_step: 'source_retired' }, 'Source definition retired')
  await page.getByText('No pending request recorded').waitFor()
  await show({ ...data, target: source }, /Inconsistent migration data/)
  await show({ ...data, migration_blocked: false }, /Inconsistent migration data/)
  await show({ ...data, task: null }, /cannot be matched to this task/)
  await show({}, /Migration records changed/, 409)
  await show({}, /Operator access is required/, 403)
  await show({}, /Cannot load migration diagnosis/, 503)
  assert.equal(await page.getByText('Source definition retired').count(), 0)
  console.log(width, 'migration diagnosis, keyboard, history, task identity and conflicts')
  // The next independent request starts without a prior migration hold.
  overrides.delete(key)
  return data
}

async function diskConflictChecks(page, visit, button, overrides, posts) {
  const volume = { id: datasets['storage/datastores'][0].mount_source.slice('coresan://'.length),
    name: 'archive', status: 'online', total_bytes: 100 * GiB, free_bytes: 70 * GiB }
  const scope = { cluster_id: 'c1', volume_name: volume.name }
  const base = 'san/volumes/' + volume.id
  const allocate = base + '/allocate-disk'
  const root = base + '/browse'
  const folder = root + '/existing'
  overrides.set('san/volumes:c1', [[volume]])
  overrides.set(root, [[{ name: 'prior.raw', is_dir: false, size_bytes: GiB }]])
  await visit('/vms/create')
  await page.getByLabel('Machine Name').fill('existing')
  await page.getByLabel('Cluster', { exact: true }).selectOption('c1')
  for (let i = 0; i < 3; i++) await button('Next').press('Enter')
  const create = button('Create SAN Disk')
  const submit = button('Create 32 GB Disk')
  const input = page.getByLabel('Disk file name')
  const browse = button('Browse existing disks')
  const dialog = page.getByRole('dialog', { name: 'Create VM Disk' })
  const attached = path => page.locator('main').getByText('/vmm/san/archive/' + path, { exact: true })
  async function attempt(status, error, text) {
    overrides.set(allocate, [{ error }, status])
    await submit.press('Enter')
    const notice = dialog.getByRole('alert').filter({ hasText: text })
    await notice.waitFor()
    const focus = status === 409 && error === 'Disk already exists' ? input : notice
    assert(await focus.evaluate(el => el === document.activeElement))
    assert(await submit.isDisabled())
    assert(await dialog.getByRole('radio').isChecked())
    assert.deepEqual(posts.splice(0), [[allocate, 'POST', scope, { path: 'existing/disk.raw', size_gb: 32 }]])
    await checkWidth(page)
  }
  await create.press('Enter')
  await dialog.getByRole('radio').waitFor()
  if (process.argv.includes('--disk-fields')) {
    const size = page.getByLabel('Disk size in GB')
    await input.fill('custom.raw')
    await size.fill('47')
    async function reject(status, error, field, gb) {
      overrides.set(allocate, [{ error }, status])
      const send = button('Create ' + gb + ' GB Disk')
      await send.press('Enter')
      await dialog.getByRole('alert').waitFor()
      assert(await field.evaluate(el => el === document.activeElement && el.getAttribute('aria-invalid') === 'true'
        && document.getElementById(el.getAttribute('aria-describedby'))?.getAttribute('role') === 'alert'))
      assert.equal(await input.inputValue(), 'custom.raw')
      assert.equal(await size.inputValue(), String(gb))
      assert(await dialog.getByRole('radio').isChecked())
      assert(await send.isDisabled())
      assert.deepEqual(posts.splice(0), [[allocate, 'POST', scope, { path: 'existing/custom.raw', size_gb: gb }]])
      await checkWidth(page)
    }
    await reject(400, 'Volume size limit exceeded. Max: 40 GiB', size, 47)
    await page.keyboard.press('Control+a')
    await page.keyboard.type('27')
    await dialog.getByRole('alert').waitFor({ state: 'hidden' })
    await reject(409, 'Disk already exists', input, 27)
    await page.keyboard.press('Control+a')
    await page.keyboard.type('renamed.raw')
    await dialog.getByRole('alert').waitFor({ state: 'hidden' })
    assert.equal(await size.inputValue(), '27')
    assert(await button('Create 27 GB Disk').isEnabled())
    await page.keyboard.press('Escape')
    await dialog.waitFor({ state: 'hidden' })
    assert.deepEqual(posts, [])
    console.log(page.viewportSize().width, 'CoreSAN size and file rejection, field focus, preserved draft and no retries')
    return
  }
  await attempt(409, 'Disk already exists', /not overwritten/)
  await page.keyboard.press('Tab')
  assert(await page.getByLabel('Disk size in GB').evaluate(el => el === document.activeElement))
  await page.keyboard.press('Tab')
  assert(await browse.evaluate(el => el === document.activeElement))
  await page.keyboard.press('Enter')
  await page.getByRole('button', { name: /^prior.raw / }).waitFor()
  await page.keyboard.press('Escape')
  assert(await browse.evaluate(el => el === document.activeElement))
  await browse.press('Enter')
  await page.getByRole('button', { name: /^prior.raw / }).press('Enter')
  await attached('prior.raw').waitFor()
  await create.press('Enter')
  await dialog.getByRole('radio').waitFor()
  await attempt(409, 'Volume name changed', /registration changed/)
  assert(await browse.isDisabled())
  await page.keyboard.press('Escape')
  await create.press('Enter')
  await dialog.getByRole('radio').waitFor()
  await attempt(502, 'Disk already exists', /creation unconfirmed/)
  overrides.set(folder, [[{ name: 'disk.raw', is_dir: false, size_bytes: GiB }]])
  const read = page.waitForRequest(req => new URL(req.url()).pathname === '/api/' + folder)
  await button('Check disk path').press('Enter')
  assert.deepEqual(Object.fromEntries(new URL((await read).url()).searchParams), scope)
  await dialog.getByText(/Disk already exists/).waitFor()
  assert.deepEqual(posts, [])
  await input.fill('../bad.raw')
  await submit.press('Enter')
  await dialog.getByText(/without folder separators/).waitFor()
  assert.deepEqual(posts, [])
  await input.fill('second.raw')
  overrides.set(allocate, [{ success: true, path: '/vmm/san/' + volume.id + '/existing/second.raw', size_bytes: 32 * GiB }])
  await submit.press('Enter')
  await dialog.waitFor({ state: 'hidden' })
  await attached('prior.raw').waitFor()
  await attached('existing/second.raw').waitFor()
  assert.deepEqual(posts.splice(0), [[allocate, 'POST', scope, { path: 'existing/second.raw', size_gb: 32 }]])
  for (const key of ['san/volumes:c1', allocate, root, folder]) overrides.delete(key)
  await checkWidth(page)
  console.log(page.viewportSize().width, 'disk conflict, changed volume, uncertain response, existing disk and new name')
}

async function storageChecks(page, visit, button, overrides, posts, setRole) {
  const volume = { id: 'd3961f91-b279-4ee9-aaae-c3743cb2ffc9', name: 'archive', status: 'online' }
  const main = page.locator('main')
  const form = main.locator('form')
  const submit = button('Register datastore')
  const host = form.getByRole('checkbox', { name: /berlin-01/ })
  const select = form.getByRole('combobox', { name: 'CoreSAN volume' })
  const direct = 'storage/datastores'
  const setup = 'storage/wizard/setup'
  const legacy = { ...datasets[direct][0], id: 'old', name: 'Old store', store_type: 'nfs', mount_source: 'legacy', mount_path: '/old' }
  const data = {
    hosts: [...hosts.map(h => ({ ...h, san_enabled: true, san_node_id: h.id })), { ...hosts[0], id: 'legacy' },
      { ...hosts[1], id: 'other', cluster_id: 'c2', san_enabled: true }],
    clusters: [...datasets.clusters, { id: 'c2', name: 'Other' }],
    [direct]: [...datasets[direct], legacy], 'storage/pools': [{ ...datasets['storage/pools'][0], pool_type: 'nfs' }],
    'san/volumes:c1': [volume],
    'san/volumes:c2': [{ ...volume, id: '8557742b-b5f1-4447-b12e-8eb53e4702ab', name: 'other-volume' }],
  }
  for (const [k,v] of Object.entries(data)) overrides.set(k, [v])
  overrides.set(direct + ':post', [{}, 409])
  overrides.set(setup + ':post', [{ ok: true, id: 'ds1' }])
  let release
  overrides.set('san/status', new Promise(resolve => { release = resolve }))
  await visit('/storage/overview')
  const filter = main.getByLabel('Filter pools by cluster')
  await main.getByText('Inventory only').waitFor()
  overrides.set('san/status', [{}, 503])
  await filter.selectOption('c2')
  await main.getByText(/CoreSAN live status unavailable/).waitFor()
  release([[{ running: true, hostname: 'old-storage', peer_count: 0, volumes: [] }]])
  await main.getByText('Inventory only').waitFor()
  await checkWidth(page)
  assert.equal(await main.getByText(/old-storage/).count(), 0)
  await filter.selectOption('c1')
  await main.getByText('Inventory only').waitFor()
  assert.equal(await main.getByTitle(/Rename pool|Delete pool/).count(), 0)
  await button('Register CoreSAN').press('Enter')
  await main.getByText('NFS · Inventory only').waitFor()
  await select.waitFor()
  assert(!/NFS|gluster|ceph|mount options|mount source/i.test(await form.innerText()))
  assert.equal(await form.getByRole('checkbox').count(), 2)
  await form.getByLabel('Datastore name').fill(' Vault ')
  await select.selectOption(volume.id)
  assert(await submit.isDisabled())
  await host.press('Space')
  await form.getByRole('combobox', { name: 'Cluster' }).selectOption('c2')
  assert.equal(await select.inputValue(), '')
  assert.equal(await form.locator(':checked[type=checkbox]').count(), 0)
  await form.getByRole('combobox', { name: 'Cluster' }).selectOption('c1')
  await select.selectOption(volume.id)
  await host.press('Space')
  await checkWidth(page)
  await submit.press('Enter')
  await form.getByRole('alert').waitFor()
  const common = { cluster_id: 'c1', mount_path: '/vmm/san/archive', host_ids: ['h0'] }
  const expected = [direct, { ...common, name: 'Vault', store_type: 'coresan', mount_source: 'coresan://' + volume.id, mount_opts: '' }]
  assert.deepEqual(posts.shift(), expected)
  overrides.set(direct + ':post', [{ id: 'ds1' }])
  await submit.press('Enter')
  await main.getByText(/CoreSAN datastore registered/).waitFor()
  assert.deepEqual(posts.shift(), expected)
  const refresh = button('Refresh datastores')
  const longHost = 'unreachable-' + 'node'.repeat(27)
  for (const [status, message] of [['degraded', /Degraded. Check the unconfirmed/],
    ['offline', /Offline. Restore CoreSAN/], ['online', /All registered hosts confirmed/]]) {
    overrides.set(direct, [[{ ...data[direct][0], status, host_mounts: [
      { host_id: 'h0', hostname: 'berlin-01', mounted: status !== 'offline' },
      { host_id: 'h1', hostname: longHost, mounted: status === 'online' },
    ] }]])
    await refresh.press('Enter')
    await main.getByText(message).waitFor()
    await main.getByText('Volume · archive').waitFor()
    await main.getByText(longHost + (status === 'online' ? ' · Confirmed' : ' · Unconfirmed')).waitFor()
    await main.getByText(/Online status does not grant exclusive write access/).waitFor()
    assert(await refresh.evaluate(el => el === document.activeElement))
    await checkWidth(page)
  }
  overrides.set(direct, [data[direct]])
  let releaseVolume
  overrides.set('san/volumes:c1', new Promise(resolve => { releaseVolume = resolve }))
  await visit('/storage/wizard')
  await form.getByText('Choose a cluster to load its CoreSAN volumes.').waitFor()
  assert(await select.isDisabled())
  const choose = form.getByRole('combobox', { name: 'Cluster' })
  const pending = page.waitForRequest(req => req.url().endsWith('/api/san/volumes?cluster_id=c1'))
  await choose.selectOption('c1')
  await pending
  await choose.selectOption('c2')
  await select.selectOption(data['san/volumes:c2'][0].id)
  releaseVolume([[volume]])
  await form.getByText('Inventory path · /vmm/san/other-volume').waitFor()
  assert.equal(await select.locator('option').count(), 2)
  assert.equal(await select.inputValue(), data['san/volumes:c2'][0].id)
  overrides.set('san/volumes:c1', [[volume]])
  await choose.selectOption('c1')
  await form.getByLabel('Datastore name').fill('Vault')
  await select.selectOption(volume.id)
  await host.press('Space')
  await button('Review registration').press('Enter')
  await form.getByText('Inventory path · /vmm/san/archive').waitFor()
  assert(await form.locator('h2').evaluate(el => el === document.activeElement))
  await checkWidth(page)
  await button('Back').press('Enter')
  assert(await host.isChecked())
  await button('Review registration').press('Enter')
  await submit.press('Enter')
  await main.getByText('NFS · Inventory only').waitFor()
  assert.deepEqual(posts.shift(), [setup, { ...common, datastore_name: 'Vault', fs_type: 'coresan',
    coresan_volume_id: volume.id, coresan_volume_name: volume.name }])
  overrides.set('san/volumes:c1', [[{ ...volume, name: '../bad' }]])
  await visit('/storage/wizard?cluster=c1')
  await button('Retry').waitFor()
  overrides.set('san/volumes:c1', [[volume, { ...volume, id: data['san/volumes:c2'][0].id }]])
  const duplicate = page.waitForResponse(r => r.url().endsWith('/api/san/volumes?cluster_id=c1'))
  await button('Retry').press('Enter')
  await duplicate
  await form.getByText(/Cannot verify CoreSAN volumes/).waitFor()
  assert(await select.isDisabled())
  overrides.set('san/volumes:c1', [[]])
  await button('Retry').press('Enter')
  await form.getByText('No CoreSAN volumes available.').waitFor()
  assert(await button('Review registration').isDisabled())
  await button('Cancel').press('Enter')
  await button('CoreSAN wizard').waitFor()
  const other = { ...data['san/volumes:c2'][0], total_bytes: 100 * GiB, free_bytes: 64 * GiB }
  const store = { ...data[direct][0], id: 'ds2', cluster_id: 'c2', mount_source: 'coresan://' + other.id,
    mount_path: '/vmm/san/other-volume', host_mounts: [{ host_id: 'other', mounted: true }] }
  const root = 'san/volumes/' + other.id + '/browse'
  overrides.set(root, [[{ name: 'good.raw', is_dir: false, size_bytes: GiB },
    { name: '../foreign.raw', is_dir: false }, { name: 'boot.iso', is_dir: false }]])
  overrides.set('san/volumes:c2', [[volume, other]])
  overrides.set(direct, [[...data[direct], store]])
  await visit('/vms/create')
  await page.getByLabel('Machine Name').fill('san-test')
  await page.getByLabel('Cluster', { exact: true }).selectOption('c2')
  await button('Expert mode').press('Enter')
  await main.getByRole('button', { name: 'Storage', exact: true }).press('Enter')
  assert.equal(await button('Browse SAN').count(), 0)
  await button('Browse CoreSAN').press('Enter')
  const browser = page.getByLabel('Storage volume')
  await browser.locator('option').filter({ hasText: 'other-volume' }).first().waitFor({ state: 'attached' })
  assert.equal(await browser.locator('option').count(), 1)
  await page.getByRole('button', { name: /^good.raw / }).press('Enter')
  await main.getByText('/vmm/san/other-volume/good.raw').waitFor()
  await button('Create SAN Disk').press('Enter')
  await page.getByRole('radio').waitFor()
  assert.equal(await page.getByRole('radio').count(), 1)
  await checkWidth(page)
  overrides.set(direct, [[...data[direct], { ...store, status: 'offline' }]])
  await button('Create 32 GB Disk').press('Enter')
  await main.getByText(/CoreSAN registration changed/).waitFor()
  await page.keyboard.press('Escape')
  await page.getByRole('dialog').waitFor({ state: 'hidden' })
  assert(await button('Create SAN Disk').evaluate(el => el === document.activeElement))
  await button('Create machine').press('Enter')
  await main.getByText(/Storage changed or is unavailable/).waitFor()
  overrides.set(direct, [[...data[direct], store]])
  overrides.set('vm-write', true)
  await button('Create machine').press('Enter')
  await main.getByText('Controller reply for verified images').waitFor()
  assert.deepEqual(posts.shift(), ['vms', 'POST', 'c2', ['/vmm/san/other-volume/good.raw']])
  overrides.delete('vm-write')
  const edit = { ...vms[0], host_id: 'other', cluster_id: 'c2' }
  overrides.set('vms/vm0', [{ vm: edit, config: { name: edit.name, cpu_cores: 2, ram_mb: 2048, disk_images: ['/legacy/existing.raw'] } }])
  await visit('/vms/vm0/settings')
  await main.getByRole('button', { name: 'Storage', exact: true }).press('Enter')
  await main.getByText('/legacy/existing.raw').waitFor()
  await button('Browse CoreSAN').press('Enter')
  await page.getByRole('button', { name: /^good.raw / }).press('Enter')
  await button('Save Configuration').press('Enter')
  await main.getByText(/Mixed or local images/).waitFor()
  await button('Detach').first().press('Enter')
  overrides.set('vm-write', true)
  await button('Save Configuration').press('Enter')
  await main.getByText('Controller reply for verified images').waitFor()
  assert.deepEqual(posts.shift(), ['vms/vm0', 'PUT', undefined, ['/vmm/san/other-volume/good.raw']])
  overrides.delete('vm-write')
  overrides.delete('vms/vm0')
  await visit('/vms/create')
  await page.getByLabel('Machine Name').fill('guided')
  await page.getByLabel('Cluster', { exact: true }).selectOption('c2')
  for (let i = 0; i < 3; i++) await button('Next').press('Enter')
  await button('Browse CoreSAN').press('Enter')
  await page.getByRole('button', { name: /^good.raw / }).press('Enter')
  await button('Next').press('Enter')
  const changed = { ...other, id: 'aad8f91a-f5d1-4242-aae7-bce0b326a480' }
  overrides.set('san/volumes:c2', [[changed]])
  overrides.set(direct, [[...data[direct], { ...store, mount_source: 'coresan://' + changed.id }]])
  await button('Create machine').press('Enter')
  await main.getByText(/Storage changed or is unavailable/).waitFor()
  // Same label on two clusters. The first directory reply arrives after switching.
  const twin = { ...other, name: volume.name }
  const firstRoot = 'san/volumes/' + volume.id + '/browse'
  const allocation = 'san/volumes/' + twin.id + '/allocate-disk'
  const scope = { cluster_id: 'c2', volume_name: twin.name }
  // Restore c1 after the empty inventory case before waiting for its browse request.
  overrides.set('san/volumes:c1', [[volume]])
  overrides.set('san/volumes:c2', [[twin]])
  overrides.set(direct, [[...data[direct], { ...store, mount_path: '/vmm/san/archive' }]])
  let finishOld
  overrides.set(firstRoot, new Promise(resolve => { finishOld = resolve }))
  overrides.set(root, [[{ name: 'images', is_dir: true }, { name: 'boot.iso', is_dir: false, size_bytes: GiB }]])
  overrides.set(root + '/images', [[{ name: 'current.raw', is_dir: false, size_bytes: GiB }]])
  overrides.set(allocation, [{ success: true, path: '/vmm/san/' + twin.id + '/placements/disk.raw', size_bytes: 32 * GiB }])
  await visit('/vms/create')
  await page.getByLabel('Machine Name').fill('placements')
  await page.getByLabel('Cluster', { exact: true }).selectOption('c1')
  const storageStep = async () => { for (let i = 0; i < 3; i++) await button('Next').press('Enter') }
  const generalStep = async () => { for (let i = 0; i < 3; i++) await button('Back').press('Enter') }
  const scopedRequest = key => page.waitForRequest(req => new URL(req.url()).pathname === '/api/' + key)
    .then(req => Object.fromEntries(new URL(req.url()).searchParams))
  await storageStep()
  const oldRequest = scopedRequest(firstRoot)
  await button('Browse CoreSAN').press('Enter')
  assert.deepEqual(await oldRequest, { ...scope, cluster_id: 'c1' })
  await page.keyboard.press('Escape')
  assert(await button('Browse CoreSAN').evaluate(el => el === document.activeElement))
  await generalStep()
  await page.getByLabel('Cluster', { exact: true }).selectOption('c2')
  const currentRequest = scopedRequest(root)
  await button('Browse').press('Enter')
  assert.deepEqual(await currentRequest, scope)
  await page.getByRole('button', { name: /^boot.iso / }).press('Enter')
  await storageStep()
  await button('Browse CoreSAN').press('Enter')
  const folderRequest = scopedRequest(root + '/images')
  await button('images').press('Enter')
  assert.deepEqual(await folderRequest, scope)
  finishOld([[{ name: 'stale.raw', is_dir: false, size_bytes: GiB }]])
  await page.getByRole('button', { name: /^current.raw / }).press('Enter')
  await main.getByText('/vmm/san/archive/images/current.raw').waitFor()
  await generalStep()
  await page.getByLabel('Target Host').selectOption('other')
  await main.getByText(/Host changed/).waitFor()
  assert.equal(await page.getByLabel('ISO Image').inputValue(), '')
  await storageStep()
  await main.getByText(/No disks attached/).waitFor()
  await button('Create SAN Disk').press('Enter')
  await page.getByRole('radio').waitFor()
  await page.getByRole('dialog').getByRole('button', { name: 'Cancel' }).press('Enter')
  assert(await button('Create SAN Disk').evaluate(el => el === document.activeElement))
  await button('Create SAN Disk').press('Enter')
  await page.getByRole('radio').waitFor()
  await button('Create 32 GB Disk').press('Enter')
  await page.getByRole('dialog').waitFor({ state: 'hidden' })
  await main.getByText('/vmm/san/archive/placements/disk.raw').waitFor()
  assert.deepEqual(posts.shift(), [allocation, 'POST', scope, { path: 'placements/disk.raw', size_gb: 32 }])
  await generalStep()
  await page.getByLabel('Cluster', { exact: true }).selectOption('c1')
  await main.getByText(/Cluster changed/).waitFor()
  await storageStep()
  await main.getByText(/No disks attached/).waitFor()
  await checkWidth(page)
  overrides.delete(firstRoot)
  overrides.delete(allocation)
  overrides.delete(root + '/images')
  overrides.delete(root)
  overrides.set(direct, [data[direct]])
  overrides.set('hosts', [[]])
  overrides.set('san/volumes:c1', [[{ ...volume, status: 'offline' }]])
  await visit('/storage/wizard?cluster=c1')
  await form.getByText(/No registered CoreSAN hosts/).waitFor()
  await form.getByText(/No online volumes/).waitFor()
  assert(await button('Review registration').isDisabled())
  overrides.set('hosts', [data.hosts])
  await visit('/storage/coresan')
  const adminCluster = page.getByLabel('CoreSAN cluster')
  await main.getByText('Choose a cluster to load its CoreSAN volumes.').waitFor()
  assert.equal(await adminCluster.inputValue(), '')
  await adminCluster.selectOption('c1')
  await main.getByText(/Cannot reach CoreSAN/).waitFor()
  assert.equal(await button('New Volume').count(), 0)
  const liveVolume = { ...other, ...volume, ftt: 0, backend_count: 1, local_raid: 'stripe', chunk_size_bytes: 1048576 }
  const node = { running: true, volumes: [], node_id: 'node1', hostname: 'berlin-01', quorum_status: 'active', _host_id: 'h0' }
  overrides.set('san/status', [[{ ...node, _host_id: 'other', hostname: 'c2-host' }, node]])
  let oldVolumes
  overrides.set('san/volumes:c1', new Promise(resolve => { oldVolumes = resolve }))
  const delayedList = scopedRequest('san/volumes')
  await button('Retry').press('Enter')
  assert.deepEqual(await delayedList, { cluster_id: 'c1' })
  overrides.set('san/volumes:c2', [[{ ...liveVolume, id: other.id }]])
  await adminCluster.selectOption('c2')
  await button('Select volume archive ' + other.id).press('Enter')
  await button('Browse').waitFor()
  oldVolumes([[liveVolume]])
  const unregistered = scopedRequest(root)
  await button('Browse').press('Enter')
  assert.deepEqual(await unregistered, { cluster_id: 'c2' })
  await page.keyboard.press('Escape')
  await checkWidth(page)
  overrides.set('san/volumes:c1', [[{ ...liveVolume, id: other.id, name: other.name }, liveVolume]])
  overrides.set('storage/images', [[{ ...datasets['storage/images'][0], pool_id: 'ds1', path: 'billing.raw' }]])
  await adminCluster.selectOption('c1')
  const selectVolume = button('Select volume archive ' + volume.id)
  await selectVolume.press('Enter')
  const machine = main.getByRole('link', { name: 'billing-db · vm0' })
  await machine.waitFor()
  assert.equal(new URL(await machine.getAttribute('href'), origin).searchParams.get('cluster_id'), 'c1')
  overrides.set('san/volumes/' + volume.id + '/health', [{ status: 'healthy', summary: {} }])
  const healthRequest = scopedRequest('san/volumes/' + volume.id + '/health')
  await button('Health').press('Enter')
  assert.deepEqual(await healthRequest, { cluster_id: 'c1' })
  await main.getByText('Volume Health', { exact: true }).waitFor()
  overrides.delete('san/volumes/' + volume.id + '/health')
  await checkWidth(page)
  overrides.set('storage/images', [[]])
  await button('Check VM configurations').press('Enter')
  await main.getByText('VMs in the disk inventory or with matching disk or ISO paths').waitFor()
  await main.getByText(/VM configurations processed/).waitFor()
  await machine.press('Enter')
  const back = main.getByRole('link', { name: 'Return to CoreSAN · archive' })
  await back.waitFor()
  assert.equal(new URL(await back.getAttribute('href'), origin).searchParams.get('cluster_id'), 'c1')
  await main.getByText('/vmm/san/archive/billing.raw').waitFor()
  await page.goBack()
  await main.getByText(/No linked VM records/).waitFor()
  assert.equal(await selectVolume.getAttribute('aria-pressed'), 'true')
  await main.getByRole('heading', { name: 'Volume · archive', exact: true }).waitFor()
  await button('Check VM configurations').and(page.locator(':focus')).waitFor()
  assert.equal(await button('Check VM configurations').getAttribute('aria-describedby'), 'volume-check-help')
  await button('Check VM configurations').press('Enter')
  await machine.press('Enter')
  await back.waitFor()
  overrides.set('san/volumes:c1', [[{ ...liveVolume, id: other.id }]])
  await back.press('Enter')
  await main.getByText(/Volume selection changed/).waitFor()
  assert.equal(await button('Health').count(), 0)
  assert.equal(await button('Delete').count(), 0)
  overrides.set('san/volumes:c1', [[{ ...liveVolume, name: 'renamed' }]])
  await page.reload()
  await main.getByText(/Volume selection changed/).waitFor()
  assert.equal(await button('Health').count(), 0)
  await checkWidth(page)
  // A stale selection must also fail when the inventory changes inside an open dialog.
  const refreshVolumes = button('Refresh CoreSAN')
  const mismatch = main.getByText(/No change sent/)
  for (const replacement of [
    [{ ...liveVolume, name: 'renamed' }],
    [{ ...liveVolume, id: other.id }],
    [liveVolume, { ...liveVolume, id: other.id }],
    [],
  ]) {
    overrides.set('san/volumes:c1', [[liveVolume]])
    await refreshVolumes.press('Enter')
    await button('Edit Volume').press('Enter')
    await page.getByRole('dialog', { name: 'Edit Volume · archive' }).waitFor()
    await checkWidth(page)
    overrides.set('san/volumes:c1', [replacement])
    await button('Save Changes').press('Enter')
    await mismatch.waitFor()
    assert.equal(await button('Edit Volume').count(), 0)
    assert.equal(await page.getByRole('dialog').count(), 0)
  }
  overrides.set('san/volumes:c1', [[liveVolume]])
  await refreshVolumes.press('Enter')
  await button('Browse').press('Enter')
  await button('New Folder').press('Enter')
  await page.getByLabel('Folder name').fill('safe-test')
  overrides.set('san/volumes:c1', [{}, 503])
  // A folder name can be entered while the directory is still loading.
  // Enter on a disabled button never starts the identity check.
  await button('Create').and(page.locator(':enabled')).press('Enter')
  await mismatch.waitFor()
  await checkWidth(page)
  for (const k of ['san/status', 'san/volumes:c1', 'storage/images']) overrides.delete(k)
  setRole('operator')
  await visit('/storage/wizard')
  await main.getByText(/Administrator access is required/).waitFor()
  setRole('viewer')
  await visit('/storage/shared')
  await main.getByText('NFS · Inventory only').waitFor()
  assert.equal(await button('New Datastore').count(), 0)
  setRole('admin')
  for (const k of [...Object.keys(data), direct + ':post', setup + ':post']) overrides.delete(k)
  assert.deepEqual(posts, [])
  console.log(page.viewportSize().width, 'CoreSAN only, keyboard, POST, invalid inventory, roles')
}

async function checkWidth(page) {
  const clipped = await page.locator('header, main, main h1, .inventory, .inventory table, .inventory td, .inventory a, dialog[open], main form, main article').evaluateAll(nodes =>
    nodes.filter(el => el.clientWidth && el.scrollWidth > el.clientWidth + 1)
      .map(el => [el.tagName, el.dataset.label, el.scrollWidth, el.clientWidth]))
  assert.deepEqual(clipped, [], page.url() + ' clipped ' + JSON.stringify(clipped))
}

async function mobileChecks(page, visit, button, overrides, cluster) {
  const long = 'production-' + 'abcdefghij'.repeat(10)
  const cases = [
    ['/machines/list', 'vms', 'virtual machines', { name: long, host_name: long }],
    ...(cluster ? [
      ['/cluster/hosts', 'hosts', 'hosts', { hostname: long, address: long, cpu_model: long, cpu_usage_pct: null, free_ram_mb: null }],
      ['/cluster/datastores', 'storage/datastores', 'datastores', { name: long, mount_path: long, mount_source: long, host_mounts: null, free_bytes: null }],
      ['/operations/tasks', 'tasks', 'tasks', { task_type: long, target_id: long, error: long, progress_pct: null }],
    ] : []),
  ]
  const focused = async locator => assert(await locator.evaluate(el => el === document.activeElement), String(locator))
  for (const [path, key, label, fields] of cases) {
    overrides.set(key, [[{ ...datasets[key][0], ...fields }]])
    await visit(path)
    const search = page.getByLabel('Search ' + label)
    await search.focus()
    await page.keyboard.type('absent')
    await page.locator('.inventory').getByText(/No matches/).waitFor()
    await page.keyboard.press('Control+a')
    await page.keyboard.press('Backspace')
    await page.keyboard.press('Tab')
    await focused(page.getByLabel('Filter ' + label + ' by status'))
    await page.locator('.inventory tbody tr').waitFor()
    await checkWidth(page)
    if (key === 'vms') {
      const opener = page.getByTitle('Delete VM')
      await opener.press('Enter')
      await page.getByRole('dialog').waitFor()
      await focused(button('Cancel'))
      await checkWidth(page)
      await page.keyboard.press('Tab')
      await focused(button('Delete VM'))
      await page.keyboard.press('Escape')
      await page.getByRole('dialog').waitFor({ state: 'hidden' })
      await focused(opener)
      const vm = { ...vms[0], name: long }
      overrides.set('vms/vm0', [cluster ? { vm, config: vm } : { ...vm, config: vm }])
      await page.locator('main a[href="/vms/vm0"]').press('Enter')
      await page.locator('main h1').getByText(long).waitFor()
      await checkWidth(page)
      await button('Delete').press('Enter')
      await focused(button('Cancel'))
      await page.keyboard.press('Escape')
      await page.getByRole('dialog').waitFor({ state: 'hidden' })
      await focused(button('Delete'))
      overrides.delete('vms/vm0')
    } else if (key === 'hosts') {
      await page.locator('main a[href="/cluster/hosts/h0"]').press('Enter')
      await button('Back to hosts').waitFor()
      await checkWidth(page)
      await button('Back to hosts').press('Enter')
      await search.waitFor()
    } else if (key === 'storage/datastores') {
      const opener = button('New Datastore')
      await opener.press('Enter')
      await page.getByLabel('Datastore name').waitFor()
      await focused(page.getByRole('heading', { name: 'Register a CoreSAN volume' }))
      await page.keyboard.press('Tab')
      await focused(page.getByLabel('Datastore name'))
      await checkWidth(page)
      await page.keyboard.press('Escape')
      await focused(opener)
    } else {
      await page.locator('main a[href*="tasks?id="]').press('Enter')
      await page.getByText('Task ID 0').waitFor()
      await button('Show all recent tasks').press('Enter')
      await page.getByText(/Latest 50 tasks/).waitFor()
    }
    overrides.set(key, [[]])
    await visit(path)
    await page.locator('.inventory p').getByText(/^No /).waitFor()
    for (const response of [[{}, 503], [[{ id: 'broken' }]]]) {
      overrides.set(key, response)
      await visit(path)
      await page.locator('main').getByText('Cannot load ' + label, { exact: false }).waitFor()
      await checkWidth(page)
    }
    overrides.delete(key)
    console.log('320px keyboard, empty, 503, malformed', path)
  }
}

async function main() {
  const browser = await chromium.launch({ executablePath: process.env.CHROME_BIN || '/usr/bin/google-chrome' })
  try {
    const focused = ['--ha-task-links', '--migration-task-changed', '--migration-task-return', '--dual-active', '--journal-help', '--receipt-loss', '--ha-task-return', '--ha-readonly-disks', '--ha-ram-phase', '--ha-task-switch', '--migration-proof-code', '--drs-proof-code', '--volume-return', '--volume-slots', '--migration-proof-ids', '--volume-refresh', '--drs-proof-ids', '--volume-iso', '--volume-progress', '--drs-proof', '--drs-lost', '--ha-disks', '--migration-proof', '--volume-alias', '--cold-source', '--cold-guidance', '--source-generation', '--ha-activation-compat', '--ha-activation', '--start-generation', '--ha-restart', '--close-refresh', '--close-history', '--migration-session', '--migration-hold', '--migration-identity', '--migration-review', '--migration-lost', '--san-recheck', '--san-stop', '--san-write', '--san-delete', '--san-paths', '--vgpu-retry', '--vgpu-guide-edge', '--cvg1', '--ha-target', '--writer', '--ha-inventory', '--quorum', '--target-start', '--dual-hold', '--drs', '--vm-links', '--drs-close', '--drs-conflict', '--vm-disconnected', '--drs-return', '--drs-targets', '--drs-refresh', '--receipt-race', '--task-revoked', '--task-return', '--start-receipt', '--quorum-tasks', '--cpu-timeout', '--cpu-profile', '--cpu-route', '--disk-fields', '--ram-help', '--disk-host-loss'].some(arg => process.argv.includes(arg))
    const modes = focused || process.argv.includes('--scope') || process.argv.includes('--firmware') || process.argv.includes('--disk-conflict') || process.argv.includes('--close') || process.argv.includes('--storage') || process.argv.includes('--power') ? ['cluster'] : ['--migration', '--setup', '--ha'].some(arg => process.argv.includes(arg)) ? ['cluster'] : ['cluster', 'standalone']
    // Keep a fixed layout viewport throughout each live capture, including navigation.
    const widths = process.argv.includes('--cpu-timeout') || process.argv.includes('--vgpu-retry') ? [390] : focused || process.argv.includes('--console-retry') || process.argv.includes('--console-auth') || process.argv.includes('--console-fullscreen') || process.argv.includes('--console-session') || process.argv.includes('--console-keys') || process.argv.includes('--lazy-console') || process.argv.includes('--picker-retry') || process.argv.includes('--vgpu-guide') || process.argv.includes('--gpu-unmeasured') || process.argv.includes('--vm-confirm') || process.argv.includes('--gpu-switch') || process.argv.includes('--vgpu-first-error') || process.argv.includes('--native-start') || process.argv.includes('--gpu-loss') || process.argv.includes('--scope') || process.argv.includes('--vgpu') || process.argv.includes('--vgpu-units') || process.argv.includes('--vgpu-rows') || process.argv.includes('--firmware') || process.argv.includes('--disk-conflict') || process.argv.includes('--close') || process.argv.includes('--ha') || process.argv.includes('--power') || process.argv.includes('--storage') || process.argv.includes('--migration') ? [320, 390, 1366] : process.argv.includes('--navigation') ? [390]
      : process.argv.includes('--gpu') || process.argv.includes('--mobile') ? [320]
      : modes.length === 1 || process.argv.includes('--links') ? [390, 1366] : [320, 1366, 390]
    const checkFocus = ['--task-return', '--migration-viewer', '--focus-visibility'].every(arg => process.argv.includes(arg))
    if (process.argv.includes('--calm-ui')) widths.splice(0, widths.length, 320, 390, 1366)
    if (process.argv.includes('--vm-edit')) widths.splice(0, widths.length, 320, 390, 1366)
    if (process.argv.includes('--drs-settings')) widths.splice(0, widths.length, 320, 390, 1366)
    if (process.argv.includes('--host-cpu')) widths.splice(0, widths.length, 320, 390, 1366)
    if (checkFocus) widths.splice(0, widths.length, 320, 640)
    if (process.argv.includes('--volume-return') && process.argv.includes('--volume-escape')) widths.splice(0, widths.length, 320)
    if (process.argv.includes('--ha-readonly-disks')) {
      if (process.argv.includes('--disk-font')) widths.splice(0, widths.length, 320)
      else widths.push(640)
    }
    if (process.argv.includes('--vdrs-font')) widths.splice(0, widths.length, 320, 390)
    if (process.argv.includes('--operations-overview')) widths.splice(0, widths.length, 320, 390, 1366)
    for (const mode of modes) for (const width of widths) {
      const landscape = width === 640 && (checkFocus || process.argv.includes('--ha-readonly-disks'))
      const page = await browser.newPage({ hasTouch: landscape, viewport: { width, height: landscape ? 320 : width === 320 ? 640 : 840 } })
      const live = await require('../../../tools/test-live/browser.cjs')(page, 'Portal · ' + mode)
      try {
        await exercise(page, mode)
        await live.finish(true, 'Browserprüfung bestanden')
      } catch (error) {
        await live.finish(false, 'Browserprüfung fehlgeschlagen')
        throw error
      } finally {
        await page.close()
      }
    }
  } finally { await browser.close() }
}

main().catch(error => { console.error(error); process.exitCode = 1 })
