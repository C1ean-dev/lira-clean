import {execFileSync} from 'node:child_process'
import {cpSync,existsSync,mkdirSync,readFileSync,readdirSync,writeFileSync} from 'node:fs'
import {dirname,join,resolve} from 'node:path'
import {fileURLToPath} from 'node:url'

export function prepareNotices(metadata, assets) {
  const graph=new Map(metadata.resolve.nodes.map(node=>[node.id,node.deps]))
  const used=new Set(),pending=[metadata.resolve.root]
  while(pending.length){const id=pending.pop();if(used.has(id))continue;used.add(id);for(const dependency of graph.get(id)??[])if(dependency.dep_kinds.some(({kind})=>kind!=='dev'))pending.push(dependency.pkg)}
  const packages=metadata.packages.filter(pkg=>pkg.source&&used.has(pkg.id)).sort((a,b)=>a.name.localeCompare(b.name)||a.version.localeCompare(b.version))
  const notices=['Lira Clean Android — licenças de código aberto\n\nOs componentes abaixo mantêm suas respectivas licenças. O fonte de attohttpc está incluído no APK em assets/open-source/ e também está disponível no endereço indicado.']
  mkdirSync(assets,{recursive:true})
  for(const pkg of packages){
    const directory=dirname(pkg.manifest_path)
    const files=new Set(readdirSync(directory,{withFileTypes:true}).filter(item=>item.isFile()&&/^(licen[sc]es?|copying|notice|copyright|unlicense)(?:[._-]|$)/i.test(item.name)).map(item=>item.name))
    if(pkg.license_file)files.add(pkg.license_file)
    const texts=[...files].sort().filter(file=>existsSync(join(directory,file))).map(file=>file+'\n\n'+readFileSync(join(directory,file),'utf8').trim())
    const source=`https://crates.io/api/v1/crates/${pkg.name}/${pkg.version}/download`
    notices.push([pkg.name+' '+pkg.version,pkg.license,pkg.repository,'Fonte original: '+source,...texts].filter(Boolean).join('\n\n'))
    if(pkg.license?.includes('MPL-2.0')){
      if(pkg.name!=='attohttpc'||pkg.version!=='0.30.1')throw new Error('Revise a distribuição do novo componente MPL antes de gerar o APK.')
      cpSync(directory,join(assets,'open-source',pkg.name+'-'+pkg.version),{recursive:true})
    }
  }
  writeFileSync(join(assets,'open-source-notices.txt'),notices.join('\n\n-------------------------------------------------------------------------------\n\n'))
  return packages.length
}
if(process.argv[1]&&resolve(process.argv[1])===fileURLToPath(import.meta.url)){
  const root=resolve(dirname(fileURLToPath(import.meta.url)),'..')
  const metadata=JSON.parse(execFileSync('cargo',['metadata','--locked','--format-version','1','--filter-platform','aarch64-linux-android','--manifest-path',join(root,'android/rust/Cargo.toml')],{encoding:'utf8',maxBuffer:24*1024*1024}))
  console.log(`Avisos Android preparados para ${prepareNotices(metadata,join(root,'android/app/src/main/assets'))} dependências.`)
}
