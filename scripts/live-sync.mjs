// Local, file-only measurement. Never opens audio, camera or screen devices.
import {spawnSync} from 'node:child_process'
import {statSync, writeFileSync} from 'node:fs'
import {basename, resolve} from 'node:path'
import {fileURLToPath} from 'node:url'

const rate = 48000
const maximumSeconds = 120
const gaps = [3.1, 3.7, 3.4, 4.1]

function run(program, args, binary = false) {
  const result = spawnSync(program, args, {
    windowsHide: true, encoding: binary ? undefined : 'utf8',
    timeout: 120000, maxBuffer: 64 * 1024 * 1024,
  })
  if (result.error) throw new Error(`${program}: ${result.error.message}`)
  if (result.status !== 0) throw new Error(`${program}: ${String(result.stderr).slice(-2500)}`)
  return result.stdout
}

export function markers(seconds) {
  const result = []
  for (let time = 1, index = 0; time + 0.32 < seconds; index++) {
    result.push(Number(time.toFixed(3)))
    time += gaps[index % gaps.length]
  }
  return result
}

export function reference(output, seconds = 30) {
  if (!Number.isFinite(seconds) || seconds < 10 || seconds > maximumSeconds)
    throw new Error('Duração da referência: entre 10 e 120 segundos.')
  const flashes = markers(seconds)
  const gate = flashes.map(time => `between(t,${time},${(time + 0.32).toFixed(3)})`).join('+')
  // Integer frame indices avoid rounding a boundary such as 4.1 seconds
  // to the next frame while the audio pulse already started on its sample.
  const videoGate = flashes.map(time => `between(n,${Math.round(time * 60)},${Math.round((time + 0.32) * 60) - 1})`).join('+')
  run('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-nostdin', '-n',
    '-f', 'lavfi', '-i', `color=c=black:s=640x360:r=60:d=${seconds}`,
    '-f', 'lavfi', '-i', `aevalsrc='0.18*sin(2*PI*880*t)*(${gate})':s=${rate}:d=${seconds}`,
    '-vf', `drawbox=x=0:y=0:w=iw:h=ih:color=white:t=fill:enable='${videoGate}'`,
    '-c:v', 'libx264', '-preset', 'ultrafast', '-crf', '12', '-pix_fmt', 'yuv420p',
    '-c:a', 'aac', '-b:a', '192k', '-movflags', '+faststart', resolve(output)])
  return {file: basename(output), seconds, markers: flashes.length, playsAudio: false}
}

function region(text, width, height) {
  if (text === 'full') return {x: 0, y: 0, width, height}
  if (!/^\d+:\d+:\d+:\d+$/.test(text)) throw new Error('Região: x:y:largura:altura em pixels da gravação.')
  const [x, y, w, h] = text.split(':').map(Number)
  if (w < 2 || h < 2 || x + w > width || y + h > height)
    throw new Error('Região fora da imagem ou pequena demais.')
  return {x, y, width: w, height: h}
}

function overlap(a, b) {
  return a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
}

// Hysteresis and a minimum duration reject individual bright/noisy samples.
// A clip starting in the middle of a pulse cannot establish its onset.
export function transitions(samples, times, high, low, minimumMs) {
  const result = []
  let armed = false, first = null, emitted = false
  for (let index = 0; index < samples.length; index++) {
    if (samples[index] <= low) {
      armed = true; first = null; emitted = false
    } else if (armed && samples[index] >= high) {
      first ??= index
      if (!emitted && times[index] - times[first] >= minimumMs) {
        result.push({timeMs: times[first], uncertaintyMs: first ? times[first] - times[first - 1] : 0})
        emitted = true
      }
    }
  }
  return result
}

export function flashes(luma, timestamps, threshold = 180) {
  return transitions(luma, timestamps, threshold, threshold - 40, 40)
}

export function pulses(pcm, threshold = 0.025) {
  const levels = [], times = []
  // One millisecond RMS, without writing a resampled recording to disk.
  for (let offset = 0; offset + 48 * 4 <= pcm.length; offset += 48 * 4) {
    let energy = 0
    for (let index = 0; index < 48; index++) {
      const sample = pcm.readFloatLE(offset + index * 4)
      if (!Number.isFinite(sample)) throw new Error('Amostra de áudio inválida.')
      energy += sample * sample
    }
    levels.push(Math.sqrt(energy / 48))
    times.push(offset / (4 * rate) * 1000)
  }
  return transitions(levels, times, threshold, threshold / 2, 20)
}

