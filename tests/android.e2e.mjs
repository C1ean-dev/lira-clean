import {spawn,spawnSync} from 'node:child_process'
import {createHash} from 'node:crypto'
import {createServer} from 'node:net'
import {mkdtempSync,mkdirSync,readFileSync,existsSync,openSync,closeSync,writeFileSync,appendFileSync} from 'node:fs'
import {join,resolve,dirname} from 'node:path'
import {fileURLToPath} from 'node:url'
import {createAndroidTransport} from '../scripts/android-transport.mjs'

const root=resolve(dirname(fileURLToPath(import.meta.url)),'..')
const adb=process.env.LIRA_ANDROID_ADB_CLIENT || process.env.ADB || 'adb'
const device=process.env.ANDROID_SERIAL
if(!device)throw new Error('Defina ANDROID_SERIAL com o emulador de teste; nenhum dispositivo pessoal é selecionado automaticamente.')
const dataRoot=process.env.LIRA_ANDROID_E2E_LOG_ROOT || join(root,'target');mkdirSync(dataRoot,{recursive:true})
const data=mkdtempSync(join(dataRoot,'android-e2e-'))
const children=[],reversed=[]
let emulatorValidated=false
const sleep=ms=>new Promise(resolve=>setTimeout(resolve,ms))
const transport=createAndroidTransport({adb,serial:device,avd:process.env.LIRA_ANDROID_AVD_NAME,
  checkAlive(){
    for(const [name,key] of [['Emulador','LIRA_ANDROID_EMULATOR_PID'],['Servidor ADB exclusivo','LIRA_ANDROID_ADB_PID']]){
      const value=process.env[key];if(!value)continue
      const pid=Number(value)
      if(!Number.isInteger(pid)||pid<=0)throw new Error(`Identificador de ${name} invalido.`)
      try{process.kill(pid,0)}catch{throw new Error(`${name} encerrou durante o teste; consulte os logs Android.`)}
    }
  },
  trace(event){
    appendFileSync(join(data,'adb-recovery.jsonl'),JSON.stringify({at:new Date().toISOString(),...event})+'\n')
    console.log(`[--muted] ADB: ${event.event}`)
  },
  onReconnect(direct){
    for(const value of reversed)direct('reverse',`tcp:${value}`,`tcp:${value}`)
  }})
