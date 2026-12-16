import assert from 'node:assert/strict'
import {execFileSync, spawnSync} from 'node:child_process'
import {createHash} from 'node:crypto'
import {mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync} from 'node:fs'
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
`
  const result = spawnSync(bash, ['-s'], {
    cwd,
    env: {...process.env, GH_REPO: 'example/lira-clean', GITHUB_OUTPUT: 'output', SOURCE_SHA: '', MOCK_CURRENT: '', MOCK_PR: '', MOCK_RELEASE: '', MOCK_RELATION: 'ahead', MOCK_VERSION: '', ...env},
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

test('a pull request, a push to main, a manual dispatch or a stable release starts package preparation', () => {
  assert.match(workflow, /\n  push:\n    branches: \[main\]/)
  assert.match(workflow, /workflow_dispatch:\n    inputs:\n      version:/)
  assert.match(workflow, /release:\n    types: \[published\]/)
  assert.match(workflow, /prepare:\n    if: >-\n      github\.event_name == 'pull_request' \|\|\n      github\.event_name == 'workflow_dispatch' \|\|\n      \(github\.event_name == 'release' && github\.event\.release\.prerelease == false && !startsWith\(github\.event\.release\.tag_name, 'pr-'\)\) \|\|\n      github\.event_name == 'push'/)
  assert.match(workflow, /run: node --test tests\/release-workflow\.test\.mjs/)
  assert.match(workflow, /windows:\n    if: needs\.prepare\.outputs\.version != ''\n    needs: prepare/)
  assert.match(workflow, /android:\n    if: needs\.prepare\.outputs\.version != ''\n    needs: prepare/)
  assert.equal([...workflow.matchAll(/ref: \$\{\{ needs\.prepare\.outputs\.sha \}\}/g)].length, 2)
  assert.match(workflow, /attach:\n    if: needs\.prepare\.outputs\.tag != ''\n    needs: \[prepare, windows, android\]/)
  assert.match(workflow, /-PliraAbis=arm64-v8a assembleDebug/)
  assert.match(workflow, /cargo ndk --platform 26 -t arm64-v8a/)
  assert.match(workflow, /concurrency:\n  group: .*'merged-pr'.*\n  queue: max/)
  assert.match(workflow, /secrets\.LIRA_ANDROID_DEBUG_KEYSTORE_BASE64/)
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

test('a pull request builds both packages from its head without publishing', t => {
  const cwd = workspace(t)
  const headSha = 'c'.repeat(40)
  const prepare = runStep('Resolve package version and source', cwd, {
    GITHUB_EVENT_NAME: 'pull_request',
    GITHUB_SHA: mergeSha,
    PR_HEAD_SHA: headSha,
    PR_NUMBER: '42',
  })
  assert.equal(prepare.status, 0, prepare.stderr)
  assert.equal(prepare.stderr, '')
  const metadata = Object.fromEntries(readFileSync(join(cwd, 'output'), 'utf8').trim().split('\n').map(line => line.split('=')))
  assert.deepEqual(metadata, {version: '0.0.1', code: '1', sha: headSha, tag: '', pr: '42'})
  // An empty tag keeps attach (publishing) skipped while version is set, so
  // the windows and android package builds run as PR checks.
  assert.match(workflow, /attach:\n    if: needs\.prepare\.outputs\.tag != ''/)
  const invalid = runStep('Resolve package version and source', cwd, {
    GITHUB_EVENT_NAME: 'pull_request',
    GITHUB_SHA: mergeSha,
    PR_HEAD_SHA: 'not-a-sha',
    PR_NUMBER: '42',
  })
  assert.notEqual(invalid.status, 0)
  assert.match(invalid.stderr, /Invalid PR head SHA/)
})
