// Exercise the compiled UI in a fresh Chrome context with deterministic API fixtures.
const {chromium} = require('playwright-core')
const fs = require('node:fs')
const path = require('node:path')
const {randomUUID} = require('node:crypto')
const assert = require('node:assert/strict')
const root = path.resolve(__dirname, '../../dist/test-live')
const build = path.resolve(__dirname, '../../apps/vmm-ui/dist')
const now = () => Date.now()/1000
const api = {
  '/api/auth/me': {username:'lab',role:'admin',id:1},
  '/api/system/info': {mode:'cluster',cluster_name:'CoreVM Lab',version:'0.2.72'},
  '/api/clusters': [{id:'lab', name:'CoreVM Lab'}],
  '/api/hosts': [1,2,3].map(i=>({id:'h'+i, hostname:'compute-0'+i,address:'10.77.0.1'+i,
    status:i===3?'maintenance':'online', cpu_cores:16,cpu_usage_pct:9*i,vm_count:4-i,version:'0.2.72',
    total_ram_mb:65536,free_ram_mb:16384*i,san_enabled:true,cluster_id:'lab'})),
  '/api/vms': ['Debian 12','Windows 11','Debian Build'].map((name,i)=>({name,id:'vm'+i,host_name:'compute-0'+(i%2+1),
    host_id:'h'+(i%2+1),guest_os:i===1?'windows':'linux',ram_mb:4096,cpu_cores:4,state:i===1?'stopped':'running'})),
  '/api/storage/datastores': ['Archive','Machines'].map((name,i)=>({
    name,id:'ds'+i,cluster_id:'lab',status:'online',store_type:'coresan',
    host_mounts:['h1','h2'].map(host_id=>({host_id,mounted:true,mount_status:'mounted'})),
    mount_path:'/vmm/san/'+name,mount_source:'coresan://d3961f91-b279-4ee9-aaae-c3743cb2ffc'+i,
    total_bytes:2**40,free_bytes:2**38})),
  '/api/tasks': ['vm.migrate','vm.start','vm.provision'].map((task_type,i)=>({id:String(i),task_type,
    target_type:'vm',target_id:'vm'+i,status:i?'completed':'running',progress_pct:i?100:67,
    created_at:new Date().toISOString()}))
}
const checks = [
  ['/cluster/hosts','hosts','compute-02','Hosts'],
  ['/machines/list','virtual machines','Debian Build','Virtuelle Maschinen'],
  ['/cluster/datastores','datastores','Archive','Datenspeicher'],
  ['/operations/tasks','tasks','vm.migrate','Aufgaben']
]
async function run(browser, mobile) {
  const page = await browser.newPage({viewport: mobile?{width:390,height:844}:{width:1400,height:850}})
  const file = path.join(root, randomUUID().replaceAll('-',''))
  const record = {name:mobile?'Portal · Mobil':'Portal · Desktop',kind:'portal',started:now(),
    step:'Browser startet',status:'running',events:[]}
  const errors = []
  page.on('pageerror', e=>errors.push(e.message))
  await page.addInitScript(()=>localStorage.setItem('vmm_token','test-fixture'))
  await page.route('**/*', route=>{
    const url = new URL(route.request().url())
    if (url.origin!=='http://portal.test') return route.abort()
    const p = url.pathname
    if (p.startsWith('/api/')) return route.fulfill({json:api[p]??[]})
    const asset = path.resolve(build, '.'+p)
    return route.fulfill({path:asset.startsWith(build+path.sep) && fs.existsSync(asset) &&
      fs.statSync(asset).isFile()?asset:path.join(build,'index.html')})
  })
  async function publish(label) {
    record.step=label
    record.events.push([now(),label])
    fs.writeFileSync(file+'.partial',await page.screenshot({timeout:5000}))
    fs.renameSync(file+'.partial',file+'.png')
    fs.writeFileSync(file+'.tmp',JSON.stringify(record))
    fs.renameSync(file+'.tmp',file+'.json')
    await page.waitForTimeout(1200)
  }
  try {
    page.setDefaultTimeout(7000)
    for (const [url,table,term,name] of checks) {
      await page.goto('http://portal.test'+url)
      const search=page.getByRole('searchbox',{name:'Search '+table})
      await search.waitFor()
      await publish(name+' · Übersicht')
      await search.fill(term)
      await page.waitForTimeout(150)
      assert.equal(await page.locator('tbody tr:visible').count(),1)
      await publish(name+' · Suche')
      await search.fill('not-in-fixtures')
      await page.getByText(/No matches/).waitFor()
      await search.fill('')
      assert.ok(await page.locator('tbody tr:visible').count()>1)
      assert.deepEqual(errors,[])
    }
    record.status='passed'
    await publish('4 Ansichten · Suche und Rücksetzen bestanden')
  } catch(e) {
    record.status='failed'
    await publish(record.step+' · Prüfung fehlgeschlagen')
    console.error(e,errors)
    process.exitCode=1
  } finally {await page.close()}
}
async function main(){
  fs.mkdirSync(root,{recursive:true})
  const browser=await chromium.launch({executablePath:process.env.CHROME||'/usr/bin/google-chrome'})
  try {await run(browser,false); await run(browser,true)} finally {await browser.close()}
}
main().catch(e=>{console.error(e);process.exitCode=1})
