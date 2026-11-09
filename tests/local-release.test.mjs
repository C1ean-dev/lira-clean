import test from 'node:test'
import assert from 'node:assert/strict'
import {mkdtempSync, mkdirSync, writeFileSync, appendFileSync, readFileSync, copyFileSync, existsSync} from 'node:fs'
import {join, resolve, dirname} from 'node:path'
import {fileURLToPath} from 'node:url'
import {spawnSync} from 'node:child_process'
import {apk, installer, versionPlan, verifyArtifacts} from '../scripts/local-release.mjs'

const root=resolve(dirname(fileURLToPath(import.meta.url)),'..')
const target=join(root,'target');mkdirSync(target,{recursive:true})

test('local releases reserve drafts, reject duplicate and older versions, and advance Android codes',()=>{
  const releases=[{tag_name:'v0.1.2'}, {tag_name:'v0.1.3',draft:true}, {tag_name:'v99.0.0-preview.1',prerelease:true}]
  assert.deepEqual(versionPlan(releases,'0.1.0'),{version:'0.1.4',code:1004})
  assert.throws(()=>versionPlan(releases,'0.1.0','0.1.3'))
  assert.throws(()=>versionPlan(releases,'0.1.0','0.0.9'))
  assert.throws(()=>versionPlan([],'0.1.0','1.1000.0'))
  assert.throws(()=>versionPlan([],'0.1.0','2101.0.0'))
  assert.equal(versionPlan([],'0.1.0','1.2.3').code,1002003)
  assert.equal(versionPlan([{tag_name:'android-v0.1.8',prerelease:true}],'0.1.0').version,'0.1.9')
})

test('release verification requires both packages and their shared checksums',()=>{
  const directory=mkdtempSync(join(target,'release-integrity-'))
  assert.throws(()=>verifyArtifacts(directory,true))
  writeFileSync(join(directory,installer),Buffer.from('4d5a000000000000','hex'))
  assert.throws(()=>verifyArtifacts(directory,true))
  writeFileSync(join(directory,apk),'')
  assert.throws(()=>verifyArtifacts(directory,true),/formato/)
  writeFileSync(join(directory,apk),'not an apk')
  assert.throws(()=>verifyArtifacts(directory,true),/formato/)
  writeFileSync(join(directory,apk),Buffer.from('504b030400000000','hex'))
  const checksums=verifyArtifacts(directory,true)
  assert.deepEqual(checksums.split('\n').map(line=>line.slice(66)),[installer,apk])
  assert.equal(verifyArtifacts(directory),checksums)
  writeFileSync(join(directory,'SHA256SUMS.txt'),checksums.split('\n')[0]+'\n')
  assert.throws(()=>verifyArtifacts(directory),/Checksum/)
  verifyArtifacts(directory,true)
  appendFileSync(join(directory,apk),'changed')
  assert.throws(()=>verifyArtifacts(directory),/Checksum/)
})

test('one-click CLI builds, tests and publishes only verified sources and artifacts', {skip:process.platform!=='win32'},()=>{
  const directory=mkdtempSync(join(target,'release-cli with spaces-'))
  const result=spawnSync('powershell.exe',['-NoLogo','-NoProfile','-ExecutionPolicy','Bypass','-File',join(root,'tests/local-release.e2e.ps1'),'-Repository',root,'-Sandbox',directory],{encoding:'utf8',windowsHide:true,timeout:120000,maxBuffer:4*1024*1024})
  assert.equal(result.status,0,`${result.stdout}\n${result.stderr}`)
  const scenarios=JSON.parse(readFileSync(join(directory,'results.json'),'utf8').replace(/^\uFEFF/,''))
  assert.deepEqual(scenarios.map(item=>item.scenario),['success','test-failure','windows-ui-failure','android-ui-failure','source-change','corrupt-apk','corrupt-installer','build-only','secret'])
  assert.ok(scenarios.every(item=>item.passed))
})

