import { deviceId } from "./audio.js";

const microphoneConstraints = {
  channelCount: 1, echoCancellation: true, autoGainControl: true, noiseSuppression: true,
};

export async function captureMicrophone(settings) {
  const audio = { ...microphoneConstraints, echoCancellation: settings.echo, noiseSuppression: settings.noise };
  if (settings.input) {
    const devices = await navigator.mediaDevices.enumerateDevices();
    const id = deviceId(devices, "audioinput", settings.input, settings.input_label);
    try {
      return await navigator.mediaDevices.getUserMedia({ audio: { ...audio, deviceId: { exact: id } }, video: false });
    } catch (error) {
      if (!["NotFoundError", "OverconstrainedError"].includes(error.name)) throw error;
    }
  }
  return navigator.mediaDevices.getUserMedia({ audio, video: false });
}

export async function filterMicrophone(stream, onFailure, signal) {
  const context = new AudioContext({ sampleRate: 48000 });
  const dispose = () => {
    if (context.state !== "closed") void context.close().catch(() => {});
  };
  signal.addEventListener("abort", dispose, { once: true });
  let destination;
  try {
    const [module] = await Promise.all([
      WebAssembly.compileStreaming(fetch("/assets/rnnoise.wasm", { signal })),
      context.audioWorklet.addModule("/assets/rnnoise-worklet.js"),
    ]);
    signal.throwIfAborted();

    const node = new AudioWorkletNode(context, "lira-rnnoise", {
      outputChannelCount: [1], channelCount: 1, channelCountMode: "explicit",
      processorOptions: { module },
    });
    const ready = new Promise((resolve, reject) => {
      const timeout = setTimeout(() => reject(new Error("RNNoise não respondeu.")), 4000);
      node.port.onmessage = ({ data }) => {
        clearTimeout(timeout);
        if (data === "ready") resolve();
        else reject(new Error("RNNoise não iniciou."));
      };
    });
    destination = context.createMediaStreamDestination();
    context.createMediaStreamSource(stream).connect(node).connect(destination);
    await Promise.all([context.resume(), ready]);
    signal.throwIfAborted();

    let failed = false;
    const fail = () => {
      if (failed || signal.aborted) return;
      failed = true;
      dispose();
      const raw = stream.getAudioTracks()[0];
      void raw.applyConstraints({ noiseSuppression: true }).catch(() => {});
      onFailure(raw);
    };
    node.addEventListener("processorerror", fail, { once: true });
    node.port.onmessage = ({ data }) => { if (data === "error") fail(); };
    return {
      track: destination.stream.getAudioTracks()[0],
      dispose() {
        signal.removeEventListener("abort", dispose);
        destination.stream.getTracks().forEach((track) => track.stop());
        dispose();
      },
    };
  } catch (error) {
    signal.removeEventListener("abort", dispose);
    destination?.stream.getTracks().forEach((track) => track.stop());
    dispose();
    throw error;
  }
}

function waitForIce(connection) {
  if (connection.iceGatheringState === "complete") return Promise.resolve();
  return new Promise((resolve) => {
    const finish = () => {
      clearTimeout(timeout);
      connection.removeEventListener("icegatheringstatechange", change);
      resolve();
    };
    const change = () => { if (connection.iceGatheringState === "complete") finish(); };
    const timeout = setTimeout(finish, 3000);
    connection.addEventListener("icegatheringstatechange", change);
  });
}

// Both sides use the offer's media section order. Keep the voice and video
// sections first so older peers can still negotiate the original tracks.
const mediaSlots = [
  ["voice", "audio"],
  ["screenVideo", "video"],
  ["screenAudio", "audio"],
];

export class CallPeer {
  constructor({ initiator, tracks, send, onTrack, onState }) {
    this.initiator = initiator;
    this.tracks = tracks;
    this.send = send;
    this.connection = new RTCPeerConnection({ iceServers: [] });
    this.lastOffer = -Infinity;
    this.revision = 0;
    this.mediaUpdate = Promise.resolve();
    this.connection.ontrack = ({ track, transceiver }) => {
      const index = this.connection.getTransceivers().indexOf(transceiver);
      const slot = mediaSlots[index];
      if (slot?.[1] === track.kind) onTrack(slot[0], track);
    };
    this.connection.onconnectionstatechange = () => onState(this.connection.connectionState);
    if (initiator) {
      for (const [, kind] of mediaSlots) {
        this.connection.addTransceiver(kind, { direction: "sendrecv" });
      }
    }
  }

  updateTracks() {
    this.mediaUpdate = this.mediaUpdate.catch(() => {}).then(async () => {
      if (this.connection.signalingState === "closed") return;
      const tracks = this.tracks();
      await Promise.all(this.connection.getTransceivers().map(({ sender, receiver }, index) => {
        const [role, kind] = mediaSlots[index] ?? [];
        if (kind !== receiver.track.kind) return;
        return sender.replaceTrack(tracks[role] ?? null);
      }));
    });
    return this.mediaUpdate;
  }

  async step(signals) {
    const connection = this.connection;
    if (connection.signalingState === "closed") return;
    for (const description of signals) {
      if (description.type === "answer") {
        if (this.initiator && description.revision === this.revision && connection.signalingState === "have-local-offer") {
          await connection.setRemoteDescription(description);
        }
      } else if (!this.initiator && description.revision >= this.revision) {
        if (description.revision > this.revision) {
          await connection.setRemoteDescription(description);
          this.revision = description.revision;
        }
        if (connection.signalingState === "have-remote-offer") {
          for (const transceiver of connection.getTransceivers()) transceiver.direction = "sendrecv";
          await this.updateTracks();
          await connection.setLocalDescription(await connection.createAnswer());
          await waitForIce(connection);
        }
        if (connection.localDescription?.type === "answer") {
          await this.send({ ...connection.localDescription.toJSON(), revision: this.revision });
        }
      }
    }

    if (!this.initiator || connection.signalingState === "closed") return;
    const restart = connection.connectionState === "failed" && connection.signalingState === "stable";
    if (!connection.localDescription || restart) {
      await this.updateTracks();
      await connection.setLocalDescription(await connection.createOffer({ iceRestart: restart }));
      this.revision += 1;
      await waitForIce(connection);
    }
    if (connection.signalingState === "have-local-offer" && performance.now() - this.lastOffer >= 2000) {
      this.lastOffer = performance.now();
      await this.send({ ...connection.localDescription.toJSON(), revision: this.revision });
    }
  }

  close() {
    this.connection.close();
  }
}

