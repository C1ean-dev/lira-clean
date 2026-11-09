import test from 'node:test'
import assert from 'node:assert/strict'
import {mkdtempSync, mkdirSync, writeFileSync, appendFileSync, readFileSync} from 'node:fs'
import {join, resolve, dirname} from 'node:path'
import {fileURLToPath} from 'node:url'
import {spawnSync} from 'node:child_process'
import {apk, installer, versionPlan, verifyArtifact} from '../scripts/local-release.mjs'

const root=resolve(dirname(fileURLToPath(import.meta.url)),'..')
const target=join(root,'target');mkdirSync(target,{recursive:true})

test('local releases reserve drafts, reject duplicate and older versions, and advance Android codes',()=>{
  const releases=[{tag_name:'v0.1.2'}, {tag_name:'v0.1.3',draft:true}, {tag_name:'v99.0.0-preview.1',prerelease:true}]
  assert.deepEqual(versionPlan(releases,'0.1.0'),{version:'0.1.4',code:1004,windowsTag:'v0.1.4',androidTag:'android-v0.1.4'})
  assert.throws(()=>versionPlan(releases,'0.1.0','0.1.3'))
  assert.throws(()=>versionPlan(releases,'0.1.0','0.0.9'))
  assert.throws(()=>versionPlan([],'0.1.0','1.1000.0'))
  assert.throws(()=>versionPlan([],'0.1.0','2101.0.0'))
  assert.equal(versionPlan([],'0.1.0','1.2.3').code,1002003)
  assert.equal(versionPlan([{tag_name:'android-v0.1.8',prerelease:true}],'0.1.0').version,'0.1.9')
})

test('artifact verification refuses missing, empty, wrong-format and tampered downloads',()=>{
  const directory=mkdtempSync(join(target,'release-integrity-'))
  assert.throws(()=>verifyArtifact(directory,apk,true))
  writeFileSync(join(directory,apk),'not an apk')
  assert.throws(()=>verifyArtifact(directory,apk,true))
  writeFileSync(join(directory,apk),Buffer.from('504b030400000000','hex'))
  verifyArtifact(directory,apk,true);verifyArtifact(directory,apk)
  appendFileSync(join(directory,apk),'changed')
  assert.throws(()=>verifyArtifact(directory,apk),/Checksum/)
  assert.throws(()=>verifyArtifact(directory,'../private.pem',true))
  writeFileSync(join(directory,installer),Buffer.from('4d5a000000000000','hex'))
  verifyArtifact(directory,installer,true);verifyArtifact(directory,installer)
})

test('one-click CLI builds, tests and publishes only verified sources and artifacts', {skip:process.platform!=='win32'},()=>{
  const directory=mkdtempSync(join(target,'release-cli with spaces-'))
  const result=spawnSync('powershell.exe',['-NoLogo','-NoProfile','-ExecutionPolicy','Bypass','-File',join(root,'tests/local-release.e2e.ps1'),'-Repository',root,'-Sandbox',directory],{encoding:'utf8',windowsHide:true,timeout:120000,maxBuffer:4*1024*1024})
  assert.equal(result.status,0,`${result.stdout}\n${result.stderr}`)
  const scenarios=JSON.parse(readFileSync(join(directory,'results.json'),'utf8').replace(/^\uFEFF/,''))
  assert.deepEqual(scenarios.map(item=>item.scenario),['success','test-failure','windows-ui-failure','android-ui-failure','source-change','corrupt-download','build-only','secret'])
  assert.ok(scenarios.every(item=>item.passed))
})
