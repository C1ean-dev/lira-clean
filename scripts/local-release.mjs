import {createHash} from 'node:crypto'
import {readFileSync, writeFileSync} from 'node:fs'
import {join, resolve} from 'node:path'
import {fileURLToPath} from 'node:url'
import {nextVersion} from './release-policy.mjs'

export const installer = 'Lira-Clean-Nativo-Windows-x64-Setup.exe'
export const apk = 'Lira-Clean-Android-ARM64-preview.apk'

export function versionPlan(releases, baseline, requested) {
  // Reserve draft versions too, so a failed upload is never overwritten.
  const reserved = releases.map(release => /^android-v\d+\.\d+\.\d+$/.test(release.tag_name || '')
    ? {...release, tag_name: release.tag_name.slice('android-'.length), draft: false, prerelease: false}
    : {...release, draft: false})
  const version = requested || nextVersion(reserved, baseline)
  const match = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.exec(version)
  if (!match) throw new Error('Use uma versão X.Y.Z, sem sufixos.')
  const [major, minor, patch] = match.slice(1).map(Number)
  const minimum = nextVersion(reserved, baseline).split('.').map(Number)
  const comparison = [major, minor, patch].map((value, index) => value - minimum[index]).find(value => value !== 0) || 0
  if (comparison < 0) throw new Error('Escolha uma versão posterior às versões reservadas.')
  const code = major * 1000000 + minor * 1000 + patch
  if (minor > 999 || patch > 999 || code < 1 || code > 2100000000 || !Number.isSafeInteger(code)) throw new Error('Versão fora do intervalo Android.')
  const windowsTag = `v${version}`, androidTag = `android-v${version}`
  if (releases.some(release => [windowsTag, androidTag].includes(release.tag_name))) throw new Error('Esta versão já tem uma release ou rascunho. Escolha a próxima versão.')
  return {version, code, windowsTag, androidTag}
}

export function verifyArtifact(directory, filename, write = false) {
  if (![installer, apk].includes(filename)) throw new Error('Nome de artefato inesperado.')
  const bytes = readFileSync(join(directory, filename))
  const magic = filename === apk ? '504b0304' : '4d5a'
  if (bytes.length < 4 || bytes.subarray(0, magic.length / 2).toString('hex') !== magic) throw new Error('Artefato ausente, vazio ou de formato inválido.')
  const checksum = `${createHash('sha256').update(bytes).digest('hex')}  ${filename}\n`
  const path = join(directory, 'SHA256SUMS.txt')
  if (write) writeFileSync(path, checksum)
  else if (readFileSync(path, 'utf8') !== checksum) throw new Error(`Checksum inválido: ${filename}`)
  return checksum.trim()
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const [action, path, name, requested] = process.argv.slice(2)
  if (action === 'plan') console.log(JSON.stringify(versionPlan(JSON.parse(readFileSync(path, 'utf8').replace(/^\uFEFF/, '')).flat(), name, requested)))
  else if (action === 'checksum' || action === 'verify') console.log(verifyArtifact(path, name, action === 'checksum'))
  else throw new Error('Comando de publicação local inválido.')
}
