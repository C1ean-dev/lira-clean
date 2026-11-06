export const audioDefaults = {
  input: "", input_label: "", output: "", output_label: "",
  volume: 100, microphone: 100, noise: true, echo: true, attenuation: false, sounds: true,
};

export function deviceId(devices, kind, id, label) {
  if (!id) return "";
  return devices.find((device) => device.kind === kind && device.deviceId === id)?.deviceId
    ?? devices.find((device) => device.kind === kind && label && device.label === label)?.deviceId
    ?? id;
}

export class CallAudio {
  constructor(settings) {
    this.settings = settings;
    this.outputs = new Map();
    this.speaking = false;
    this.context = globalThis.AudioContext ? new AudioContext() : undefined;
    this.resume();
  }

  resume() {
    void this.context?.resume().catch(() => {});
    for (const output of this.outputs.values()) {
      if (output?.sourcePlayer?.paused) void output.sourcePlayer.play().catch(() => {});
    }
  }

  setSettings(settings) {
    this.settings = settings;
    if (this.microphone) this.microphone.gain.gain.value = settings.microphone / 100;
    this.updateLevels();
    for (const element of this.outputs.keys()) void this.setOutput(element);
  }

  async setOutput(element) {
    if (!element.setSinkId) return;
    const { output, output_label: label } = this.settings;
    try {
      const devices = output ? await navigator.mediaDevices.enumerateDevices() : [];
      if (output !== this.settings.output || !this.outputs.has(element)) return;
      await element.setSinkId(deviceId(devices, "audiooutput", output, label));
    } catch {
      if (output === this.settings.output && this.outputs.has(element)) {
        await element.setSinkId("").catch(() => {});
      }
    }
  }

  connect(track) {
    const context = this.context;
    if (!context) return undefined;
    const source = context.createMediaStreamSource(new MediaStream([track]));
    const gain = context.createGain();
    const destination = context.createMediaStreamDestination();
    source.connect(gain).connect(destination);
    const processed = destination.stream.getAudioTracks()[0];
    return {
      gain, source, track: processed,
      dispose() {
        source.disconnect();
        gain.disconnect();
        processed.stop();
      },
    };
  }

  setMicrophone(track) {
    this.microphone?.dispose();
    clearInterval(this.meter);
    this.speaking = false;
    this.updateLevels();
    this.microphone = track ? this.connect(track) : undefined;
    if (!this.microphone) return track;
    this.microphone.gain.gain.value = this.settings.microphone / 100;
    const analyser = this.context.createAnalyser();
    analyser.fftSize = 512;
    this.microphone.gain.connect(analyser);
    const samples = new Float32Array(analyser.fftSize);
    this.meter = setInterval(() => {
      let speaking = false;
      if (this.settings.attenuation && track.enabled) {
        analyser.getFloatTimeDomainData(samples);
        const energy = samples.reduce((sum, value) => sum + value * value, 0) / samples.length;
        speaking = energy > 0.0009;
      }
      if (speaking !== this.speaking) {
        this.speaking = speaking;
        this.updateLevels();
      }
    }, 80);
    return this.microphone.track;
  }

  attach(element, track) {
    this.detach(element);
    const output = this.connect(track);
    if (output) {
      // Chromium needs a media element playing the incoming RTC track before Web Audio receives samples.
      const sourcePlayer = new Audio();
      sourcePlayer.srcObject = new MediaStream([track]);
      sourcePlayer.volume = 0;
      output.sourcePlayer = sourcePlayer;
      void sourcePlayer.play().catch(() => {});
    }
    this.outputs.set(element, output);
    this.updateLevels();
    void this.setOutput(element);
    return output?.track ?? track;
  }

  detach(element) {
    const output = this.outputs.get(element);
    if (output?.sourcePlayer) {
      output.sourcePlayer.pause();
      output.sourcePlayer.srcObject = null;
    }
    output?.dispose();
    this.outputs.delete(element);
  }

  updateLevels() {
    const volume = this.settings.volume / 100;
    const level = volume * (this.settings.attenuation && this.speaking ? 0.35 : 1);
    for (const [element, output] of this.outputs) {
      if (output) output.gain.gain.setTargetAtTime(level, this.context.currentTime, 0.04);
      else element.volume = Math.min(1, level);
    }
  }

  tone(joined) {
    const context = this.context;
    if (!this.settings.sounds || !this.settings.volume || context?.state !== "running") return;
    const oscillator = context.createOscillator();
    const gain = context.createGain();
    const now = context.currentTime;
    oscillator.frequency.setValueAtTime(joined ? 440 : 554, now);
    oscillator.frequency.setValueAtTime(joined ? 554 : 440, now + 0.07);
    gain.gain.setValueAtTime(0.04 * this.settings.volume / 100, now);
    gain.gain.linearRampToValueAtTime(0, now + 0.15);
    oscillator.connect(gain);
    const destination = context.createMediaStreamDestination();
    gain.connect(destination);
    const audio = new Audio();
    audio.srcObject = destination.stream;
    this.outputs.set(audio, undefined);
    void this.setOutput(audio).then(() => audio.play()).catch(() => {});
    oscillator.onended = () => {
      audio.pause();
      this.outputs.delete(audio);
      destination.stream.getTracks().forEach((track) => track.stop());
    };
    oscillator.start();
    oscillator.stop(now + 0.16);
  }

  close() {
    clearInterval(this.meter);
    this.microphone?.dispose();
    for (const element of this.outputs.keys()) this.detach(element);
    void this.context?.close().catch(() => {});
  }
}