const android=(...args)=>transport.command(...args)
function start(file,args,name){const output=openSync(join(data,name+'.log'),'w');const child=spawn(file,args,{windowsHide:true,stdio:['ignore',output,output]});closeSync(output);children.push(child);return child}
async function wait(test,label,timeout=30000){const until=Date.now()+timeout;while(Date.now()<until){if(await test())return;await sleep(150)}throw new Error('Tempo esgotado: '+label)}
async function port(){const server=createServer();await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));const port=server.address().port;await new Promise(resolve=>server.close(resolve));return port}
try {
  if(android('shell','getprop','ro.kernel.qemu').trim()!=='1')throw new Error('Este teste usa apenas emulador Android isolado, pois limpa os dados do pacote de teste.')
  emulatorValidated=true
  // ADB is available before Android finishes its first boot. Wait for the
  // framework and package manager before installing or starting UI tests.
  // A fresh AVD can still be starting system services after two minutes.
  await wait(()=>android('shell','getprop','sys.boot_completed').trim()==='1'
    && android('shell','getprop','init.svc.bootanim').trim()==='stopped'
    && android('shell','pm','path','android').trim().startsWith('package:'),'inicialização do Android',240000)
  transport.identify()
  // Keep startup failures even when first-boot system chatter fills logcat.
  start(adb,['-s',device,'logcat','-v','threadtime','LiraAndroid:E','AndroidRuntime:E','libc:F','*:S'],'app')
  // Reduce rendering work while preserving the Pixel 6's logical viewport.
  android('shell','wm','size','720x1600');android('shell','wm','density','280')
  const relayPort=await port(),apiPort=await port()
  const updatesDir=join(data,'updates');mkdirSync(updatesDir,{recursive:true})
  start(process.execPath,[join(root,'tests/fixtures/native-catalog-server.cjs'),data,String(relayPort)],'catalog')
  start(process.execPath,[join(root,'tests/fixtures/native-update-server.cjs'),updatesDir],'updates')
  await wait(()=>existsSync(join(data,'relay-address.txt')),'catálogo local')
  await wait(()=>existsSync(join(updatesDir,'endpoint.txt')),'servidor de atualizações')
  const catalog=readFileSync(join(data,'endpoint-1.txt'),'utf8'),relayAddress=readFileSync(join(data,'relay-address.txt'),'utf8')
  const updatesEndpoint=readFileSync(join(updatesDir,'endpoint.txt'),'utf8')
  const node=process.env.LIRA_P2P_NODE || join(root,'target/release/lira-p2p-node'+(process.platform==='win32'?'.exe':''))
  const peer=process.env.LIRA_ANDROID_PEER || join(root,'android/rust/target/release/examples/test_peer'+(process.platform==='win32'?'.exe':''))
  start(node,['--data',join(data,'relay'),'--listen',`/ip4/127.0.0.1/tcp/${relayPort}/ws`,'--advertise',relayAddress,'--catalog-url',catalog],'relay')
  start(peer,[join(data,'peer'),catalog,String(apiPort)],'peer')
  await wait(async()=>{try{return(await fetch(`http://127.0.0.1:${apiPort}/api`,{method:'POST',body:'{"action":"snapshot"}'})).ok}catch{return false}},'participante Rust')
  for(const value of [new URL(catalog).port,new URL(updatesEndpoint).port,relayAddress.split('/')[4],apiPort]){android('reverse',`tcp:${value}`,`tcp:${value}`);reversed.push(value)}
  const apk=process.env.LIRA_ANDROID_APK || join(root,'android/app/build/outputs/apk/debug/app-debug.apk')
  const tests=join(root,'android/app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk')
  android('install','-r',apk);android('install','-r',tests);android('shell','pm','clear','dev.lira.clean')
  android('shell','pm','grant','dev.lira.clean','android.permission.POST_NOTIFICATIONS')
  android('shell','pm','grant','dev.lira.clean','android.permission.RECORD_AUDIO')
  android('shell','input','keyevent','KEYCODE_WAKEUP');android('shell','wm','dismiss-keyguard')
  android('shell','settings','put','secure','immersive_mode_confirmations','confirmed')
  for(const restore of [false,true]){
    android('shell','am','force-stop','dev.lira.clean')
    const result=android('shell','am','instrument','-w','-r','-e','peer_api',`http://127.0.0.1:${apiPort}/api`,'-e','catalog',catalog,'-e','restore',String(restore),'dev.lira.clean.test/dev.lira.clean.LiraJourney')
    writeFileSync(join(data,restore?'restore.txt':'journey.txt'),result)
    if(!result.includes('INSTRUMENTATION_CODE: -1') || result.includes('FAIL:'))throw new Error(result)
    if(!restore)for(const name of ['grupos','conversa','transmissao','transmissao-svc']){
      const capture=spawnSync(adb,['-s',device,'exec-out','run-as','dev.lira.clean','cat',`cache/${name}.png`],{windowsHide:true,timeout:10000,maxBuffer:4*1024*1024})
      if(capture.status===0 && capture.stdout.subarray(0,4).toString('hex')==='89504e47')writeFileSync(join(data,`${name}.png`),capture.stdout)
    }
    console.log(result.trim())
  }
  const expectedApk=readFileSync(join(updatesDir,'apk.bin'))
  const expectedSha=createHash('sha256').update(expectedApk).digest('hex')
  for(const scenario of ['current','older','preview','offline','bad-hash','signature','retry','new','github']){
    android('shell','am','force-stop','dev.lira.clean')
    android('shell','run-as','dev.lira.clean','rm','-rf','files/profile/updates','files/profile/update-installer-test.json')
    const result=android('shell','am','instrument','-w','-r','-e','peer_api',`http://127.0.0.1:${apiPort}/api`,'-e','catalog',catalog,'-e','updates',updatesEndpoint,'-e','update_case',scenario,'dev.lira.clean.test/dev.lira.clean.LiraJourney')
    writeFileSync(join(data,`updates-${scenario}.txt`),result)
    if(!result.includes('INSTRUMENTATION_CODE: -1') || result.includes('FAIL:'))throw new Error(result)
    if(!existsSync(join(updatesDir,`checked-${scenario}`)))throw new Error(`O aplicativo Android não consultou o cenário de atualização: ${scenario}`)
    if(scenario==='retry' || scenario==='new' || scenario==='github'){
      const downloaded=spawnSync(adb,['-s',device,'exec-out','run-as','dev.lira.clean','cat','files/profile/updates/Lira-Clean-999.0.0.apk'],{windowsHide:true,timeout:10000,maxBuffer:4*1024*1024})
      if(downloaded.status!==0 || !downloaded.stdout.equals(expectedApk))throw new Error(`O APK baixado difere da release no cenário ${scenario}.`)
      const marker=JSON.parse(android('shell','run-as','dev.lira.clean','cat','files/profile/update-installer-test.json'))
      if(marker.version!=='999.0.0' || marker.sha256!==expectedSha || marker.uri!=='content://dev.lira.clean.apk/updates/Lira-Clean-999.0.0.apk'){
        throw new Error(`Marcador de instalação inválido no cenário ${scenario}: ${JSON.stringify(marker)}`)
      }
    }
    console.log(result.trim())
  }
  const log=readFileSync(join(data,'requests.jsonl'),'utf8')
  if(/lira:\/\/|Sala Android E2E|Minha sala Android/.test(log))throw new Error('Dados privados foram enviados ao catálogo.')
  console.log('Android E2E passou. Relatórios: '+data)
} catch(error) {
  if(emulatorValidated){
  for(const [name,args] of [
    ['logcat.log',['logcat','-d','-t','3000','-v','threadtime']],
    ['last-anr.log',['shell','dumpsys','activity','lastanr']],
    ['activities.log',['shell','dumpsys','activity','activities']],
    ['windows.log',['shell','dumpsys','window','windows']],
  ]){try{writeFileSync(join(data,name),android(...args))}catch(diagnostic){console.error(`Falha ao coletar ${name}: ${diagnostic.message}`)}}
  try {
    android('shell','uiautomator','dump','/sdcard/lira-e2e-window.xml')
    writeFileSync(join(data,'window.xml'),android('shell','cat','/sdcard/lira-e2e-window.xml'))
  } catch(diagnostic){console.error(`Falha ao coletar a interface: ${diagnostic.message}`)}
  }
  throw error
} finally {
  for(const value of reversed){try{android('reverse','--remove',`tcp:${value}`)}catch{}}
  if(emulatorValidated){try{android('shell','am','force-stop','dev.lira.clean')}catch{}}
  for(const child of children.reverse())child.kill()
}
