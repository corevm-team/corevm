const $ = s => document.querySelector(s)
const all = s => [...document.querySelectorAll(s)]
const labels = {running:'Laufend',passed:'Bestanden',failed:'Fehlgeschlagen',ended:'Beendet',stale:'Unterbrochen'}
const paths = {
  vm:'M3 4h18v13H3zM12 17v4m-5 0h10',
  portal:'M3 4h18v16H3zM3 9h18M6 6.5h1m2 0h1',
  zoom:'M3 9V3h6m6 0h6v6m0 6v6h-6m-6 0H3v-6',
  total:'M4 4h6v6H4zM14 4h6v6h-6zM4 14h6v6H4zM14 14h6v6h-6z',
  running:'M2 12h5l3-9 4 18 3-9h5',passed:'M21 12a9 9 0 1 1-9-9 9 9 0 0 1 9 9M8 12l3 3 5-6',
  failed:'M21 12a9 9 0 1 1-9-9 9 9 0 0 1 9 9M9 9l6 6m0-6-6 6'
}
const icon = k => '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="'+paths[k]+'"/></svg>'
const clock = t => new Date(t).toLocaleTimeString('de-DE')
const el = (tag, text) => {const e=document.createElement(tag);e.textContent=text;return e}
let data, paused=false, selected='all', focusId, lastFeed, lastAgents
const panel = open => {
  $('#layout').classList.toggle('closed', !open)
  $('#toggle').setAttribute('aria-expanded',open)
  localStorage.setItem('panel',open?'open':'closed')
}
panel(innerWidth>1100 && localStorage.getItem('panel')!=='closed')
$('#toggle').onclick=()=>panel($('#layout').classList.contains('closed'))
$('#hide').onclick=()=>panel(false)
document.addEventListener('keydown',e=>{if(e.key==='Escape'&&!$('#focus').open) panel(false)})
$('#pause').onclick=()=>{
  paused=!paused
  $('#pause').textContent=paused?'Fortsetzen':'Pause'
  $('#pause').setAttribute('aria-pressed',paused)
  renderFeed()
}
$('#agent').onchange=()=>{lastFeed=null;renderFeed()}
$('#state').onchange=render
for(const button of all('nav button')) button.onclick=()=>{
  selected=button.dataset.kind
  all('nav button').forEach(b=>b.setAttribute('aria-pressed',b===button))
  render()
}
for(const button of all('#view button')) button.onclick=()=>{
  $('#grid').classList.toggle('list',button===$('#view button:last-child'))
  all('#view button').forEach(b=>b.setAttribute('aria-pressed',b===button))
}
$('#close').onclick=()=>$('#focus').close()
$('#focus').onclick=e=>{if(e.target===$('#focus')) $('#focus').close()}
function renderFeed(){
  if(!data)return
  const {agents,messages,stale}=data
  const active=agents.filter(a=>a.status==='active').length
  $('#active').textContent=stale?'–':active
  $('#summary').textContent=paused?'Ausgabe pausiert':stale?'Verbindung unterbrochen':active+' von '+agents.length+' aktiv · Neueste zuerst'
  $('#summary').classList.toggle('paused',paused||!!stale)
  const names=agents.map(a=>a.name)
  const filter=$('#agent')
  if(lastAgents!==names.join()){
    lastAgents=names.join()
    const old=filter.value
    filter.replaceChildren(new Option('Alle Agenten',''),...names.map(n=>new Option(n,n)))
    if(names.includes(old)) filter.value=old
  }
  if(paused && lastFeed)return
  const feed=$('#feed'), rows=messages.filter(m=>!filter.value||filter.value===m.name)
  const key=JSON.stringify(rows)
  if(key===lastFeed)return
  const before=feed.scrollHeight, top=feed.scrollTop
  lastFeed=key
  feed.replaceChildren(...rows.map(m=>{
    const item=el('article',''), name=m.name.replace('CoreVM - ','')
    const avatar=el('i',name==='High Availability'?'HA':name.slice(0,2).toUpperCase())
    avatar.className='c'+names.indexOf(m.name)
    const body=el('div',''), head=el('div','')
    head.className='row'
    head.append(el('b',name),el('time',clock(m.time)))
    body.append(head,el('p',m.text))
    item.append(avatar,body)
    return item
  }))
  if(!rows.length)feed.append(el('p','Noch keine Meldungen.'))
  feed.scrollTop=top>8?top+feed.scrollHeight-before:0
}
function frame(img,t){
  img.hidden=!t.frame
  if(!t.frame)return
  const src='/frame/'+t.id+'?v='+t.frame
  if(img.getAttribute('src')!==src)img.src=src
}
function detail(t){
  const dialog=$('#focus')
  dialog.querySelector('h2').textContent=t.name+' · '+labels[t.status]
  frame(dialog.querySelector('img'),t)
  $('#events').replaceChildren(...t.events.slice().reverse().map(([at,text])=>{
    const p=el('p','')
    p.append(el('time',clock(at*1000)),text)
    return p
  }))
}
function card(t){
  const btn=el('button','')
  btn.id='test-'+t.id
  btn.className='card'
  btn.innerHTML='<div class="row">'+icon(t.kind)+'<b></b><span></span></div><div class="screen"><span></span><img alt="">'+icon('zoom')+'</div><div class="detail"><p></p><div class="meta"><span></span><time></time></div></div>'
  btn.querySelector('b').textContent=t.name
  btn.onclick=()=>{focusId=t.id;detail(data.tests.find(x=>x.id===t.id));$('#focus').showModal()}
  return btn
}
function render(){
  if(!data)return
  const tests=data.tests
  $('#numbers').innerHTML=['total','running','passed','failed'].map(k=>{
    const count=k==='total'?tests.length:tests.filter(t=>t.status===k).length
    return '<div class="'+k+'"><span>'+icon(k)+(labels[k]||'Testläufe')+'</span><b>'+count+'</b></div>'
  }).join('')
  const shown=tests.filter(t=>(selected==='all'||selected===t.kind)&&(!$('#state').value||$('#state').value===t.status))
  $('#empty').hidden=shown.length>0
  const grid=$('#grid')
  const ids=new Set(shown.map(t=>'test-'+t.id))
  for(const old of all('.card'))if(!ids.has(old.id))old.remove()
  shown.forEach((t,index)=>{
    const b=$('#test-'+t.id)||card(t), q=s=>b.querySelector(s)
    if(grid.children[index]!==b)grid.insertBefore(b,grid.children[index]||null)
    q('.row span').className='status '+t.status
    q('.row span').textContent=labels[t.status]
    q('.screen span').textContent=t.frame?'':t.status==='running'?'Warte auf Bild …':'Kein Bild aufgezeichnet'
    frame(q('img'),t)
    q('p').textContent=t.step
    q('.meta span').textContent=(t.kind==='portal'?'Chrome · Testdaten':'QEMU')+' · '+clock(t.started*1000)
    q('time').textContent=Math.max(0,Math.floor(t.updated-t.started))+' s'
  })
  const current=tests.find(t=>t.id===focusId)
  if(current&&$('#focus').open)detail(current)
  renderFeed()
}
async function poll(){
  try{
    const response=await fetch('/api/live',{signal:AbortSignal.timeout(4500)})
    if(!response.ok)throw Error(response.status)
    data=await response.json()
    render()
    $('#clock').textContent=clock(data.now*1000)
    $('#connection').textContent='Live'
    $('#connection').className='on'
  }catch(e){
    $('#connection').className=''
    $('#connection').textContent='Offline'
    console.warn(e)
  }
  setTimeout(poll,document.hidden?4000:850)
}
poll()
