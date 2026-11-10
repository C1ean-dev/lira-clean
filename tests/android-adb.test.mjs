import test from 'node:test'
import assert from 'node:assert/strict'
import {spawnSync} from 'node:child_process'
import {dirname, resolve, join} from 'node:path'
import {fileURLToPath} from 'node:url'

const root=resolve(dirname(fileURLToPath(import.meta.url)),'..')
test('Android release closes its private ADB server and rejects startup failures', {skip:process.platform!=='win32'},()=>{
  const result=spawnSync('powershell.exe',['-NoLogo','-NoProfile','-ExecutionPolicy','Bypass','-File',
    join(root,'tests/android-adb.test.ps1'),'-Repository',root],
  {encoding:'utf8',windowsHide:true,timeout:25000,maxBuffer:1024*1024})
  assert.equal(result.status,0,`${result.error ?? ''}\n${result.stdout}\n${result.stderr}`)
  assert.deepEqual(JSON.parse(result.stdout.trim().replace(/^\uFEFF/,'')),[
    'pipeline-returns-after-owned-server-exits','journey-failure-cleans-server','startup-failure','startup-deadline',
  ])
})