test('Publicar Atualizacao installs missing tools and reuses them on the next run', {skip:process.platform!=='win32'},()=>{
  const directory=mkdtempSync(join(target,'release-setup with spaces-'))
  const put=(path,text='fixture')=>{
    const file=join(directory,path)
    mkdirSync(dirname(file),{recursive:true})
    writeFileSync(file,text)
  }
  for(const file of ['Publicar-Atualizacao.cmd','scripts/Publicar-Atualizacao.ps1','scripts/release-local-core.ps1','scripts/release-setup.ps1']){
    mkdirSync(dirname(join(directory,file)),{recursive:true})
    copyFileSync(join(root,file),join(directory,file))
  }
  const entry=join(directory,'scripts/Publicar-Atualizacao.ps1')
  writeFileSync(entry,readFileSync(entry,'utf8').replace('Local\\LiraCleanRelease','Local\\LiraCleanReleaseSetupFixture'))
  appendFileSync(join(directory,'scripts/release-setup.ps1'),'\n'+readFileSync(join(root,'tests/fixtures/release-setup-tools.ps1'),'utf8'))
  const env={...process.env}
  for(const key of Object.keys(env)){
    if(['PATH','WINDOWSSDKDIR','VCTOOLSREDISTDIR','VSINSTALLDIR','JAVA_HOME','ANDROID_HOME','ANDROID_SDK_ROOT','RUSTUP_TOOLCHAIN'].includes(key.toUpperCase()))delete env[key]
  }
  const system=join(process.env.SystemRoot,'System32')
  Object.assign(env,{
    LIRA_FIXTURE_ROOT:directory,LIRA_FIXTURE_BIN:join(directory,'bin'),
    CARGO_HOME:join(directory,'cargo'),RUSTUP_HOME:join(directory,'rustup'),
    JAVA_HOME:join(directory,'java8'),Path:[join(directory,'bin'),system,join(system,'WindowsPowerShell/v1.0')].join(';'),
  })
  put('bin/winget.exe')
  put('program files/nodejs/node.exe','20.0.0')
  put('java8/bin/java.exe','java 8')
  put('java8/bin/javac.exe')
  put('sdk/platforms/android-35/android.jar')
  put('android/gradlew.bat')
  put('release.local.json',JSON.stringify({AndroidSdk:join(directory,'sdk'),CargoHttpMultiplexing:false}))
  const run=flag=>spawnSync(process.env.ComSpec || 'cmd.exe',['/d','/c',`Publicar-Atualizacao.cmd ${flag} < NUL`],{cwd:directory,env,encoding:'utf8',windowsHide:true,timeout:45000})
  const log=join(directory,'steps.txt')
  const check=run('-CheckOnly')
  assert.equal(check.status,1,`${check.stdout?.slice(0,3000)}\n${check.stderr}`)
  assert.match(check.stdout,/Node\.js 22\.12/)
  assert.doesNotMatch(readFileSync(log,'utf8'),/Instalar/)
  const prepare=run('-SetupOnly')
  assert.equal(prepare.status,0,`${prepare.stdout}\n${prepare.stderr}`)
  assert.match(prepare.stdout,/Ferramentas de publicacao prontas/)
  const steps=readFileSync(log,'utf8')
  for(const name of ['OpenJS.NodeJS.LTS','Git.Git','GitHub.cli','NSIS.NSIS','EclipseAdoptium.Temurin.17.JDK','Microsoft.VisualStudio.2022.BuildTools','Kitware.CMake','Ninja-build.Ninja','Rust e Cargo','rustfmt','clippy','cargo-ndk','destinos Rust para Android','pacotes do Android SDK']){
    assert.ok(steps.split(/\r?\n/).includes(`Instalar ${name}`),name)
  }
  assert.ok(existsSync(join(env.CARGO_HOME,'bin/cargo.exe')))
  assert.ok(existsSync(join(directory,'sdk/system-images/android-35/google_apis/x86_64/system.img')))
  const retry=run('-SetupOnly')
  assert.equal(retry.status,0,`${retry.stdout}\n${retry.stderr}`)
  assert.doesNotMatch(readFileSync(log,'utf8').slice(steps.length),/Instalar|Android CLI|Licencas/)
})
