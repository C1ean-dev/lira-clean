import test from 'node:test'
import assert from 'node:assert/strict'
import {spawnSync} from 'node:child_process'
import {dirname, resolve, join} from 'node:path'
import {fileURLToPath} from 'node:url'

const root=resolve(dirname(fileURLToPath(import.meta.url)),'..')
test('native file selection waits for the modal to close and the owner to become usable', {skip:process.platform!=='win32'},()=>{
  const result=spawnSync('powershell.exe',['-NoLogo','-NoProfile','-ExecutionPolicy','Bypass','-File',
    join(root,'tests/native-file-dialog.test.ps1'),'-Repository',root],
  {encoding:'utf8',windowsHide:true,timeout:20000,maxBuffer:1024*1024})
  assert.equal(result.status,0,`${result.error ?? ''}\n${result.stdout}\n${result.stderr}`)
  assert.deepEqual(JSON.parse(result.stdout.trim().replace(/^\uFEFF/,'')),[
    'await-modal-close-without-reusing-destroyed-element','blocked-parent-deadline',
  ])
})
