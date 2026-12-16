import assert from 'node:assert/strict'
import {execFileSync, spawnSync} from 'node:child_process'
import {createHash} from 'node:crypto'
import {existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync} from 'node:fs'
import {tmpdir} from 'node:os'
import {join, resolve} from 'node:path'
import test from 'node:test'

const workflow = readFileSync(new URL('../.github/workflows/release-packages.yml', import.meta.url), 'utf8').replaceAll('\r\n', '\n')
const bash = process.platform === 'win32'
  ? resolve(execFileSync('git', ['--exec-path'], {encoding: 'utf8'}).trim(), '..', '..', '..', 'bin', 'bash.exe')
  : 'bash'
const mergeSha = 'a'.repeat(40)
const tag = 'v0.1.8'
const installer = 'Lira-Clean-Nativo-Windows-x64-Setup.exe'
const apk = 'Lira-Clean-Android-ARM64-preview.apk'
const apkFixture = Buffer.from('UEsDBBQAAAAAAHSfiF3uQOUFBwAAAAcAAAALAAAAY2xhc3Nlcy5kZXhmaXh0dXJlUEsBAhQAFAAAAAAAdJ+IXe5A5QUHAAAABwAAAAsAAAAAAAAAAAAAAIABAAAAAGNsYXNzZXMuZGV4UEsFBgAAAAABAAEAOQAAADAAAAAAAA==', 'base64')

function runStep(name, cwd, env) {
  const step = workflow.split(`      - name: ${name}\n`)[1]
  const script = /^        run: \|\n((?:^ {10}[^\n]*\n|^\n)+)/m.exec(step)?.[1]
  assert.ok(script, `Missing shell script for ${name}`)
  const gh = `
sleep() { :; }
gh() {
  printf 'gh %s\\n' "$*" >&2
  case "$*" in
    "api repos/$GH_REPO/commits/$GITHUB_SHA/pulls "*) [[ -z "$MOCK_PR" ]] || echo "$MOCK_PR" ;;
    "api repos/$GH_REPO/compare/$GITHUB_SHA...$MOCK_CURRENT "*) echo "$MOCK_RELATION" ;;
    "api --paginate repos/$GH_REPO/releases?per_page=100 "*) printf '%s\\n' 'pr-15-3c37b17126c7' 'v0.1.6' 'v0.1.7' "$MOCK_VERSION" ;;
    'release list '*) [[ -z "$MOCK_CURRENT" ]] || echo "$MOCK_CURRENT" ;;
    'release view '*) [[ -n "$MOCK_RELEASE" ]] && printf '%s\\n' "$MOCK_RELEASE" ;;
    'release create '*|'release edit '*|'release upload '*) ;;
    *) return 1 ;;
  esac
}
keytool() {
  printf 'keytool %s\\n' "$*" >&2
  [[ "$MOCK_KEYTOOL" == pass ]] || return 1
  printf 'Alias name: androiddebugkey\\nCertificate fingerprints:\\n\\t SHA256: %s\\n' "$MOCK_KEYSTORE_SHA256"
}
`
  const result = spawnSync(bash, ['-s'], {
    cwd,
    env: {...process.env, GH_REPO: 'example/lira-clean', GITHUB_OUTPUT: 'output', GITHUB_ENV: 'github_env', SOURCE_SHA: '', RELEASE_TAG: '', MOCK_CURRENT: '', MOCK_PR: '', MOCK_RELEASE: '', MOCK_RELATION: 'ahead', MOCK_VERSION: '', MOCK_KEYTOOL: 'pass', MOCK_KEYSTORE_SHA256: 'D7:F0:C6:D0:44:1C:92:84:15:5C:C1:24:13:6B:C4:C2:80:E9:5D:1A:A8:9F:71:A8:AD:DE:54:08:27:2D:6E:0B', ...env},
    input: gh + script.replace(/^ {10}/gm, ''),
    encoding: 'utf8',
  })
  assert.ifError(result.error)
  return result
}

