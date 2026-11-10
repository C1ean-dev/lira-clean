import test from 'node:test'
import assert from 'node:assert/strict'
import {createAndroidTransport} from '../scripts/android-transport.mjs'

test('a transient missing emulator before restoration waits and retries the same command', () => {
  let tries = 0, polls = 0, now = 0, restored = 0
  const calls = []
  const transport = createAndroidTransport({adb: 'adb', serial: 'emulator-5602', avd: 'owned-test',
    now: () => now, sleep: ms => { now += ms }, onReconnect: () => { restored++ },
    execute: (_file, args) => {
      const command = args.slice(2).join(' '); calls.push(command)
      if (command === 'shell am force-stop dev.lira.clean' && tries++ === 0)
        return {status: 1, stdout: '', stderr: "adb.exe: device 'emulator-5602' not found"}
      if (command === 'get-state' && polls++ < 2)
        return {status: 1, stdout: '', stderr: "adb.exe: device 'emulator-5602' not found"}
      const replies = {'get-state': 'device', 'emu avd name': 'owned-test\nOK',
        'shell getprop ro.kernel.qemu': '1', 'shell cat /proc/sys/kernel/random/boot_id': 'same-boot'}
      return {status: 0, stdout: replies[command] ?? '', stderr: ''}
    }})
  transport.identify()
  transport.command('shell', 'am', 'force-stop', 'dev.lira.clean')
  assert.equal(tries, 2)
  assert.equal(restored, 1)
  assert.ok(calls.includes('emu avd name'))
  assert.ok(now > 0)
})
