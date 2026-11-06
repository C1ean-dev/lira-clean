import createRnnoise from "./rnnoise.js";

const frameSize = 480;
const scale = 32768;

class RnnoiseWorklet extends AudioWorkletProcessor {
  constructor({ processorOptions }) {
    super();
    this.frame = new Float32Array(frameSize);
    this.output = new Float32Array(frameSize);
    this.offset = 0;
    void this.start(processorOptions.module);
  }

  async start(module) {
    try {
      if (sampleRate !== 48000) throw new Error("RNNoise requer 48 kHz.");
      const engine = await createRnnoise({
        instantiateWasm(imports, receive) {
          const instance = new WebAssembly.Instance(module, imports);
          receive(instance);
          return instance.exports;
        },
      });
      this.state = engine._rnnoise_create(0);
      this.pointer = engine._malloc(frameSize * Float32Array.BYTES_PER_ELEMENT);
      this.outputPointer = engine._malloc(frameSize * Float32Array.BYTES_PER_ELEMENT);
      if (!this.state || !this.pointer || !this.outputPointer) throw new Error("RNNoise não iniciou.");
      this.engine = engine;
      this.port.postMessage("ready");
    } catch {
      this.port.postMessage("error");
    }
  }

  process(inputs, outputs) {
    const input = inputs[0]?.[0];
    const output = outputs[0]?.[0];
    if (!input || !output || !this.engine) return true;

    try {
      for (let i = 0; i < input.length; i += 1) {
        output[i] = this.output[this.offset];
        this.frame[this.offset] = Math.max(-32768, Math.min(32767, input[i] * scale));
        this.offset += 1;
        if (this.offset !== frameSize) continue;
        const frameStart = this.pointer / Float32Array.BYTES_PER_ELEMENT;
        this.engine.HEAPF32.set(this.frame, frameStart);
        this.engine._rnnoise_process_frame(this.state, this.outputPointer, this.pointer);
        const frameOutput = this.outputPointer / Float32Array.BYTES_PER_ELEMENT;
        for (let sample = 0; sample < frameSize; sample += 1) {
          this.output[sample] = Math.max(-1, Math.min(1, this.engine.HEAPF32[frameOutput + sample] / scale));
        }
        this.offset = 0;
      }
    } catch {
      this.engine = null;
      output.fill(0);
      this.port.postMessage("error");
    }
    return true;
  }
}

registerProcessor("lira-rnnoise", RnnoiseWorklet);