function workspace(t) {
  const cwd = mkdtempSync(join(tmpdir(), 'lira-release-workflow-'))
  t.after(() => rmSync(cwd, {recursive: true, force: true}))
  return cwd
}

test('only a push to main, a manual dispatch or a stable release starts package preparation', () => {
  assert.match(workflow, /\n  push:\n    branches: \[main\]/)
  assert.match(workflow, /workflow_dispatch:\n    inputs:\n      version:/)
  assert.match(workflow, /release:\n    types: \[published\]/)
  assert.match(workflow, /prepare:\n    if: >-\n      github\.event_name == 'workflow_dispatch' \|\|\n      \(github\.event_name == 'release' && github\.event\.release\.prerelease == false && !startsWith\(github\.event\.release\.tag_name, 'pr-'\)\) \|\|\n      github\.event_name == 'push'/)
  assert.match(workflow, /run: node --test tests\/release-workflow\.test\.mjs/)
  assert.match(workflow, /windows:\n    if: needs\.prepare\.outputs\.version != ''\n    needs: prepare/)
  assert.match(workflow, /android:\n    if: needs\.prepare\.outputs\.version != ''\n    needs: prepare/)
  assert.equal([...workflow.matchAll(/ref: \$\{\{ needs\.prepare\.outputs\.sha \}\}/g)].length, 2)
  assert.match(workflow, /attach:\n    if: needs\.prepare\.outputs\.tag != ''\n    needs: \[prepare, windows, android\]/)
  assert.match(workflow, /-PliraAbis=arm64-v8a assembleDebug/)
  assert.match(workflow, /cargo ndk --platform 26 -t arm64-v8a/)
  assert.match(workflow, /concurrency:\n  group: .*'merged-pr'.*\n  queue: max/)
  assert.match(workflow, /secrets\.LIRA_ANDROID_DEBUG_KEYSTORE_BASE64/)
  assert.match(workflow, /-PliraDebugKeystore=\$LIRA_DEBUG_KEYSTORE/)
  assert.match(workflow, /apksigner" verify --print-certs/)
  const appGradle = readFileSync(new URL('../android/app/build.gradle', import.meta.url), 'utf8')
  assert.match(appGradle, /findProperty\('liraDebugKeystore'\)/)
  assert.match(appGradle, /signingConfigs\s*\{\s*debug\s*\{/)
})

test('a merged PR publishes both packages and their checksums for the integrated commit', t => {
  const cwd = workspace(t)
  const env = {GITHUB_EVENT_NAME: 'push', GITHUB_SHA: mergeSha, MOCK_PR: '42'}
  const prepare = runStep('Resolve package version and source', cwd, env)
  assert.equal(prepare.status, 0, prepare.stderr)
  assert.ok(prepare.stderr.includes(`select(.merged_at != null and .base.ref == "main" and .merge_commit_sha == "${mergeSha}")`))
  const metadata = Object.fromEntries(readFileSync(join(cwd, 'output'), 'utf8').trim().split('\n').map(line => line.split('=')))
  assert.deepEqual(metadata, {version: '0.1.8', code: '1008', sha: mergeSha, tag, pr: '42'})

  mkdirSync(join(cwd, 'dist'))
  const installerFixture = Buffer.from('MZ installer fixture')
  writeFileSync(join(cwd, 'dist', installer), installerFixture)
  writeFileSync(join(cwd, 'dist', apk), apkFixture)
  const publishEnv = {...env, SOURCE_SHA: metadata.sha, RELEASE_TAG: metadata.tag, PR_NUMBER: metadata.pr}
  const publish = runStep('Verify packages and upload to release', cwd, publishEnv)
  assert.equal(publish.status, 0, publish.stderr)
  const commands = publish.stderr.trim().split('\n')
  assert.match(commands[1], new RegExp(`^gh release create ${tag} --target ${mergeSha} --draft --latest=false `))
  assert.equal(commands[2], `gh release upload ${tag} ${installer} ${apk} SHA256SUMS.txt --clobber`)
  assert.equal(commands.at(-1), `gh release edit ${tag} --draft=false --prerelease=false --latest=true`)
  const sums = readFileSync(join(cwd, 'dist', 'SHA256SUMS.txt'), 'utf8').replaceAll(' *', '  ')
  const checksum = data => createHash('sha256').update(data).digest('hex')
  assert.equal(sums, `${checksum(installerFixture)}  ${installer}\n${checksum(apkFixture)}  ${apk}\n`)

  const retryDraft = runStep('Verify packages and upload to release', cwd, {...publishEnv, MOCK_RELEASE: `true\t${mergeSha}`})
  assert.equal(retryDraft.status, 0, retryDraft.stderr)
  assert.deepEqual(retryDraft.stderr.trim().split('\n').slice(1), commands.slice(2))

  const retryPublished = runStep('Verify packages and upload to release', cwd, {...publishEnv, MOCK_RELEASE: `false\t${mergeSha}`})
  assert.equal(retryPublished.status, 0, retryPublished.stderr)
  assert.match(retryPublished.stdout, /already published/)
  assert.equal(retryPublished.stderr.trim().split('\n').length, 1)

  const newerTag = 'pr-43-bbbbbbbbbbbb'
  const lateBuild = runStep('Verify packages and upload to release', cwd, {...publishEnv, MOCK_CURRENT: newerTag})
  assert.equal(lateBuild.status, 0, lateBuild.stderr)
  assert.match(lateBuild.stderr, new RegExp(`gh api repos/example/lira-clean/compare/${mergeSha}\\.\\.\\.${newerTag} --jq \\.status`))
  assert.equal(lateBuild.stderr.trim().split('\n').at(-1), `gh release edit ${tag} --draft=false --prerelease=false --latest=false`)

  rmSync(join(cwd, 'dist', apk))
  const missingApk = runStep('Verify packages and upload to release', cwd, publishEnv)
  assert.notEqual(missingApk.status, 0)
  assert.equal(missingApk.stderr, '')
})

test('each subsequent merge advances both versions and a rerun cannot republish older code', t => {
  const env = {GITHUB_EVENT_NAME: 'push', GITHUB_SHA: mergeSha, MOCK_PR: '42', MOCK_CURRENT: tag}
  for (const [previous, next, code] of [['v0.1.8','0.1.9',1009], ['android-v0.1.999','0.2.0',2000], ['v0.999.999','1.0.0',1000000]]) {
    const cwd = workspace(t)
    const result = runStep('Resolve package version and source', cwd, {...env, MOCK_VERSION: previous, MOCK_RELATION: 'behind'})
    assert.equal(result.status, 0, result.stderr)
    assert.equal(readFileSync(join(cwd,'output'),'utf8'), `version=${next}\ncode=${code}\nsha=${mergeSha}\ntag=v${next}\npr=42\n`)
  }
  for (const relation of ['ahead','identical']) {
    const cwd = workspace(t)
    const result = runStep('Resolve package version and source', cwd, {...env, MOCK_RELATION: relation})
    assert.equal(result.status, 0, result.stderr)
    assert.match(result.stdout, /already included/)
  }
})

test('a direct push without a merged PR skips both package builds', t => {
  const cwd = workspace(t)
  writeFileSync(join(cwd, 'output'), '')
  const prepare = runStep('Resolve package version and source', cwd, {GITHUB_EVENT_NAME: 'push', GITHUB_SHA: 'b'.repeat(40)})
  assert.equal(prepare.status, 0, prepare.stderr)
  assert.match(prepare.stdout, /not the result of merging a PR/)
  assert.equal(readFileSync(join(cwd, 'output'), 'utf8'), '')
})

test('manual dispatch keeps the tag empty and a stable release requires a version tag', t => {
  const cwd = workspace(t)
  const prepare = 'Resolve package version and source'
  const manual = runStep(prepare, cwd, {GITHUB_EVENT_NAME: 'workflow_dispatch', GITHUB_SHA: mergeSha, MANUAL_VERSION: '0.1.8'})
  assert.equal(manual.status, 0, manual.stderr)
  assert.match(readFileSync(join(cwd, 'output'), 'utf8'), /\ntag=\npr=\n$/)
  const stable = runStep(prepare, cwd, {GITHUB_EVENT_NAME: 'release', GITHUB_SHA: mergeSha, RELEASE_TAG: 'v0.1.8'})
  assert.equal(stable.status, 0, stable.stderr)
  assert.match(readFileSync(join(cwd, 'output'), 'utf8'), /\ntag=v0\.1\.8\npr=\n$/)
  const invalid = runStep(prepare, cwd, {GITHUB_EVENT_NAME: 'release', GITHUB_SHA: mergeSha, RELEASE_TAG: 'nightly'})
  assert.notEqual(invalid.status, 0)
  assert.match(invalid.stderr, /Expected a release tag/)
})

test('restoring the Android preview signing key sanitizes BOM/CRLF/whitespace and validates the keystore', t => {
  const step = 'Restore Android preview signing key'
  const payload = Buffer.from('mock-android-debug-keystore-bytes')
  const b64 = payload.toString('base64')
  const noisy = `\uFEFF  ${b64.slice(0, 12)}\r\n\t${b64.slice(12)} \r\n`
  const expectedSha256 = 'd7f0c6d0441c9284155cc124136bc4c280e95d1aa89f71a8adde5408272d6e0b'

  const emptyHome = workspace(t)
  const emptyResult = runStep(step, emptyHome, {HOME: emptyHome, PREVIEW_KEY: ' \r\n\t ', RELEASE_TAG: ''})
  assert.equal(emptyResult.status, 0, emptyResult.stderr)
  assert.match(emptyResult.stdout, /No persistent preview key/)
  assert.equal(existsSync(join(emptyHome, '.android', 'debug.keystore')), false)

  const missingOnReleaseHome = workspace(t)
  const missingOnRelease = runStep(step, missingOnReleaseHome, {HOME: missingOnReleaseHome, PREVIEW_KEY: '', RELEASE_TAG: 'v0.1.11'})
  assert.notEqual(missingOnRelease.status, 0)
  assert.match(missingOnRelease.stderr, /Missing LIRA_ANDROID_DEBUG_KEYSTORE_BASE64 for release v0\.1\.11/)

  const okHome = workspace(t)
  const envFile = join(okHome, 'github_env')
  writeFileSync(envFile, '')
  const okResult = runStep(step, okHome, {HOME: okHome, GITHUB_ENV: envFile, PREVIEW_KEY: noisy, RELEASE_TAG: 'v0.1.11', MOCK_KEYTOOL: 'pass'})
  assert.equal(okResult.status, 0, okResult.stderr)
  assert.deepEqual(readFileSync(join(okHome, '.android', 'debug.keystore')), payload)
  assert.equal(existsSync(join(okHome, '.android', 'debug.keystore.tmp')), false)
  const exported = Object.fromEntries(readFileSync(envFile, 'utf8').trim().split('\n').map(line => line.split('=')))
  assert.equal(exported.LIRA_DEBUG_KEYSTORE_SHA256, expectedSha256)
  assert.match(exported.ANDROID_USER_HOME, /\.android$/)
  assert.match(exported.LIRA_DEBUG_KEYSTORE, /\.android\/debug\.keystore$/)

  const badB64Home = workspace(t)
  const badB64 = runStep(step, badB64Home, {HOME: badB64Home, PREVIEW_KEY: 'not!valid!base64==='})
  assert.notEqual(badB64.status, 0)
  assert.match(badB64.stderr, /is not valid base64/)
  assert.equal(existsSync(join(badB64Home, '.android', 'debug.keystore')), false)
  assert.equal(existsSync(join(badB64Home, '.android', 'debug.keystore.tmp')), false)

  const badKeystoreHome = workspace(t)
  const badKeystore = runStep(step, badKeystoreHome, {HOME: badKeystoreHome, PREVIEW_KEY: b64, MOCK_KEYTOOL: 'fail'})
  assert.notEqual(badKeystore.status, 0)
  assert.match(badKeystore.stderr, /is not a valid Android debug keystore/)
  assert.equal(existsSync(join(badKeystoreHome, '.android', 'debug.keystore')), false)
  assert.equal(existsSync(join(badKeystoreHome, '.android', 'debug.keystore.tmp')), false)
})

test('building the Android preview APK pins the restored keystore and verifies the resulting certificate SHA-256', t => {
  const cwd = workspace(t)
  const expectedSha256 = 'd7f0c6d0441c9284155cc124136bc4c280e95d1aa89f71a8adde5408272d6e0b'
  const wrongSha256 = 'f6dc660dab8f6c0cb55b81262496d0232c202d5c8910dd4b144885f089b226bd'
  const sdkDir = join(cwd, 'sdk')
  const buildToolsDir = join(sdkDir, 'build-tools', '35.0.0')
  mkdirSync(buildToolsDir, {recursive: true})
  mkdirSync(join(cwd, 'android', 'app', 'build', 'outputs', 'apk', 'debug'), {recursive: true})
  writeFileSync(join(cwd, 'android', 'app', 'build', 'outputs', 'apk', 'debug', 'app-debug.apk'), apkFixture)
  writeFileSync(join(cwd, 'android', 'gradlew'), '#!/usr/bin/env bash\nprintf "gradlew %s\\n" "$*" >&2\n', {mode: 0o755})
  writeFileSync(join(buildToolsDir, 'apksigner'), '#!/usr/bin/env bash\nprintf "%s\\n" "$MOCK_APKSIGNER_OUT"\n', {mode: 0o755})

  const step = workflow.split('      - name: Build Android ARM64 preview APK\n')[1]
  const script = /^        run: \|\n((?:^ {10}[^\n]*\n|^\n)+)/m.exec(step)?.[1]
  assert.ok(script)
  const prelude = 'cargo() { :; }\nnode() { :; }\nchmod() { :; }\n'
  const baseEnv = {
    ...process.env,
    ANDROID_HOME: sdkDir.replaceAll('\\', '/'),
    LIRA_RELEASE_VERSION: '0.1.11',
    LIRA_ANDROID_VERSION_CODE: '1011',
    LIRA_DEBUG_KEYSTORE: '/tmp/debug.keystore',
    LIRA_DEBUG_KEYSTORE_SHA256: expectedSha256,
  }

  for (const label of [
    `Signer #1 certificate SHA-256 digest: ${expectedSha256}\nSigner #1 public key SHA-256 digest: ${wrongSha256}`,
    `V2 Signer: certificate SHA-256 digest: ${expectedSha256}\nV2 Signer: public key SHA-256 digest: ${wrongSha256}`,
  ]) {
    const ok = spawnSync(bash, ['-s'], {
      cwd,
      env: {...baseEnv, MOCK_APKSIGNER_OUT: label},
      input: prelude + script.replace(/^ {10}/gm, ''),
      encoding: 'utf8',
    })
    assert.equal(ok.status, 0, ok.stderr)
    assert.match(ok.stderr, /gradlew .*-PliraDebugKeystore=\/tmp\/debug\.keystore.*-PliraAbis=arm64-v8a assembleDebug/)
    assert.match(ok.stdout, new RegExp(`Verified APK signing certificate SHA-256: ${expectedSha256}`))
  }

  const mismatch = spawnSync(bash, ['-s'], {
    cwd,
    env: {...baseEnv, MOCK_APKSIGNER_OUT: `Signer #1 certificate SHA-256 digest: ${wrongSha256}`},
    input: prelude + script.replace(/^ {10}/gm, ''),
    encoding: 'utf8',
  })
  assert.notEqual(mismatch.status, 0)
  assert.match(mismatch.stderr, /does not match restored debug keystore/)
})