// Reject ambiguous matches instead of silently assigning a different pulse
// after a loss or a long delay. The reference's shortest interval is 3.1 s.
export function pair(first, second, windowMs, causal = false) {
  const pairs = [], used = new Set()
  for (const event of first) {
    const candidates = second.map((other, index) => ({other, index}))
      .filter(({other}) => {
        const offset = other.timeMs - event.timeMs
        return offset >= (causal ? -event.uncertaintyMs : -windowMs) && offset <= windowMs
      })
    if (candidates.length !== 1) continue
    const {other, index} = candidates[0]
    const competing = first.filter(candidate => {
      const offset = other.timeMs - candidate.timeMs
      return offset >= (causal ? -candidate.uncertaintyMs : -windowMs) && offset <= windowMs
    })
    if (competing.length !== 1 || used.has(index)) continue
    used.add(index)
    pairs.push({firstMs: event.timeMs, secondMs: other.timeMs,
      offsetMs: other.timeMs - event.timeMs,
      uncertaintyMs: event.uncertaintyMs + other.uncertaintyMs})
  }
  return pairs
}

function percentile(values, fraction) {
  if (!values.length) return null
  const sorted = [...values].sort((a, b) => a - b)
  const index = (sorted.length - 1) * fraction
  const low = Math.floor(index), high = Math.ceil(index)
  return sorted[low] + (sorted[high] - sorted[low]) * (index - low)
}

export function statistics(pairs) {
  const offsets = pairs.map(pair => pair.offsetMs)
  return {count: pairs.length, medianMs: percentile(offsets, 0.5),
    p05Ms: percentile(offsets, 0.05), p95Ms: percentile(offsets, 0.95),
    p95AbsoluteMs: percentile(offsets.map(Math.abs), 0.95),
    maxAbsoluteMs: offsets.length ? Math.max(...offsets.map(Math.abs)) : null,
    maxSamplingUncertaintyMs: pairs.length ? Math.max(...pairs.map(pair => pair.uncertaintyMs)) : null}
}

export function assessment(video, audio, pairs, limitMs) {
  const stats = statistics(pairs)
  const coverage = pairs.length / Math.max(video.length, audio.length, 1)
  let status = 'insufficient-evidence'
  if (pairs.length >= 3 && coverage >= 0.8) {
    // Every observed pair must fit: a good percentile cannot hide an outlier.
    // A result whose uncertainty crosses the limit is inconclusive.
    const upper = Math.max(...pairs.map(pair => Math.abs(pair.offsetMs) + pair.uncertaintyMs))
    const lower = Math.max(...pairs.map(pair => Math.abs(pair.offsetMs) - pair.uncertaintyMs))
    status = upper <= limitMs ? 'within-limit' : lower > limitMs ? 'outside-limit' : 'inconclusive'
  }
  return {status, limitMs, coverage, videoMarkers: video.length, audioMarkers: audio.length,
    unmatchedVideo: video.length - pairs.length, unmatchedAudio: audio.length - pairs.length,
    observedOutsideLimit: pairs.filter(pair => Math.abs(pair.offsetMs) > limitMs).length,
    ...stats}
}

