import assert from 'node:assert/strict'
import {execFileSync} from 'node:child_process'
import {createHash} from 'node:crypto'
import {mkdirSync,mkdtempSync,readFileSync} from 'node:fs'
import {dirname,join,resolve} from 'node:path'
import {fileURLToPath} from 'node:url'

const repo=process.env.GH_REPO
const tag=process.env.LIRA_ANDROID_RELEASE_TAG
const sha=process.env.LIRA_ANDROID_RELEASE_SHA
if(!repo || !tag || !/^[a-f0-9]{40}$/.test(sha || ''))throw new Error('Defina GH_REPO, LIRA_ANDROID_RELEASE_TAG e LIRA_ANDROID_RELEASE_SHA com a release a verificar.')
const gh=(...args)=>execFileSync('gh',args,{encoding:'utf8',windowsHide:true,timeout:120000,maxBuffer:1024*1024})
const release=JSON.parse(gh('release','view',tag,'--repo',repo,'--json','isDraft,isPrerelease,assets,url'))
assert.equal(release.isDraft,false,'A prévia precisa estar publicada.')
assert.equal(release.isPrerelease,true,'O APK de testes precisa estar identificado como prévia.')
assert.equal(gh('api',`repos/${repo}/commits/${tag}`,'--jq','.sha').trim(),sha,'A tag precisa apontar para o código testado.')
const apk='Lira-Clean-Android-ARM64-preview.apk'
assert.deepEqual(release.assets.map(asset=>asset.name).sort(),[apk,'SHA256SUMS.txt'].sort(),'A release precisa conter o APK e seu checksum.')
const root=resolve(dirname(fileURLToPath(import.meta.url)),'..','target')
mkdirSync(root,{recursive:true})
const download=mkdtempSync(join(root,'android-release-verify-'))
gh('release','download',tag,'--repo',repo,'--dir',download,'--pattern',apk,'--pattern','SHA256SUMS.txt')
const checksum=readFileSync(join(download,'SHA256SUMS.txt'),'utf8').trim()
assert.match(checksum,/^[a-f0-9]{64}  Lira-Clean-Android-ARM64-preview\.apk$/)
const bytes=readFileSync(join(download,apk))
assert.equal(bytes.subarray(0,4).toString('hex'),'504b0304','O arquivo baixado precisa ser um APK/ZIP.')
assert.equal(createHash('sha256').update(bytes).digest('hex'),checksum.slice(0,64),'O APK publicado precisa corresponder ao checksum.')
console.log(`Release Android verificada: ${release.url}`)
