const {chromium}=require('playwright')
const assert=require('node:assert/strict')
const GiB=1024**3
const vms=['billing-db','gateway','build-runner','qa-linux','mail','backup'].map((name,i)=>({name,id:'vm'+i,guest_os:'Debian 12',cpu_cores:i+2,ram_mb:4096,cluster_id:'c1',host_id:'h'+i%2,resource_group_id:i%2+1,state:i%3?'running':'stopped',created_at:'2026-04-04'}))
const hosts=['berlin-01','berlin-02'].map((hostname,i)=>({hostname,id:'h'+i,address:'10.0.4.'+(12+i),cluster_id:'c1',cpu_usage_pct:23,cpu_cores:16,cpu_threads:32,total_ram_mb:65536,free_ram_mb:24576,version:'1.0',vm_count:3,status:'online'}))
const datasets={
'hosts':hosts,clusters:[{id:'c1',name:'Production',host_count:2}],vms,
'resource-groups':[{id:1,name:'Finance',vm_count:3},{id:2,name:'Test',vm_count:3}],
'system/stats':{total_hosts:2,online_hosts:2,total_vms:6,running_vms:4,stopped_vms:2,total_ram_mb:131072,used_ram_mb:65536,total_disk_bytes:512*GiB,used_disk_bytes:128*GiB},
'network/stats':{total_rx_bytes:7845612},
'storage/datastores':[{id:'ds1',name:'Archive',store_type:'nfs',mount_source:'storage01:/archive',mount_path:'/mnt/archive',total_bytes:512*GiB,free_bytes:312*GiB,host_mounts:[{mounted:true}],status:'online',cluster_id:'c1'}],
'storage/pools':[{name:'Local pool',pool_type:'local',path:'/mnt/volumes',id:1,total_bytes:512*GiB,free_bytes:312*GiB}],
'storage/images':[{name:'billing-db.qcow2',vm_id:'vm0',vm_name:'billing-db',id:1,format:'qcow2',size_bytes:80*GiB}],
'storage/stats':{total_bytes:512*GiB,free_bytes:312*GiB,used_bytes:200*GiB,vm_disk_bytes:80*GiB,total_pools:1,online_pools:1,total_images:1},
tasks:['running','failed','completed'].map((status,i)=>({id:String(i),task_type:'vm.migrate',target_type:'vm',target_id:'vm'+i,status,progress_pct:46,created_at:'2026-05-01 11:15:00',error:i===1?'Host offline':null})),
}

const origin = 'http://portal.test'
const policy = {
  vm_id: 'vm0', mode: 'off', cluster_ha_enabled: true, host_monitoring: true,
  blockers: [], ram_mirror: { available: false, blockers: ['Missing storage proof'] },
}

// All network requests are intercepted. No login page, real credentials or running guests.
async function exercise(page, mode) {
  const cluster = mode === 'cluster'
  const errors = []
  const writes = []
  const button = name => page.getByRole('button', { name, exact: true })
  const visit = async path => {
    await page.goto(origin + path)
    await page.locator('header').getByText('alex').waitFor({ state: 'attached' })
    if (cluster) await page.locator('aside a[href="/operations/tasks"]').waitFor({ state: 'attached' })
  }
  let role = 'admin'
  let failTasks = false
  let empty = false
  page.on('pageerror', e => errors.push(e.message))
  page.setDefaultTimeout(10000)
  await page.addInitScript(() => localStorage.setItem('vmm_token', 'local-test'))
  await page.route('**/*', async route => {
    const req = route.request()
    const { pathname, hostname } = new URL(req.url())
    if (hostname !== 'portal.test') return route.abort()
    if (!pathname.startsWith('/api/')) {
      const file = pathname.startsWith('/assets/') ? pathname : '/index.html'
      return route.fulfill({ path: 'dist' + file })
    }
    const key = pathname.slice(5)
    const respond = (json, status = 200) => route.fulfill({ status, json })
    if (req.method() !== 'GET') {
      writes.push(key)
      if (key === 'vms/vm0/migrate') {
        assert.deepEqual(req.postDataJSON(), { target_host_id: 'h1' })
        return respond({ task_id: 'older-task', migration_type: 'cold' })
      }
      if (key === 'vms/vm0/ha') {
        assert.deepEqual(req.postDataJSON(), { mode: 'restart' })
        return respond({ mode: 'off', blockers: ['Disk inventory missing'] }, 409)
      }
      return respond({ error: 'Test action denied' }, 403)
    }
    if (key === 'system/info') return respond({ mode, cluster_name: 'Berlin', version: '1', platform: 'Linux', arch: 'x86', cpu_count: 32 })
    if (key === 'auth/me') return respond({ username: 'alex', role })
    if (key === 'vms/vm0/ha') return respond(policy)
    if (key === 'vms/vm0') {
      const config = { ...vms[0], disk_images: ['/shared/billing.raw'] }
      return respond(cluster ? { vm: vms[0], config } : { ...vms[0], config, disks: [] })
    }
    if (key === 'tasks/older-task') return respond({ ...datasets.tasks[0], id: 'older-task', status: 'needs_review' })
    if (key === 'tasks/missing') return respond({ error: 'Task not found' }, 404)
    if (key === 'tasks' && failTasks) return respond({}, 503)
    if (key === 'vms' && empty) return respond([])
    return respond(datasets[key] || [])
  })

  for (const width of [1366, 390]) {
    await page.setViewportSize({ width, height: 840 })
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
        await search.fill('billing')
        assert.equal(await page.locator('tbody tr').count(), 1)
        await page.getByTitle('Delete VM').click()
        await button('Cancel').click()
        await search.fill('')
        await page.getByLabel('Filter virtual machines by status').selectOption('running')
        assert.equal(await page.locator('tbody tr').count(), 4)
        await page.getByLabel('Resource group').selectOption('1')
        assert.equal(await page.locator('tbody tr').count(), 2)
      }
    }
  }

  await button('Open navigation').focus()
  await page.keyboard.press('Enter')
  await button('Close navigation').waitFor()
  await page.keyboard.press('Escape')
  await button('Close navigation').waitFor({ state: 'hidden' })
  assert(await button('Open navigation').evaluate(el => document.activeElement === el))
  if (cluster) {
    await button('Open navigation').click()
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
  await page.getByText('Test action denied').waitFor()
  if (cluster) {
    await button('HA policy').click()
    await page.getByLabel('Change policy').selectOption('restart')
    await button('Save policy').click()
    await page.getByText('Disk inventory missing').waitFor()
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
    await page.getByRole('link', { name: 'View task' }).click()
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
  await page.evaluate(() => localStorage.setItem('vmm_ui', JSON.stringify({ theme: 'light' })))
  await page.setViewportSize({ width: 1280, height: 800 })
  for (role of ['operator', 'viewer']) {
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
}

async function main() {
  const browser = await chromium.launch({ executablePath: process.env.CHROME_BIN || '/usr/bin/google-chrome' })
  try {
    for (const mode of ['cluster', 'standalone']) {
      const page = await browser.newPage()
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