export function analyze(input, options = {}) {
  input = resolve(input)
  if (!statSync(input).isFile()) throw new Error('Informe um arquivo de gravação local.')
  const {receiver = 'full', source, limitMs = 80, windowMs = 1000,
    whiteThreshold = 180, audioThreshold = 0.025, routeEvents = [], evidence = 'unverified'} = options
  if (!Number.isFinite(limitMs) || limitMs <= 0 || limitMs > 1000
    || !Number.isFinite(windowMs) || windowMs < limitMs || windowMs > 1400
    || !Number.isFinite(whiteThreshold) || whiteThreshold < 50 || whiteThreshold > 250
    || !Number.isFinite(audioThreshold) || audioThreshold <= 0 || audioThreshold >= 1
    || !Array.isArray(routeEvents) || routeEvents.some(t => !Number.isFinite(t) || t < 0 || t > maximumSeconds)
    || !['unverified', 'synthetic', 'external-camera'].includes(evidence))
    throw new Error('Parâmetros de medição inválidos.')
  const metadata = JSON.parse(run('ffprobe', ['-v', 'error', '-show_streams', '-show_format', '-of', 'json', input]))
  const video = metadata.streams.find(stream => stream.codec_type === 'video')
  if (!video || !metadata.streams.some(stream => stream.codec_type === 'audio'))
    throw new Error('A gravação precisa conter vídeo e áudio.')
  const seconds = Number(metadata.format.duration)
  const start = Number(metadata.format.start_time ?? 0)
  if (!Number.isFinite(seconds) || seconds < 1 || seconds > maximumSeconds || !Number.isFinite(start))
    throw new Error('A gravação deve ter entre 1 e 120 segundos e timestamps válidos.')
  if (routeEvents.some(time => time > seconds)) throw new Error('Troca de rota fora da duração da gravação.')
  const rotation = ((Number(video.side_data_list?.find(data => data.rotation !== undefined)?.rotation
    ?? video.tags?.rotate ?? 0) % 360) + 360) % 360
  if (![0, 90, 180, 270].includes(rotation)) throw new Error('Rotação de vídeo não suportada.')
  const width = rotation % 180 ? video.height : video.width
  const height = rotation % 180 ? video.width : video.height
  const receiverRegion = region(receiver, width, height)
  const sourceRegion = source ? region(source, width, height) : null
  if (sourceRegion && overlap(sourceRegion, receiverRegion)) throw new Error('As regiões da origem e do receptor não podem se sobrepor.')
  const frames = JSON.parse(run('ffprobe', ['-v', 'error', '-select_streams', 'v:0',
    '-show_frames', '-show_entries', 'frame=best_effort_timestamp_time', '-of', 'json', input])).frames
  const timestamps = frames.map(frame => (Number(frame.best_effort_timestamp_time) - start) * 1000)
  if (!timestamps.length || timestamps.some((time, i) => !Number.isFinite(time) || (i && time <= timestamps[i - 1])))
    throw new Error('Timestamps de vídeo ausentes ou fora de ordem.')
  const decode = box => {
    const filter = `crop=${box.width}:${box.height}:${box.x}:${box.y}:exact=1,scale=1:1:flags=area,format=gray`
    const luma = run('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-nostdin', '-i', input,
      '-map', '0:v:0', '-an', '-vf', filter, '-fps_mode', 'passthrough', '-f', 'rawvideo', 'pipe:1'], true)
    if (luma.length !== timestamps.length) throw new Error('A contagem de quadros decodificados difere dos timestamps.')
    return flashes(luma, timestamps, whiteThreshold)
  }
  const picture = decode(receiverRegion)
  // Retain a late audio track and internal gaps: do not independently reset
  // the first audio/video PTS to zero. Both use the container's common origin.
  const pcm = run('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-nostdin', '-copyts', '-start_at_zero',
    '-i', input, '-map', '0:a:0', '-vn', '-af', `aresample=${rate}:async=1:first_pts=0`,
    '-ac', '1', '-ar', String(rate), '-t', String(maximumSeconds), '-f', 'f32le', 'pipe:1'], true)
  const sound = pulses(pcm, audioThreshold)
  const matched = pair(picture, sound, windowMs)
  const result = {version: 1, input: basename(input), evidence,
    video: {width, height, rotation, frameCount: timestamps.length, durationSeconds: seconds},
    scope: 'recorded-output', sign: 'positive means audio after displayed video',
    audioVideo: assessment(picture, sound, matched, limitMs), pairs: matched,
    regions: {receiver: receiverRegion, source: sourceRegion},
    limitations: ['Recorder A/V offset and acoustic travel are not calibrated.',
      'Sampling uncertainty excludes camera exposure and device buffering.',
      'Without a source region, simultaneous loss of both markers is not detectable.',
      'Pairs outside the configured search window cannot be reliably identified.',
      'An external-camera label is declared by the operator, not verified by this tool.']}
  if (sourceRegion) {
    const original = decode(sourceRegion)
    const latency = pair(original, picture, windowMs, true)
    result.videoTransit = {sourceMarkers: original.length, receiverMarkers: picture.length,
      unmatchedSource: original.length - latency.length, unmatchedReceiver: picture.length - latency.length,
      coverage: latency.length / Math.max(original.length, picture.length, 1),
      ...statistics(latency), pairs: latency}
  }
  result.routeEvents = [...new Set(routeEvents)].sort((a, b) => a - b).map(seconds => {
    const atMs = seconds * 1000
    const fresh = result.videoTransit && new Set(result.videoTransit.pairs
      .filter(pair => pair.firstMs >= atMs).map(pair => pair.secondMs))
    const after = matched.filter(pair => pair.firstMs >= atMs && (!fresh || fresh.has(pair.firstMs)))
    return {atMs, firstObservedPairedMarkerMs: after[0]?.firstMs ?? null,
      observationDelayMs: after.length ? after[0].firstMs - atMs : null,
      after: statistics(after), note: 'Marker availability after the event; not exact network recovery time.'}
  })
  result.status = result.audioVideo.status
  if (result.videoTransit && (result.videoTransit.count < 3 || result.videoTransit.coverage < 0.8))
    result.status = 'insufficient-evidence'
  if (result.routeEvents.some(event => event.after.count === 0)) result.status = 'insufficient-evidence'
  return result
}

