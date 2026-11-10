import test from 'node:test'
import assert from 'node:assert/strict'
import {spawnSync} from 'node:child_process'
import {mkdirSync, mkdtempSync, readFileSync, writeFileSync} from 'node:fs'
import {dirname, join, resolve} from 'node:path'
import {fileURLToPath} from 'node:url'
import {assessment, flashes, pair, statistics} from '../scripts/live-sync.mjs'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const script = join(root, 'scripts/live-sync.mjs')
const event = (timeMs, uncertaintyMs = 1) => ({timeMs, uncertaintyMs})

test('partial flashes and isolated bright frames cannot become valid markers', () => {
  const samples = [255, 255, 0, 255, 0, 255, 255, 255, 0]
  assert.deepEqual(flashes(samples, samples.map((_, i) => i * 30)), [event(150, 30)])
})

test('ambiguous pulses, missing markers and uncertainty never produce a false pass', () => {
  const video = [event(1000), event(4100), event(7800)]
  assert.equal(pair(video, [event(1050), event(1090)], 1000).length, 0)
  assert.equal(assessment(video, [], [], 80).status, 'insufficient-evidence')
  const sound = video.map(({timeMs}) => event(timeMs + 80))
  assert.equal(assessment(video, sound, pair(video, sound, 1000), 80).status, 'inconclusive')
  assert.equal(assessment(video, sound, pair(video, sound, 1000), 100).status, 'within-limit')
  assert.equal(assessment(video, sound, pair(video, sound, 1000), 50).status, 'outside-limit')
  assert.equal(statistics(pair(sound, video, 1000)).medianMs, -80)
  const many = Array.from({length: 100}, (_, index) => event(index * 4000))
  const outlier = many.map(({timeMs}, index) => event(timeMs + (index === 99 ? 200 : 0)))
  assert.equal(assessment(many, outlier, pair(many, outlier, 1000), 80).status, 'outside-limit')
})

const ffmpeg = spawnSync('ffmpeg', ['-version'], {windowsHide: true}).status === 0

