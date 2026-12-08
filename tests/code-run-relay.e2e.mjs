// Live, opt-in check: two isolated Rust clients exchange chat through code.run WSS.
// No GUI, microphone, playback or personal app profile is opened.
import assert from 'node:assert/strict'
import {spawn} from 'node:child_process'
import {createServer} from 'node:net'
import {mkdirSync,mkdtempSync,openSync,closeSync,writeFileSync} from 'node:fs'
import {dirname,join,resolve} from 'node:path'
import {fileURLToPath} from 'node:url'

if(process.env.LIRA_TEST_LIVE_CODE_RUN!=='1')throw new Error('Defina LIRA_TEST_LIVE_CODE_RUN=1 para testar o serviço público com dois clientes isolados.')
const root=resolve(dirname(fileURLToPath(import.meta.url)),'..')
const executable=process.env.LIRA_ANDROID_PEER || join(root,'android/rust/target/release/examples/test_peer'+(process.platform==='win32'?'.exe':''))
const catalog='https://p01--lira--tj9yvq5j5cgs.code.run/p2p/catalog/v1'
mkdirSync(join(root,'target'),{recursive:true})
const data=mkdtempSync(join(root,'target/code-run-relay-e2e-'))
const children=[]
const sleep=ms=>new Promise(resolve=>setTimeout(resolve,ms))
async function port(){const server=createServer();await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));const result=server.address().port;await new Promise(resolve=>server.close(resolve));return result}
async function start(name){
  const number=await port(),fd=openSync(join(data,name+'.log'),'w')
  const child=spawn(executable,[join(data,name),catalog,String(number)],{windowsHide:true,stdio:['ignore',fd,fd]})
  closeSync(fd);children.push(child)
  let failure;child.on('error',error=>{failure=error})
  const api=async request=>{
    if(failure)throw failure
    if(child.exitCode!==null)throw new Error(`${name} encerrou com código ${child.exitCode}; consulte ${data}`)
    const response=await fetch(`http://127.0.0.1:${number}/api`,{method:'POST',body:JSON.stringify(request),signal:AbortSignal.timeout(10000)})
    const result=await response.json();assert.equal(result.ok,true,result.error);return result.data
  }
  await wait(async()=>{try{return Boolean(await api({action:'snapshot'}))}catch(error){if(failure || child.exitCode!==null)throw error;return false}},'inicialização de '+name,30000)
  return api
}
async function wait(check,label,timeout=150000){const end=Date.now()+timeout;while(Date.now()<end){const result=await check();if(result)return result;await sleep(500)}throw new Error('Tempo esgotado: '+label+'; relatórios em '+data)}
try {
  const response=await fetch(catalog,{signal:AbortSignal.timeout(20000)})
  assert.equal(response.status,200,'O catálogo público precisa responder 200')
  const document=await response.json();assert.ok(document.nodes.length>0,'Nenhum relay anunciado no catálogo')
  const alice=await start('alice'),bob=await start('bob')
  const {group}=await alice({action:'create',name:'code.run relay test [--muted]'})
  console.log('Aguardando reserva no relay WSS público...')
  const route=await wait(async()=>{
    const view=await alice({action:'snapshot',group})
    return view.addresses.find(address=>address.includes('/dns4/p01--lira--tj9yvq5j5cgs.code.run/tcp/443/tls/') && address.includes('/p2p-circuit/'))
  },'reserva WSS no code.run')
  const {invite}=await alice({action:'invite',group})
  await bob({action:'join',invite})
  await wait(async()=>{
    const [a,b]=await Promise.all([alice({action:'snapshot',group}),bob({action:'snapshot',group})])
    return a.internet_status==='Conectado via relay' && b.internet_status==='Conectado via relay' && a.members.some(member=>member.id===b.local.id) && b.members.some(member=>member.id===a.local.id)
  },'presença dos dois clientes pelo relay')
  await sleep(1500)
  const outward='Teste A para B '+Date.now(),inward='Teste B para A '+Date.now()
  await alice({action:'send',group,text:outward})
  await wait(async()=> (await bob({action:'snapshot',group})).messages.some(message=>message.text===outward && !message.local_only),'mensagem A para B',20000)
  await bob({action:'send',group,text:inward})
  await wait(async()=> (await alice({action:'snapshot',group})).messages.some(message=>message.text===inward && !message.local_only),'mensagem B para A',20000)
  if(process.env.LIRA_TEST_CODE_RUN_VOICE==='1') {
    await alice({action:'start_call',group});await bob({action:'start_call',group})
    await wait(async()=> (await alice({action:'call_state'})).connected===1 && (await bob({action:'call_state'})).connected===1,'streams de voz',30000)
    await alice({action:'fixture_tone'})
    await wait(async()=> (await bob({action:'call_state'})).peers.some(peer=>peer.level>0.01),'áudio A para B antes da saída silenciada',10000)
    await bob({action:'fixture_tone'})
    await wait(async()=> (await alice({action:'call_state'})).peers.some(peer=>peer.level>0.01),'áudio B para A antes da saída silenciada',10000)
    await alice({action:'end_call',group});await bob({action:'end_call',group})
  }
  const result={catalogStatus:response.status,advertisedNodes:document.nodes.length,transport:'WSS Circuit Relay v2',route,bidirectionalChat:true,bidirectionalVoice:process.env.LIRA_TEST_CODE_RUN_VOICE==='1'}
  writeFileSync(join(data,'result.json'),JSON.stringify(result,null,2))
  console.log(JSON.stringify(result));console.log('Relatórios: '+data)
} finally {
  for(const child of children.reverse())child.kill()
}
