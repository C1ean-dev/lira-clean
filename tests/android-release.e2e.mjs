import assert from 'node:assert/strict'
import {execFileSync} from 'node:child_process'
import {mkdirSync,mkdtempSync} from 'node:fs'
import {dirname,join,resolve} from 'node:path'
import {fileURLToPath} from 'node:url'
import {apk,installer,verifyArtifacts} from '../scripts/local-release.mjs'

const repo=process.env.GH_REPO
const tag=process.env.LIRA_ANDROID_RELEASE_TAG
const sha=process.env.LIRA_ANDROID_RELEASE_SHA
if(!repo || !tag || !/^[a-f0-9]{40}$/.test(sha || ''))throw new Error('Defina GH_REPO, LIRA_ANDROID_RELEASE_TAG e LIRA_ANDROID_RELEASE_SHA com a release a verificar.')
const gh=(...args)=>execFileSync('gh',args,{encoding:'utf8',windowsHide:true,timeout:120000,maxBuffer:1024*1024})
const release=JSON.parse(gh('release','view',tag,'--repo',repo,'--json','isDraft,isPrerelease,assets,url'))
assert.equal(release.isDraft,false,'A release precisa estar publicada.')
assert.equal(release.isPrerelease,false,'O instalador precisa estar em uma release estável.')
assert.equal(gh('api',`repos/${repo}/commits/${tag}`,'--jq','.sha').trim(),sha,'A tag precisa apontar para o código testado.')
const files=[installer,apk,'SHA256SUMS.txt']
assert.deepEqual(release.assets.map(asset=>asset.name).sort(),[...files].sort(),'A release precisa conter os dois pacotes e os checksums.')
const root=resolve(dirname(fileURLToPath(import.meta.url)),'..','target')
mkdirSync(root,{recursive:true})
const download=mkdtempSync(join(root,'android-release-verify-'))
gh('release','download',tag,'--repo',repo,'--dir',download,...files.flatMap(file=>['--pattern',file]))
verifyArtifacts(download)
console.log(`Release Windows e Android verificada: ${release.url}`)
