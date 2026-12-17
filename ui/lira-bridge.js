export const RENDER_SIGNALING_HOST = "lira-signaling.onrender.com";
export const ALL_INVITE_PREFIX = "LIRA-ALL:";

export const SHARED_RTC_CONFIG = {
  iceServers: [
    { urls: "stun:stun.l.google.com:19302" },
    { urls: "stun:global.stun.twilio.com:3478" },
  ],
  iceTransportPolicy: "all",
  bundlePolicy: "max-bundle",
  rtcpMuxPolicy: "require",
};

export function parseLiraInvite(text) {
  if (typeof text !== "string") return null;
  let raw = text.trim();
  if (raw.includes("#invite=")) {
    const match = raw.match(/#invite=([^&#\s]+)/i);
    if (match?.[1]) raw = decodeURIComponent(match[1]);
  } else if (raw.includes("invite=")) {
    const match = raw.match(/[?&]invite=([^&#\s]+)/i);
    if (match?.[1]) raw = decodeURIComponent(match[1]);
  }

  if (!raw.startsWith(ALL_INVITE_PREFIX)) return null;

  try {
    const encoded = raw.slice(ALL_INVITE_PREFIX.length).trim();
    const base64 = encoded.replace(/-/g, "+").replace(/_/g, "/");
    const binary = atob(base64);
    const bytes = Uint8Array.from(binary, (c) => c.charCodeAt(0));
    const json = new TextDecoder("utf-8", { fatal: true }).decode(bytes);
    const parsed = JSON.parse(json);
    if (parsed?.version !== 1 || typeof parsed.room !== "string" || !parsed.room) {
      return null;
    }
    return {
      version: 1,
      room: parsed.room.toUpperCase(),
      signaling: parsed.signaling || "render",
      direct: parsed.direct,
      ipv6: parsed.ipv6,
      rawInvite: raw,
    };
  } catch {
    return null;
  }
}

export function slugify(name) {
  return (name || "")
    .normalize("NFD")
    .replace(/\p{Mark}/gu, "")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-|-$/g, "")
    .slice(0, 32) || "sala";
}

const housePrefix = "house-zone-";
const corridor = { code: "corredor", name: "Corredor Geral", zoneId: null, houseId: null };

function voiceLocation(player) {
  const zoneId = typeof player.currentZoneId === "string" ? player.currentZoneId : null;
  const houseId = player.currentHouseId || (zoneId?.startsWith(housePrefix) ? zoneId.slice(housePrefix.length) : null);
  return { zoneId: zoneId || (houseId ? housePrefix + houseId : null), houseId };
}

function sameLocation(a, b) {
  return a.zoneId === b.zoneId && a.houseId === b.houseId;
}

export function resolveCallGlare(myId, remoteId, existingDir) {
  if (!existingDir) return "replace-with-incoming";
  if (existingDir === "out") {
    return myId < remoteId ? "drop-incoming" : "replace-with-incoming";
  }
  return "replace-with-incoming";
}

export function createSilentAudioTrack() {
  try {
    const scope = typeof window !== "undefined" ? window : globalThis;
    const AudioContextClass = scope.AudioContext || scope.webkitAudioContext;
    if (!AudioContextClass) return null;
    const ctx = new AudioContextClass();
    const dest = ctx.createMediaStreamDestination();
    const track = dest.stream.getAudioTracks()[0];
    if (ctx.state === "suspended") ctx.resume?.().catch(() => {});
    return track || null;
  } catch (err) {
    console.warn("[LiraBridge] Erro ao criar áudio silencioso:", err);
    return null;
  }
}

export function createDummyVideoTrack() {
  try {
    if (typeof document === "undefined") return null;
    const canvas = document.createElement("canvas");
    canvas.width = 16;
    canvas.height = 16;
    const ctx = canvas.getContext("2d");
    if (ctx) {
      ctx.fillStyle = "#0c0e14";
      ctx.fillRect(0, 0, 16, 16);
    }
    const stream = canvas.captureStream(5);
    const track = stream.getVideoTracks()[0];
    if (track) {
      track.enabled = false;
      track.__isDummy = true;
      return track;
    }
  } catch (err) {
    console.warn("[LiraBridge] Erro ao criar faixa dummy de vídeo:", err);
  }
  return null;
}

export class LiraSpaceClient {
  constructor({ invite, nickname, host, port, secure, onSnapshot, onChatMessage, onStatus }) {
    this.invite = invite;
    this.roomCode = invite.room;
    this.nickname = nickname || "Visitante Clean";
    this.signalingHost = host || (invite.signaling === "render" ? RENDER_SIGNALING_HOST : "127.0.0.1");
    this.signalingPort = port !== undefined ? port : (this.signalingHost === "127.0.0.1" || this.signalingHost === "localhost" ? 9000 : 443);
    this.signalingSecure = secure !== undefined ? secure : (this.signalingPort === 443);

    this.onSnapshot = onSnapshot || (() => {});
    this.onChatMessage = onChatMessage || (() => {});
    this.onStatus = onStatus || (() => {});

    this.spaceName = `Espaço ${this.roomCode.slice(0, 8)}`;
    this.mapData = null;
    this.channels = [corridor];
    this.selectedChannelCode = "corredor";
    this.currentZoneId = null;
    this.currentHouseId = null;
    this.spaceGroupCode = "lira:" + this.roomCode.toLowerCase();
    this.messages = new Map();

    this.peer = null;
    this.peerId = null;
    this.hostConn = null;
    this.remotePlayers = new Map();
    this.mediaCalls = new Map();
    this.liveVoiceCalls = new Map();

    this.isCallActive = false;
    this.isScreenSharing = false;
    this.screenStream = null;
    this.dummyVideoTrack = null;
    this.localStream = null;
    this.remoteAudioTracks = new Map();
    this.remoteVideoStreams = new Map();
    this.onRemoteStream = null;
    this.onRemoteEnd = null;
    this.onRemoteVideoTrack = null;
    this.onRemoteVideoEnd = null;

    this.statusText = "Conectando ao espaço Lira…";
    this.connected = false;
    this.reconnectTimer = null;
  }

  connect() {
    const PeerClass = window.Peer || globalThis.Peer;
    if (!PeerClass) {
      this.statusText = "Biblioteca de conexão WebRTC indisponível.";
      this.onStatus(this.statusText);
      return;
    }

    const randomSuffix = Math.random().toString(36).substring(2, 7);
    this.peerId = `lira-${this.roomCode}-peer-${randomSuffix}`;

    try {
      this.peer = new PeerClass(this.peerId, {
        host: this.signalingHost,
        port: this.signalingPort,
        path: "/",
        secure: this.signalingSecure,
        config: SHARED_RTC_CONFIG,
      });
    } catch (err) {
      this.statusText = `Falha ao iniciar nó: ${err?.message || err}`;
      this.onStatus(this.statusText);
      return;
    }

    this.peer.on("open", (id) => {
      this.peerId = id;
      this.statusText = "Conectado ao servidor de sinalização. Buscando anfitrião…";
      this.onStatus(this.statusText);
      this.connectToHost();
    });

    this.peer.on("error", (err) => {
      const msg = err?.message || String(err);
      if (err?.type === "peer-unavailable" || msg.includes("Could not connect to peer")) {
        this.statusText = `Aguardando o anfitrião entrar no espaço (sala ${this.roomCode})…`;
        this.onStatus(this.statusText);
        if (!this.reconnectTimer && !this.connected) {
          this.reconnectTimer = setTimeout(() => {
            this.reconnectTimer = null;
            if (this.peer && !this.peer.destroyed && !this.connected) {
              this.connectToHost();
            }
          }, 3500);
        }
        return;
      }
      this.statusText = `Erro na rede do espaço: ${msg}`;
      this.onStatus(this.statusText);
    });

    this.peer.on("call", (call) => {
      this.handleIncomingCall(call);
    });

    this.peer.on("disconnected", () => {
      if (this.peer && !this.peer.destroyed) {
        try { this.peer.reconnect(); } catch {}
      }
    });
  }

  connectToHost() {
    if (!this.peer || this.peer.destroyed) return;
    const hostPeerId = `lira-${this.roomCode}-host`;
    const metadata = {
      player: {
        id: this.peerId,
        name: this.nickname,
        gameId: this.peerId,
        isCameraOff: true,
        isMuted: true,
      },
    };

    try {
      this.hostConn = this.peer.connect(hostPeerId, {
        metadata,
        reliable: true,
      });
    } catch (err) {
      this.statusText = `Falha ao conectar com o anfitrião: ${err?.message || err}`;
      this.onStatus(this.statusText);
      return;
    }

    this.hostConn.on("open", () => {
      if (this.reconnectTimer) {
        clearTimeout(this.reconnectTimer);
        this.reconnectTimer = null;
      }
      this.connected = true;
      this.statusText = "Conectado ao espaço!";
      this.onStatus(this.statusText);

      this.sendToHost({
        type: "PLAYER_JOIN",
        senderId: this.peerId,
        payload: {
          player: {
            id: this.peerId,
            name: this.nickname,
            currentZoneId: this.currentZoneId,
            currentHouseId: this.currentHouseId,
            isCameraOff: true,
            isMuted: !this.isCallActive,
            x: 34,
            y: 20,
          },
        },
        timestamp: Date.now(),
      });

      this.notifySnapshot();
    });

    this.hostConn.on("data", (data) => {
      this.handleHostMessage(data);
    });

    this.hostConn.on("close", () => {
      this.connected = false;
      this.statusText = "Conexão com o espaço encerrada. Aguardando anfitrião…";
      this.onStatus(this.statusText);
      this.notifySnapshot();
      if (!this.reconnectTimer) {
        this.reconnectTimer = setTimeout(() => {
          this.reconnectTimer = null;
          if (this.peer && !this.peer.destroyed && !this.connected) {
            this.connectToHost();
          }
        }, 3500);
      }
    });

    this.hostConn.on("error", (err) => {
      this.statusText = `Erro no canal de dados: ${err?.message || err}`;
      this.onStatus(this.statusText);
    });
  }

  sendToHost(message) {
    if (this.hostConn && this.hostConn.open) {
      try {
        this.hostConn.send(message);
      } catch (err) {
        console.warn("[LiraSpaceClient] Erro ao enviar mensagem:", err);
      }
    }
  }

  handleHostMessage(msg) {
    if (!msg || typeof msg !== "object") return;
    switch (msg.type) {
      case "MAP_SYNC": {
        const map = msg.payload?.mapData;
        if (map) {
          this.mapData = map;
          if (map.name) this.spaceName = map.name;
          this.buildChannelsFromMap();
          this.notifySnapshot();
        }
        break;
      }

      case "PLAYER_JOIN":
      case "PLAYER_UPDATE": {
        const update = msg.payload?.player;
        // O Lira envia atualizações parciais só com senderId no envelope.
        const id = msg.senderId || update?.id;
        if (update && id && id !== this.peerId) {
          const player = { ...update, id };
          const current = this.remotePlayers.get(player.id) || {};
          if ("currentHouseId" in player && player.currentHouseId !== current.currentHouseId && !("currentZoneId" in player)) {
            player.currentZoneId = player.currentHouseId ? housePrefix + player.currentHouseId : null;
          }
          const merged = { ...current, ...player };
          this.remotePlayers.set(player.id, merged);
          if ("currentHouseId" in player || "currentZoneId" in player) this.buildChannelsFromMap();
          if (player.isScreenSharing === false) {
            this.onRemoteVideoEnd?.(player.id);
          } else if (player.isScreenSharing === true) {
            const pending = this.remoteVideoStreams.get(player.id);
            if (pending && pending.track.readyState === "live" && this.mediaCalls.has(player.id)) {
              this.onRemoteVideoTrack?.(player.id, pending.stream, pending.track);
            }
          }
          this.checkZoneCalls();
          this.notifySnapshot();
        }
        break;
      }

      case "PLAYER_LEAVE": {
        const peerId = msg.payload?.peerId || msg.senderId;
        if (peerId) {
          this.remotePlayers.delete(peerId);
          this.buildChannelsFromMap();
          this.endCallWithPeer(peerId);
          this.notifySnapshot();
        }
        break;
      }

      case "CHAT_MESSAGE": {
        const chat = msg.payload?.message;
        if (chat) {
          const ch = chat.channelId || "corredor";
          if (!this.messages.has(ch)) this.messages.set(ch, []);
          this.messages.get(ch).push(chat);
          this.onChatMessage(chat);
          this.notifySnapshot();
        }
        break;
      }

      default:
        break;
    }
  }

  channelFor(player) {
    const location = voiceLocation(player);
    return this.channels.find((channel) => sameLocation(channel, location));
  }

  buildChannelsFromMap() {
    const map = this.mapData || {};
    const list = [corridor];
    const seenCodes = new Set(["corredor"]);
    const add = (zoneId, houseId, name, color) => {
      if (!zoneId || list.some((c) => sameLocation(c, { zoneId, houseId }))) return;
      const base = slugify(name);
      let code = base;
      let suffix = 2;
      while (seenCodes.has(code)) code = `${base}-${suffix++}`;
      seenCodes.add(code);
      list.push({ code, name, zoneId, houseId, color });
    };
    const houses = new Map();
    for (const item of Array.isArray(map.furniture) ? map.furniture : []) {
      if (item?.id && (item.houseName || item.houseOwnerId)) houses.set(item.id, item.houseName);
    }
    for (const [id, interior] of Object.entries(map.houseInteriors || {})) {
      houses.set(id, houses.get(id) || interior?.name);
    }
    for (const zone of Array.isArray(map.zones) ? map.zones : []) {
      if (zone?.id?.startsWith(housePrefix)) {
        const id = zone.id.slice(housePrefix.length);
        houses.set(id, houses.get(id) || zone.name);
      } else if (zone?.id) {
        add(zone.id, null, zone.name || "Sala", zone.color);
      }
    }
    for (const [id, title] of houses) {
      const name = title || "Casa";
      add(housePrefix + id, id, name);
      const rooms = map.houseInteriors?.[id]?.zones;
      for (const zone of Array.isArray(rooms) ? rooms : []) {
        if (zone?.id && !zone.isLocked) add(zone.id, id, name + " · " + (zone.name || "Sala"), zone.color);
      }
    }
    // O primeiro PLAYER_JOIN pode chegar antes do mapa.
    for (const player of [this, ...this.remotePlayers.values()]) {
      const { houseId, zoneId } = voiceLocation(player);
      if (houseId && !houses.has(houseId)) {
        const name = "Casa " + houseId;
        add(zoneId, houseId, zoneId === housePrefix + houseId ? name : name + " · " + zoneId);
      }
    }
    this.channels = list;
    const selected = this.channelFor(this);
    if (selected) this.selectedChannelCode = selected.code;
    else this.setChannel("corredor");
  }

  setChannel(code) {
    const target = this.channels.find((c) => c.code === code);
    if (!target) return;
    this.selectedChannelCode = target.code;
    if (!sameLocation(target, voiceLocation(this))) {
      this.currentZoneId = target.zoneId;
      this.currentHouseId = target.houseId;
      this.sendToHost({
        type: "PLAYER_UPDATE",
        senderId: this.peerId,
        payload: {
          player: {
            id: this.peerId,
            currentZoneId: this.currentZoneId,
            currentHouseId: this.currentHouseId,
          },
        },
        timestamp: Date.now(),
      });

      this.checkZoneCalls();
      this.notifySnapshot();
    }
  }

  sendMessage(text) {
    if (!text || !text.trim()) return;
    const chat = {
      id: crypto.randomUUID ? crypto.randomUUID() : String(Date.now()),
      senderId: this.peerId,
      senderName: this.nickname,
      text: text.trim(),
      channelId: this.selectedChannelCode,
      timestamp: Date.now(),
    };
    const ch = this.selectedChannelCode || "corredor";
    if (!this.messages.has(ch)) this.messages.set(ch, []);
    this.messages.get(ch).push(chat);
    this.sendToHost({
      type: "CHAT_MESSAGE",
      senderId: this.peerId,
      payload: { message: chat },
      timestamp: Date.now(),
    });
    this.onChatMessage(chat);
    this.notifySnapshot();
  }

  getOrCreateDummyVideoTrack() {
    if (this.dummyVideoTrack && this.dummyVideoTrack.readyState === "live") {
      return this.dummyVideoTrack;
    }
    this.dummyVideoTrack = createDummyVideoTrack();
    return this.dummyVideoTrack;
  }

  buildOutboundStream() {
    const stream = new MediaStream();
    if (this.isScreenSharing) {
      const screenAudio = this.screenStream?.getAudioTracks().find((t) => t.readyState === "live");
      if (screenAudio) {
        stream.addTrack(screenAudio);
      } else if (this.localStream) {
        const mic = this.localStream.getAudioTracks()[0];
        if (mic) stream.addTrack(mic);
      }
    } else if (this.localStream) {
      const mic = this.localStream.getAudioTracks()[0];
      if (mic) stream.addTrack(mic);
    }

    if (this.isScreenSharing && this.screenStream) {
      const videoTrack = this.screenStream.getVideoTracks().find((t) => t.readyState === "live");
      if (videoTrack) stream.addTrack(videoTrack);
    } else {
      const dummy = this.getOrCreateDummyVideoTrack();
      if (dummy) stream.addTrack(dummy);
    }

    return stream;
  }

  startCall(localStream, onRemoteStream, onRemoteEnd, onRemoteVideoTrack, onRemoteVideoEnd) {
    this.isCallActive = true;
    this.localStream = localStream;
    this.onRemoteStream = onRemoteStream;
    this.onRemoteEnd = onRemoteEnd;
    this.onRemoteVideoTrack = onRemoteVideoTrack;
    this.onRemoteVideoEnd = onRemoteVideoEnd;

    this.sendToHost({
      type: "PLAYER_UPDATE",
      senderId: this.peerId,
      payload: {
        player: {
          id: this.peerId,
          isMuted: false,
          isScreenSharing: this.isScreenSharing,
          currentZoneId: this.currentZoneId,
          currentHouseId: this.currentHouseId,
        },
      },
      timestamp: Date.now(),
    });

    this.checkZoneCalls();
    this.notifySnapshot();
  }

  setScreenStream(screenStream) {
    if (screenStream) {
      this.isScreenSharing = true;
      this.screenStream = screenStream;
      const screenVideoTrack = screenStream.getVideoTracks().find((t) => t.readyState === "live");

      this.sendToHost({
        type: "PLAYER_UPDATE",
        senderId: this.peerId,
        payload: {
          player: {
            id: this.peerId,
            isScreenSharing: true,
          },
        },
        timestamp: Date.now(),
      });

      if (screenVideoTrack) {
        for (const [peerId, call] of this.mediaCalls) {
          const pc = call.peerConnection;
          const senders = pc && typeof pc.getSenders === "function" ? pc.getSenders() : [];
          const videoSender = senders.find((s) => s.track?.kind === "video" || s.kind === "video");

          if (videoSender) {
            void videoSender.replaceTrack(screenVideoTrack).catch((err) => {
              console.warn("[LiraSpaceClient] Falha ao substituir faixa de vídeo no sender:", peerId, err);
            });
          } else {
            try {
              call.close();
              this.mediaCalls.delete(peerId);
              const newStream = this.buildOutboundStream();
              const newCall = this.peer.call(peerId, newStream);
              if (newCall) {
                newCall.__dir = "out";
                this.setupCall(newCall, peerId);
              }
            } catch (err) {
              console.warn("[LiraSpaceClient] Falha ao rediscar para par com tela:", peerId, err);
            }
          }

          this.startLiveVoiceCall(peerId);
        }
      }
    } else {
      const wasSharing = this.isScreenSharing;
      this.isScreenSharing = false;
      this.screenStream = null;

      this.stopLiveVoiceCalls();

      const dummy = this.getOrCreateDummyVideoTrack();
      const micTrack = this.localStream?.getAudioTracks()[0];

      for (const [peerId, call] of this.mediaCalls) {
        const pc = call.peerConnection;
        const senders = pc && typeof pc.getSenders === "function" ? pc.getSenders() : [];
        const videoSender = senders.find((s) => s.track?.kind === "video" || s.kind === "video");
        if (videoSender && dummy) {
          void videoSender.replaceTrack(dummy).catch(() => {});
        }
        const audioSender = senders.find((s) => s.track?.kind === "audio" || s.kind === "audio");
        if (audioSender && micTrack) {
          void audioSender.replaceTrack(micTrack).catch(() => {});
        }
      }

      if (wasSharing) {
        this.sendToHost({
          type: "PLAYER_UPDATE",
          senderId: this.peerId,
          payload: {
            player: {
              id: this.peerId,
              isScreenSharing: false,
            },
          },
          timestamp: Date.now(),
        });
      }
    }
    this.notifySnapshot();
  }

  startLiveVoiceCall(peerId) {
    if (!this.peer || this.peer.destroyed || !this.localStream || this.liveVoiceCalls.has(peerId)) return;
    const micTrack = this.localStream.getAudioTracks()[0];
    if (!micTrack) return;

    try {
      const call = this.peer.call(peerId, new MediaStream([micTrack]), {
        metadata: { kind: "live-voice" },
      });
      if (call) {
        this.liveVoiceCalls.set(peerId, call);
        const cleanup = () => {
          if (this.liveVoiceCalls.get(peerId) === call) {
            this.liveVoiceCalls.delete(peerId);
          }
        };
        call.on("close", cleanup);
        call.on("error", cleanup);
      }
    } catch (err) {
      console.warn("[LiraSpaceClient] Falha ao iniciar chamada live-voice com:", peerId, err);
    }
  }

  handleIncomingLiveVoiceCall(call) {
    const peerId = call.peer;
    const previous = this.liveVoiceCalls.get(peerId);
    if (previous && previous !== call) {
      try { previous.close(); } catch {}
    }
    this.liveVoiceCalls.set(peerId, call);

    const silent = createSilentAudioTrack();
    try {
      call.answer(silent ? new MediaStream([silent]) : new MediaStream());
    } catch (err) {
      console.warn("[LiraSpaceClient] Falha ao responder live-voice:", peerId, err);
    }

    call.on("stream", (remoteVoiceStream) => {
      if (this.liveVoiceCalls.get(peerId) !== call) return;
      const track = remoteVoiceStream.getAudioTracks()[0];
      if (track) {
        this.remoteAudioTracks.set(peerId + "-voice", track);
        this.onRemoteStream?.(peerId, remoteVoiceStream, track);
      }
    });

    const cleanup = () => {
      if (this.liveVoiceCalls.get(peerId) === call) {
        this.liveVoiceCalls.delete(peerId);
        this.remoteAudioTracks.delete(peerId + "-voice");
      }
    };
    call.on("close", cleanup);
    call.on("error", cleanup);
  }

  stopLiveVoiceCalls() {
    for (const [, call] of this.liveVoiceCalls) {
      try { call.close(); } catch {}
    }
    this.liveVoiceCalls.clear();
  }

  updateMicrophone(enabled) {
    if (this.localStream) {
      this.localStream.getAudioTracks().forEach((track) => {
        track.enabled = enabled;
      });
    }
    this.sendToHost({
      type: "PLAYER_UPDATE",
      senderId: this.peerId,
      payload: {
        player: {
          id: this.peerId,
          isMuted: !enabled,
        },
      },
      timestamp: Date.now(),
    });
  }

  endCall() {
    this.setScreenStream(null);
    this.isCallActive = false;
    for (const [peerId, call] of this.mediaCalls) {
      try { call.close(); } catch {}
      this.onRemoteEnd?.(peerId);
    }
    this.mediaCalls.clear();
    this.remoteAudioTracks.clear();
    this.remoteVideoStreams.clear();
    this.stopLiveVoiceCalls();

    this.sendToHost({
      type: "PLAYER_UPDATE",
      senderId: this.peerId,
      payload: {
        player: {
          id: this.peerId,
          isMuted: true,
          isScreenSharing: false,
        },
      },
      timestamp: Date.now(),
    });
    this.notifySnapshot();
  }

  checkZoneCalls() {
    if (!this.isCallActive || !this.localStream || !this.peer) return;

    for (const [peerId, player] of this.remotePlayers) {
      const inSameZone = sameLocation(voiceLocation(player), voiceLocation(this));
      const existingCall = this.mediaCalls.get(peerId);

      if (inSameZone && !existingCall) {
        try {
          const streamToSend = this.buildOutboundStream();
          const call = this.peer.call(peerId, streamToSend);
          if (call) {
            call.__dir = "out";
            this.setupCall(call, peerId);
          }
        } catch (err) {
          console.warn("[LiraSpaceClient] Falha ao discar para participante:", peerId, err);
        }

        if (this.isScreenSharing) {
          this.startLiveVoiceCall(peerId);
        }
      } else if (!inSameZone && (existingCall || this.liveVoiceCalls.has(peerId))) {
        this.endCallWithPeer(peerId);
      }
    }
  }

  setupCall(call, peerId) {
    this.mediaCalls.set(peerId, call);

    call.on("stream", (remoteStream) => {
      if (this.mediaCalls.get(peerId) !== call) return;
      const track = remoteStream.getAudioTracks()[0];
      if (track) {
        this.remoteAudioTracks.set(peerId, track);
        this.onRemoteStream?.(peerId, remoteStream, track);
      }
      const videoTrack = remoteStream.getVideoTracks().find((t) => !t.__isDummy && t.readyState === "live");
      if (videoTrack) {
        this.remoteVideoStreams.set(peerId, { stream: remoteStream, track: videoTrack });
        if (this.remotePlayers.get(peerId)?.isScreenSharing === true) {
          this.onRemoteVideoTrack?.(peerId, remoteStream, videoTrack);
        }
      }
    });

    if (call.peerConnection) {
      const pc = call.peerConnection;
      pc.addEventListener("track", (evt) => {
        if (evt.track.kind === "video") {
          const onTrackActive = () => {
            if (this.mediaCalls.get(peerId) !== call) return;
            if (evt.track.readyState === "live" && !evt.track.__isDummy) {
              const stream = evt.streams[0] || new MediaStream([evt.track]);
              this.remoteVideoStreams.set(peerId, { stream, track: evt.track });
              if (this.remotePlayers.get(peerId)?.isScreenSharing === true) {
                this.onRemoteVideoTrack?.(peerId, stream, evt.track);
              }
            }
          };
          evt.track.addEventListener("unmute", onTrackActive);
          if (!evt.track.muted && evt.track.readyState === "live" && !evt.track.__isDummy) {
            onTrackActive();
          }
        }
      });
    }

    call.on("close", () => {
      if (this.mediaCalls.get(peerId) === call) this.endCallWithPeer(peerId);
    });

    call.on("error", (err) => {
      console.warn("[LiraSpaceClient] Erro na chamada com par:", peerId, err);
      if (this.mediaCalls.get(peerId) === call) this.endCallWithPeer(peerId);
    });
  }

  handleIncomingCall(call) {
    const peerId = call.peer;
    const player = this.remotePlayers.get(peerId);
    if (!this.isCallActive || !this.localStream || !player ||
        !sameLocation(voiceLocation(player), voiceLocation(this))) {
      try { call.close(); } catch {}
      return;
    }

    if (call.metadata?.kind === "live-voice") {
      this.handleIncomingLiveVoiceCall(call);
      return;
    }

    const existing = this.mediaCalls.get(peerId);
    if (existing) {
      const prevDir = existing.__dir;
      const resolution = resolveCallGlare(this.peerId, peerId, prevDir);
      if (resolution === "drop-incoming") {
        try { call.close(); } catch {}
        return;
      }
      try { existing.close(); } catch {}
      this.mediaCalls.delete(peerId);
    }

    call.__dir = "in";
    try {
      const streamToSend = this.buildOutboundStream();
      call.answer(streamToSend);
      this.setupCall(call, peerId);
    } catch (err) {
      console.warn("[LiraSpaceClient] Falha ao responder chamada:", peerId, err);
    }
  }

  endCallWithPeer(peerId) {
    const call = this.mediaCalls.get(peerId);
    if (call) {
      this.mediaCalls.delete(peerId);
      try { call.close(); } catch {}
      this.remoteAudioTracks.delete(peerId);
      this.onRemoteEnd?.(peerId);
    }
    const voiceCall = this.liveVoiceCalls.get(peerId);
    if (voiceCall) {
      this.liveVoiceCalls.delete(peerId);
      this.remoteAudioTracks.delete(peerId + "-voice");
      try { voiceCall.close(); } catch {}
      if (!call) this.onRemoteEnd?.(peerId);
    }
    this.remoteVideoStreams.delete(peerId);
    this.onRemoteVideoEnd?.(peerId);
    this.notifySnapshot();
  }

  notifySnapshot() {
    const members = [];
    members.push({
      id: this.peerId || "local",
      name: `${this.nickname} (você)`,
      zoneId: this.currentZoneId,
      channelCode: this.selectedChannelCode,
    });
    for (const [id, player] of this.remotePlayers) {
      const channel = this.channelFor(player);
      members.push({
        id,
        name: player.name || "Participante",
        zoneId: player.currentZoneId,
        channelCode: channel ? channel.code : "corredor",
      });
    }

    const callMembers = [];
    if (this.isCallActive) {
      callMembers.push({
        id: this.peerId,
        name: this.nickname,
        channel: this.selectedChannelCode,
      });
      for (const [peerId] of this.mediaCalls) {
        const p = this.remotePlayers.get(peerId);
        callMembers.push({
          id: peerId,
          name: p?.name || peerId,
          channel: this.selectedChannelCode,
        });
      }
    }

    this.onSnapshot({
      spaceName: this.spaceName,
      roomCode: this.roomCode,
      channels: this.channels,
      selectedChannelCode: this.selectedChannelCode,
      members,
      callMembers,
      connected: this.connected,
      isCallActive: this.isCallActive,
    });
  }

  disconnect() {
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    this.endCall();
    if (this.hostConn) {
      try { this.hostConn.close(); } catch {}
      this.hostConn = null;
    }
    if (this.peer) {
      try { this.peer.destroy(); } catch {}
      this.peer = null;
    }
    this.connected = false;
  }
}