function argumentsFor(args) {
  const named = {}, positional = []
  const allowed = new Set(['duration', 'receiver', 'source', 'output', 'limit-ms', 'window-ms',
    'white-threshold', 'audio-threshold', 'route-events', 'evidence'])
  for (let index = 0; index < args.length; index++) {
    const arg = args[index]
    if (!arg.startsWith('--')) positional.push(arg)
    else {
      const key = arg.slice(2)
      if (!allowed.has(key) || named[key] !== undefined || args[index + 1] === undefined || args[index + 1].startsWith('--'))
        throw new Error(`Opção inválida ou sem valor: ${arg}`)
      named[key] = args[++index]
    }
  }
  if (positional.length !== 2 || !['reference', 'analyze'].includes(positional[0]))
    throw new Error('Uso: node scripts/live-sync.mjs reference ARQUIVO.mp4 [--duration 30] | analyze GRAVACAO --output RELATORIO.json [--receiver x:y:w:h] [--source x:y:w:h]')
  const incompatible = Object.keys(named).find(key => positional[0] === 'reference' ? key !== 'duration' : key === 'duration')
  if (incompatible) throw new Error(`Opção incompatível com ${positional[0]}: --${incompatible}`)
  if (named['route-events'] !== undefined && !/^\d+(?:\.\d+)?(?:,\d+(?:\.\d+)?)*$/.test(named['route-events']))
    throw new Error('Informe instantes de troca de rota em segundos, separados por vírgulas.')
  return {command: positional[0], file: positional[1], named}
}

export function main(args) {
  const {command, file, named} = argumentsFor(args)
  if (command === 'reference') {
    console.log(JSON.stringify(reference(file, Number(named.duration ?? 30)), null, 2))
    return 0
  }
  if (!named.output) throw new Error('Informe --output para salvar o relatório local.')
  const options = {receiver: named.receiver, source: named.source, evidence: named.evidence,
    limitMs: Number(named['limit-ms'] ?? 80), windowMs: Number(named['window-ms'] ?? 1000),
    whiteThreshold: Number(named['white-threshold'] ?? 180), audioThreshold: Number(named['audio-threshold'] ?? 0.025),
    routeEvents: named['route-events'] === undefined ? [] : named['route-events'].split(',').map(Number)}
  const result = analyze(file, options)
  writeFileSync(named.output, JSON.stringify(result, null, 2) + '\n', {flag: 'wx'})
  console.log(JSON.stringify({status: result.status, audioVideo: result.audioVideo}, null, 2))
  return result.status === 'within-limit' ? 0 : 2
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try { process.exitCode = main(process.argv.slice(2)) }
  catch (error) { console.error(error.message); process.exitCode = 1 }
}
