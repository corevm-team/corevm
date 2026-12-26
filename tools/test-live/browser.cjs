// Attach only to a disposable Playwright page using test data.
const fs = require('node:fs')
const path = require('node:path')
const {randomUUID} = require('node:crypto')
const now = () => Date.now()/1000
module.exports = async function attach(page, name) {
  const root = path.resolve(__dirname, '../../dist/test-live')
  fs.mkdirSync(root, {recursive:true})
  const file = path.join(root, randomUUID().replaceAll('-',''))
  const record = {name, kind:'portal', started:now(), status:'running', events:[]}
  function publish(step) {
    if (record.step!==step) record.events.push([now(), step])
    record.step=step
    record.events=record.events.slice(-25)
    fs.writeFileSync(file+'.tmp',JSON.stringify(record))
    fs.renameSync(file+'.tmp',file+'.json')
  }
  let pending
  async function capture(){
    const url = new URL(page.url())
    if (!['localhost','portal.test','127.0.0.1'].includes(url.hostname)) return
    const png=await page.screenshot({timeout:1800})
    fs.writeFileSync(file+'.partial',png)
    fs.renameSync(file+'.partial',file+'.png')
    publish(url.pathname+' · '+page.viewportSize()?.width+' px')
  }
  publish('Browser startet')
  const timer=setInterval(()=>{
    if (!pending) pending=capture().catch(()=>{}).finally(()=>{pending=null})
  },350)
  timer.unref()
  async function finish(ok, text){
    clearInterval(timer)
    await pending
    if(record.status!=='running')return
    record.status=ok?'passed':'failed'
    publish(text)
  }
  page.once('close',()=>finish(false,'Browserprüfung abgebrochen'))
  return {finish}
}