test('[--muted] CLI measures encoded recordings with known offsets, VFR, losses and distinct screen regions',
  {skip: !ffmpeg, timeout: 120000}, async t => {
    mkdirSync(join(root, 'target'), {recursive: true})
    const directory = mkdtempSync(join(root, 'target/live-sync-e2e-'))
    const clip = join(directory, 'reference.mp4')
    const cli = args => spawnSync(process.execPath, [script, ...args], {
      windowsHide: true, encoding: 'utf8', timeout: 30000,
    })
    const encode = (name, args) => {
      const file = join(directory, name + '.mkv')
      const result = spawnSync('ffmpeg', ['-v', 'error', '-nostdin', '-n', ...args,
        '-c:v', 'ffv1', '-c:a', 'pcm_s16le', file], {windowsHide: true, encoding: 'utf8', timeout: 30000})
      assert.equal(result.status, 0, result.stderr)
      return file
    }
    const measure = (file, name, args = [], expectedExit = 0) => {
      const output = join(directory, name + '.json')
      const result = cli(['analyze', file, '--output', output, '--evidence', 'synthetic', ...args])
      assert.equal(result.status, expectedExit, result.stderr + result.stdout)
      const report = JSON.parse(readFileSync(output, 'utf8'))
      assert.equal(report.evidence, 'synthetic')
      return report
    }
    const generated = cli(['reference', clip, '--duration', '10'])
    assert.equal(generated.status, 0, generated.stderr)
    assert.equal(JSON.parse(generated.stdout).playsAudio, false)

    await t.test('the generated reference contains three aligned flashes and pulses', () => {
      const report = measure(clip, 'reference')
      assert.equal(report.audioVideo.count, 3)
      assert.ok(Math.abs(report.audioVideo.medianMs) <= 10, JSON.stringify(report.audioVideo))
      assert.ok(report.audioVideo.maxAbsoluteMs <= 5, JSON.stringify(report.audioVideo))
    })
    await t.test('late audio exceeds the selected limit, saves evidence and exits with code 2', () => {
      const delayed = encode('late-audio', ['-i', clip, '-af', 'adelay=240:all=1'])
      const report = measure(delayed, 'late-audio', [], 2)
      assert.equal(report.audioVideo.status, 'outside-limit')
      assert.ok(Math.abs(report.audioVideo.medianMs - 240) < 20)
    })
    await t.test('a late video stream preserves its initial timestamp and reports early audio', () => {
      const delayed = encode('late-video', ['-itsoffset', '0.12', '-i', clip, '-i', clip,
        '-map', '0:v:0', '-map', '1:a:0'])
      const report = measure(delayed, 'late-video', [], 2)
      assert.equal(report.audioVideo.status, 'outside-limit')
      assert.ok(Math.abs(report.audioVideo.medianMs + 120) < 20, JSON.stringify(report.audioVideo))
    })
    await t.test('a late first audio timestamp is retained instead of independently resetting the track', () => {
      const delayed = encode('audio-pts', ['-i', clip, '-itsoffset', '0.24', '-i', clip,
        '-map', '0:v:0', '-map', '1:a:0'])
      const report = measure(delayed, 'audio-pts', [], 2)
      assert.ok(Math.abs(report.audioVideo.medianMs - 240) < 20, JSON.stringify(report.audioVideo))
    })
    await t.test('nonzero container origins and an internal audio gap preserve the common timeline', () => {
      const shifted = encode('origin-and-gap', ['-i', clip, '-af', "aselect='not(between(t,2,3))'", '-output_ts_offset', '5'])
      const report = measure(shifted, 'origin-and-gap')
      assert.equal(report.audioVideo.count, 3)
      assert.ok(Math.abs(report.audioVideo.medianMs) < 20, JSON.stringify(report.audioVideo))
    })
    await t.test('phone rotation metadata uses the displayed dimensions for screen regions', () => {
      const rotated = join(directory, 'rotated.mp4')
      const result = spawnSync('ffmpeg', ['-v', 'error', '-nostdin', '-n', '-display_rotation:v:0', '90',
        '-i', clip, '-c', 'copy', rotated], {windowsHide: true, encoding: 'utf8'})
      assert.equal(result.status, 0, result.stderr)
      const report = measure(rotated, 'rotated')
      assert.equal(report.video.width, 360)
      assert.equal(report.video.height, 640)
      assert.equal(report.regions.receiver.width, 360)
      assert.equal(report.regions.receiver.height, 640)
    })
    await t.test('variable frame intervals use actual presentation timestamps', () => {
      const variable = encode('vfr', ['-i', clip, '-vf', "select='not(eq(mod(n,7),0))'", '-fps_mode', 'passthrough'])
      const report = measure(variable, 'vfr')
      assert.equal(report.audioVideo.count, 3)
      assert.ok(Math.abs(report.audioVideo.medianMs) < 35)
    })
    await t.test('separate screen regions measure video transit and observations after a route event', () => {
      const screens = encode('screens', ['-i', clip, '-filter_complex',
        '[0:v]split=2[s][r];[r]tpad=start_duration=0.15:start_mode=add:color=black[d];[s][d]hstack=shortest=1[v];[0:a]adelay=220:all=1[a]',
        '-map', '[v]', '-map', '[a]'])
      const report = measure(screens, 'screens', ['--source', '0:0:640:360', '--receiver', '640:0:640:360',
        '--limit-ms', '100', '--route-events', '4.2,4.5'])
      assert.ok(Math.abs(report.audioVideo.medianMs - 70) < 20, JSON.stringify(report.audioVideo))
      assert.ok(Math.abs(report.videoTransit.medianMs - 150) < 20, JSON.stringify(report.videoTransit))
      assert.ok(report.routeEvents[0].observationDelayMs > 3000)
      assert.equal(report.routeEvents[0].firstObservedPairedMarkerMs, report.routeEvents[1].firstObservedPairedMarkerMs)
      assert.match(report.routeEvents[0].note, /not exact network recovery/)
    })
    await t.test('a recording ending without a post-event marker cannot validate recovery', () => {
      const report = measure(clip, 'no-recovery-marker', ['--route-events', '9.8'], 2)
      assert.equal(report.audioVideo.status, 'within-limit')
      assert.equal(report.status, 'insufficient-evidence')
      assert.equal(report.routeEvents[0].firstObservedPairedMarkerMs, null)
    })
    await t.test('missing flashes produce insufficient evidence instead of resynchronizing to another pulse', () => {
      const missing = encode('missing', ['-i', clip, '-vf', "drawbox=color=black:t=fill:enable='between(t,4,4.6)'"])
      const report = measure(missing, 'missing', [], 2)
      assert.equal(report.audioVideo.status, 'insufficient-evidence')
      assert.equal(report.audioVideo.unmatchedAudio, 1)
    })
    await t.test('a source region reveals simultaneous loss of sound and video', () => {
      const longer = join(directory, 'long-reference.mp4')
      const generated = cli(['reference', longer, '--duration', '20'])
      assert.equal(generated.status, 0, generated.stderr)
      const lost = encode('lost-both', ['-i', longer, '-filter_complex',
        "[0:v]split=2[s][r];[r]drawbox=color=black:t=fill:enable='between(t,4,8.2)'[d];[s][d]hstack[v];[0:a]volume=0:enable='between(t,4,8.2)'[a]",
        '-map', '[v]', '-map', '[a]'])
      const report = measure(lost, 'lost-both', ['--source', '0:0:640:360', '--receiver', '640:0:640:360'], 2)
      assert.equal(report.status, 'insufficient-evidence')
      assert.equal(report.audioVideo.status, 'within-limit')
      assert.equal(report.videoTransit.unmatchedSource, 2)
    })
    await t.test('analysis refuses overlapping screens and never overwrites a report', () => {
      const overlap = cli(['analyze', clip, '--source', '0:0:320:360', '--output', join(directory, 'bad.json')])
      assert.equal(overlap.status, 1)
      assert.match(overlap.stderr, /sobrepor/)
      const output = join(directory, 'preserved.json')
      writeFileSync(output, 'preserve')
      const existing = cli(['analyze', clip, '--output', output])
      assert.equal(existing.status, 1)
      assert.equal(readFileSync(output, 'utf8'), 'preserve')
    })
    await t.test('CLI refuses options for another command, invalid events and missing values', () => {
      for (const args of [
        ['reference', clip, '--limit-ms', '80'], ['analyze', clip, '--duration', '10'],
        ['analyze', clip, '--output'], ['analyze', clip, '--route-events', '', '--output', 'unused.json'],
      ]) assert.equal(cli(args).status, 1)
    })
    console.log('[--muted] Relatórios sintéticos de sincronia: ' + directory)
  })
