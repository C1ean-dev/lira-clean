import { connect } from 'node:net'
import { spawn } from 'node:child_process'

// Only a fixed loopback upstream is accepted. Request parameters never choose it.
export function createP2PRelayProxy({ upstream = process.env.LIRA_P2P_RELAY_UPSTREAM, maxConnections=256 } = {}) {
  let target
  if (upstream) {
    target=new URL(upstream)
    if (target.protocol!=='ws:' || !['127.0.0.1','[::1]'].includes(target.hostname) || target.username || target.password || target.search || target.hash) throw new Error('P2P relay upstream must use a fixed loopback WebSocket address')
  }
  let active=0
  return function upgrade(req,socket,head) {
    if (!target || active>=maxConnections) {socket.end('HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n');return}
    if (req.method!=='GET' || req.headers.upgrade?.toLowerCase()!=='websocket' || !req.headers['sec-websocket-key']) {socket.destroy();return}
    active++
    const backend=connect({host:target.hostname.replace(/^\[|\]$/g,''),port:Number(target.port || 80)})
    let finished=false
    const close=()=>{if(finished)return;finished=true;active--;socket.destroy();backend.destroy()}
    socket.on('error',close).on('close',close)
    backend.on('error',close).on('close',close)
    backend.setTimeout(10000,close)
    backend.once('data',()=>backend.setTimeout(0))
    backend.once('connect',()=>{
      const headers=[`GET ${target.pathname || '/'} HTTP/1.1`,`Host: ${target.host}`]
      for(const name of ['upgrade','connection','sec-websocket-key','sec-websocket-version','sec-websocket-protocol']) {
        const value=req.headers[name]
        if(typeof value==='string' && !/[\r\n]/.test(value)) headers.push(`${name}: ${value}`)
      }
      backend.write(headers.join('\r\n')+'\r\n\r\n')
      if(head.length)backend.write(head)
      socket.pipe(backend).pipe(socket)
    })
  }
}

export function startManagedP2PRelay({env=process.env,spawnProcess=spawn}={}) {
  if(!env.LIRA_P2P_RELAY_BIN)return ()=>{}
  const advertise=env.LIRA_P2P_RELAY_ADVERTISE || (env.RENDER_EXTERNAL_HOSTNAME ? `/dns4/${env.RENDER_EXTERNAL_HOSTNAME}/tcp/443/tls/x-parity-ws/%2Fp2p%2Frelay` : '')
  if(!advertise)throw new Error('LIRA_P2P_RELAY_ADVERTISE or RENDER_EXTERNAL_HOSTNAME is required for the managed native relay')
  const ownCatalog=env.LIRA_P2P_CATALOG_URL || (env.RENDER_EXTERNAL_HOSTNAME ? `https://${env.RENDER_EXTERNAL_HOSTNAME}/p2p/catalog/v1` : 'https://lira-signaling.onrender.com/p2p/catalog/v1')
  const args=['--data',env.LIRA_P2P_RELAY_DATA || '/var/lib/lira/relay','--listen',env.LIRA_P2P_RELAY_LISTEN || '/ip4/127.0.0.1/tcp/9001/ws','--advertise',advertise]
  for(const url of new Set([ownCatalog,...(env.LIRA_P2P_FEDERATE_RENDER==='false'?[]:['https://lira-signaling.onrender.com/p2p/catalog/v1'])]))args.push('--catalog-url',url)
  let child,stopped=false,timer
  const start=()=>{
    child=spawnProcess(env.LIRA_P2P_RELAY_BIN,args,{stdio:'inherit',windowsHide:true})
    let scheduled=false
    const retry=()=>{if(!stopped&&!scheduled){scheduled=true;timer=setTimeout(start,5000);timer.unref()}}
    child.once('exit',retry).once('error',retry)
  }
  start()
  return ()=>{stopped=true;clearTimeout(timer);child?.kill('SIGTERM')}
}
