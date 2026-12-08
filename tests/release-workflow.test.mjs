import assert from 'node:assert/strict'
import {readFileSync} from 'node:fs'
import test from 'node:test'

const workflow = readFileSync(new URL('../.github/workflows/release-packages.yml', import.meta.url), 'utf8')

test('stable published releases build and attach the Windows installer and Android APK', () => {
  assert.match(workflow, /pull_request:/)
  assert.match(workflow, /workflow_dispatch:[\s\S]*inputs:[\s\S]*version:/)
  assert.match(workflow, /release:\s*\r?\n\s+types:\s*\[published\]/)
  assert.match(workflow, /run: node --test tests\/release-workflow\.test\.mjs/)
  assert.equal([...workflow.matchAll(/if:\s*github\.event_name == 'workflow_dispatch' \|\| \(github\.event_name == 'release' && github\.event\.release\.prerelease == false\)/g)].length, 2)
  assert.match(workflow, /if:\s*github\.event_name == 'release' && github\.event\.release\.prerelease == false/)
  assert.match(workflow, /Lira-Clean-Nativo-Windows-x64-Setup\.exe/)
  assert.match(workflow, /Lira-Clean-Android-ARM64-preview\.apk/)
  assert.match(workflow, /SHA256SUMS\.txt/)
  assert.match(workflow, /gh release upload[\s\S]*--clobber/)
})

test('release workflow rejects non-version tags and packages Android as ARM64 preview', () => {
  assert.match(workflow, /\^v\(0\|\[1-9\]\\d\*\)\\\.\(0\|\[1-9\]\\d\*\)\\\.\(0\|\[1-9\]\\d\*\)\$/)
  assert.match(workflow, /-PliraAbis=arm64-v8a assembleDebug/)
  assert.match(workflow, /cargo ndk --platform 26 -t arm64-v8a/)
})
