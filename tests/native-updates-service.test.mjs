import test from 'node:test'
import assert from 'node:assert/strict'
import { createServer } from 'node:http'
import { createHash } from 'node:crypto'
import { once } from 'node:events'
import { apk } from '../scripts/local-release.mjs'
import { createNativeUpdates, releaseUpdate, INSTALLER, APK } from '../services/native-updates.mjs'

const binary = Buffer.from('MZ-installer-fixture')
const apkBinary = Buffer.from('PK\x03\x04-apk-fixture')
const release = () => ({ tag_name: 'v0.1.1', draft: false, prerelease: false, assets: [
  { id: 42, state: 'uploaded', name: INSTALLER,
    size: binary.length, digest: `sha256:${createHash('sha256').update(binary).digest('hex')}` },
  { id: 43, state: 'uploaded', name: apk },
  { id: 44, state: 'uploaded', name: 'SHA256SUMS.txt' },
] })
const releaseWithApk = () => {
  const item = release()
  item.assets[1] = { id: 43, state: 'uploaded', name: APK,
    size: apkBinary.length, digest: `sha256:${createHash('sha256').update(apkBinary).digest('hex')}` }
  return item
}

test('only complete stable releases with the native Windows installer are offered', () => {
  assert.equal(APK, apk)
  assert.equal(releaseUpdate(release(), 'https://updates.test').version, '0.1.1')
  assert.equal(releaseUpdate(release(), 'https://updates.test').android, undefined)
  const withApk = releaseWithApk()
  const offered = releaseUpdate(withApk, 'https://updates.test')
  assert.deepEqual(offered.android, {
    url: 'https://updates.test/assets/43',
    size: apkBinary.length,
    sha256: createHash('sha256').update(apkBinary).digest('hex'),
  })
  for (const change of [{ draft: true }, { prerelease: true }, { tag_name: 'v0.1.1-beta' }, { tag_name: '0.1.1' }, { assets: [] }]) {
    assert.equal(releaseUpdate({ ...release(), ...change }, 'https://updates.test'), null)
  }
  const malformed = release(); malformed.assets[0].digest = null
  assert.equal(releaseUpdate(malformed, 'https://updates.test'), null)
  const malformedApk = releaseWithApk(); malformedApk.assets[1].digest = null
  assert.equal(releaseUpdate(malformedApk, 'https://updates.test').android, undefined)
})

async function startUpdateProxy(t, getRelease, now = Date.now, featured = () => [getRelease()].flat()[0]) {
  let rawHeaders
  const service = createNativeUpdates({
    env: { GITHUB_RELEASES_TOKEN: 'private-token' },
    baseUrl: 'https://updates.test',
    now,
    fetch: async (url, options) => {
      if (url.endsWith('/releases/latest')) return Response.json(featured())
      if (url.includes('/releases?')) {
        const page = Number(new URL(url).searchParams.get('page'))
        return Response.json([getRelease()].flat().slice((page - 1) * 10, page * 10))
      }
      if (url.includes('/releases/assets/42')) return new Response(null, { status: 302, headers: { location: 'https://release-assets.githubusercontent.com/file.exe?signature=abc' } })
      if (url.includes('/releases/assets/43')) return new Response(null, { status: 302, headers: { location: 'https://release-assets.githubusercontent.com/file.apk?signature=abc' } })
      rawHeaders = options.headers
      return new Response(url.includes('file.apk') ? apkBinary : binary)
    },
  })
  const server = createServer((req, res) => {
    if (req.url === '/latest') return service.latest(req, res)
    req.params = { assetId: req.url.slice(1) }; return service.asset(req, res)
  }).listen(0, '127.0.0.1')
  await once(server, 'listening'); t.after(() => server.close())
  return { origin: `http://127.0.0.1:${server.address().port}`, lastRawHeaders: () => rawHeaders }
}

test('private release metadata and installer are proxied without disclosing the bot token', async t => {
  const withoutApk = await startUpdateProxy(t, release)
  const metadata = await (await fetch(withoutApk.origin + '/latest')).json()
  assert.equal(JSON.stringify(metadata).includes('private-token'), false)
  assert.deepEqual(Buffer.from(await (await fetch(withoutApk.origin + '/42')).arrayBuffer()), binary)
  assert.equal(withoutApk.lastRawHeaders(), undefined)
  assert.equal((await fetch(withoutApk.origin + '/43')).status, 404)

  const withApk = await startUpdateProxy(t, releaseWithApk, () => Date.now() + 120000)
  const apkMeta = await (await fetch(withApk.origin + '/latest')).json()
  assert.equal(apkMeta.android.url, 'https://updates.test/assets/43')
  const apkResponse = await fetch(withApk.origin + '/43')
  assert.equal(apkResponse.status, 200)
  assert.equal(apkResponse.headers.get('content-disposition'), `attachment; filename="${APK}"`)
  assert.deepEqual(Buffer.from(await apkResponse.arrayBuffer()), apkBinary)
  assert.equal(withApk.lastRawHeaders(), undefined)
})

test('the proxy honors Latest even when an older build was published later', async t => {
  const proxy = await startUpdateProxy(t, release, Date.now, () => ({ ...release(), tag_name: 'v0.1.2' }))
  const update = await (await fetch(proxy.origin + '/latest')).json()
  assert.equal(update.version, '0.1.2')
})

test('the updater offers the versioned release when a PR build is featured on GitHub', async t => {
  const versioned = releaseWithApk()
  const featured = { ...versioned, tag_name: 'pr-12-2a02fe186163' }
  const proxy = await startUpdateProxy(t, () => [...Array(10).fill(featured), versioned])
  const response = await fetch(proxy.origin + '/latest')
  assert.equal(response.status, 200)
  const update = await response.json()
  assert.equal(update.version, '0.1.1')
  assert.match(update.release_url, /\/releases\/tag\/v0\.1\.1$/)
})
