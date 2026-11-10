import {spawnSync} from 'node:child_process'

export function createAndroidTransport({adb, serial, avd, execute = spawnSync,
  now = Date.now, sleep = ms => Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms),
  timeoutMs = 30000, commandTimeoutMs = 300000, onReconnect = () => {}, trace = () => {}, checkAlive = () => {}}) {
  if (!/^emulator-\d+$/.test(serial)) throw new Error('Selecione somente o emulador exclusivo do teste.')
  let identity, recovering = false
  function invoke(args, timeout = commandTimeoutMs) {
    checkAlive()
    const result = execute(adb, ['-s', serial, ...args], {
      encoding: 'utf8', windowsHide: true, timeout, maxBuffer: 4 * 1024 * 1024,
    })
    checkAlive()
    return result
  }
  const missing = result => !result.error && result.status !== 0 && !String(result.stdout ?? '').trim()
    && /(?:device ['"][^'"]+['"] not found|device offline)\s*$/i.test(String(result.stderr ?? ''))
  function error(result) { return result.error ?? new Error(`${adb}: ${result.stdout ?? ''}\n${result.stderr ?? ''}`) }
  function direct(...args) {
    const result = invoke(args, 5000)
    if (result.error || result.status !== 0) throw error(result)
    return String(result.stdout ?? '')
  }
  function identify() {
    if (direct('shell', 'getprop', 'ro.kernel.qemu').trim() !== '1') throw new Error('O destino nao e um emulador.')
    const name = direct('emu', 'avd', 'name').split(/\r?\n/).find(line => line.trim() && line.trim() !== 'OK')?.trim()
    const boot = direct('shell', 'cat', '/proc/sys/kernel/random/boot_id').trim()
    if (!name || !boot || (avd && name !== avd) || (identity && name !== identity.name))
      throw new Error('A identidade do emulador de teste mudou; nenhuma etapa sera repetida.')
    if (identity && boot !== identity.boot) throw new Error('O emulador reiniciou; a jornada precisa comecar do inicio.')
    identity = {name, boot}
  }
  function command(...args) {
    const deadline = now() + timeoutMs
    for (;;) {
      const result = invoke(args)
      if (!result.error && result.status === 0) return String(result.stdout ?? '')
      // Retry only failures selecting the transport, before the command ran.
      // Never replay a timed-out/partially executed instrumentation journey.
      if (!identity || recovering || !missing(result)) throw error(result)
      trace({event: 'disconnected', operation: args.slice(0, 3)})
      recovering = true
      try {
        let connected = false
        while (now() < deadline) {
          const state = invoke(['get-state'], Math.min(3000, Math.max(1, deadline - now())))
          if (!state.error && state.status === 0 && String(state.stdout).trim() === 'device') {
            identify()
            onReconnect(direct)
            trace({event: 'reconnected'})
            connected = true
            break
          }
          if (!missing(state)) throw error(state)
          sleep(Math.min(500, Math.max(1, deadline - now())))
        }
        if (!connected) {
          trace({event: 'deadline'})
          throw new Error(`O emulador ${serial} nao reconectou em ${timeoutMs / 1000}s; a etapa Android falhou.`)
        }
      } finally { recovering = false }
      if (now() >= deadline) throw new Error('A reconexao do emulador excedeu o prazo.')
    }
  }
  return {command, identify}
}
