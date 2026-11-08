const http=require('node:http');const fs=require('node:fs');const path=require('node:path')
const directory=process.argv[2]
;(async()=>{
  const {createP2PCatalog}=await import('../../services/p2p-catalog.mjs')
  const {createP2PRelayProxy}=await import('../../services/p2p-relay.mjs')
  // A second identity reaches Mika only through Nara's encrypted room gossip.
  // It offers discovery, so no test client dials an unserved relay.
  const {generateKeyPairSync,sign}=require('node:crypto')
  const {publicKey,privateKey}=generateKeyPairSync('ed25519')
  const public_key=Buffer.concat([Buffer.from([8,1,18,32]),publicKey.export({type:'spki',format:'der'}).subarray(-32)])
  const alphabet='123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz'
  let number=BigInt('0x'+Buffer.concat([Buffer.from([0,36]),public_key]).toString('hex')),peer_id=''
  while(number){peer_id=alphabet[Number(number%58n)]+peer_id;number/=58n}
  peer_id='1'+peer_id
  const issued=Math.floor(Date.now()/1000)
  const payload=Buffer.from(JSON.stringify({version:1,public_key:[...public_key],peer_id,issued,expires:issued+600,addresses:[`/ip4/127.0.0.1/tcp/1/p2p/${peer_id}`],relay:false}))
  fs.writeFileSync(path.join(directory,'update.json'),JSON.stringify({version:1,nodes:[{payload:payload.toString('base64url'),signature:sign(null,payload,privateKey).toString('base64url')}],sources:[]}))
  const catalogs=[]
  for(let index=1;index<=2;index++){
    const handler=createP2PCatalog({env:{LIRA_P2P_CATALOG_URL:'http://127.0.0.1/local',LIRA_P2P_FEDERATE_RENDER:'false'},allowLocal:true})
    const server=http.createServer((req,res)=>{
      if(req.url!=='/p2p/catalog/v1'){res.writeHead(404).end();return}
      let bytes='';req.on('data',chunk=>{bytes+=chunk;if(bytes.length>128*1024)req.destroy()})
      req.on('end',()=>{
        try{req.body=bytes?JSON.parse(bytes):undefined}catch{res.writeHead(400).end();return}
        fs.appendFileSync(path.join(directory,'requests.jsonl'),JSON.stringify({source:index,method:req.method,body:req.body})+'\n')
        handler(req,res)
      })
    })
    await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve))
    catalogs.push(server)
    fs.writeFileSync(path.join(directory,`endpoint-${index}.txt`),`http://127.0.0.1:${server.address().port}/p2p/catalog/v1`)
  }
  const relay=http.createServer((_req,res)=>res.writeHead(404).end())
  const proxy=createP2PRelayProxy({upstream:`ws://127.0.0.1:${Number(process.argv[3])}/`})
  relay.on('upgrade',(req,socket,head)=>{if(req.url==='/p2p/relay')proxy(req,socket,head);else socket.destroy()})
  await new Promise(resolve=>relay.listen(0,'127.0.0.1',resolve))
  fs.writeFileSync(path.join(directory,'relay-address.txt'),`/ip4/127.0.0.1/tcp/${relay.address().port}/x-parity-ws/%2Fp2p%2Frelay`)
  const timer=setInterval(()=>{if(fs.existsSync(path.join(directory,'stop-catalogs'))){for(const server of catalogs){server.close();server.closeAllConnections()}clearInterval(timer);fs.writeFileSync(path.join(directory,'catalogs-stopped'),'ok')}},100)
})().catch(error=>{console.error(error);process.exitCode=1})
