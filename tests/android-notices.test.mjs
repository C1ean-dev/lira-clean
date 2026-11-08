import test from 'node:test'
import assert from 'node:assert/strict'
import {mkdtempSync,mkdirSync,readFileSync,writeFileSync,rmSync,realpathSync} from 'node:fs'
import {tmpdir} from 'node:os'
import {join,relative,isAbsolute} from 'node:path'
import {prepareNotices} from '../scripts/android-notices.mjs'

test('Android bundles dependency notices and unchanged MPL source while excluding dev-only packages',t=>{
  const temporary=realpathSync(tmpdir()),folder=mkdtempSync(join(temporary,'lira-android-notices-'))
  t.after(()=>{const target=realpathSync(folder),child=relative(temporary,target);assert.ok(child&&!child.startsWith('..')&&!isAbsolute(child));rmSync(target,{recursive:true,force:true})})
  const source=join(folder,'attohttpc');mkdirSync(join(source,'src'),{recursive:true});writeFileSync(join(source,'LICENSE'),'MPL-2.0 fixture');writeFileSync(join(source,'src/lib.rs'),'// unchanged upstream fixture\n')
  const dependency={id:'http',name:'attohttpc',version:'0.30.1',license:'MPL-2.0',manifest_path:join(source,'Cargo.toml'),source:'registry+test'}
  const metadata={resolve:{root:'app',nodes:[{id:'app',deps:[{pkg:'http',dep_kinds:[{kind:null}]},{pkg:'tests',dep_kinds:[{kind:'dev'}]}]},{id:'http',deps:[]}]},packages:[dependency,{...dependency,id:'tests',name:'dev-only'}]}
  const assets=join(folder,'assets');assert.equal(prepareNotices(metadata,assets),1)
  const notices=readFileSync(join(assets,'open-source-notices.txt'),'utf8');assert.ok(notices.includes('attohttpc 0.30.1'));assert.ok(notices.includes('MPL-2.0 fixture'));assert.ok(!notices.includes('dev-only'))
  assert.equal(readFileSync(join(assets,'open-source/attohttpc-0.30.1/src/lib.rs'),'utf8'),'// unchanged upstream fixture\n')
})
