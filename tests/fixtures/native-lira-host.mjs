import { spawn } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(__dirname, "..", "..");
const peerJsSource = fs.readFileSync(path.join(root, "ui", "assets", "peerjs.min.js"), "utf8");
const eventLogPath = process.argv[2] || "";

function appendLog(entry) {
  if (!eventLogPath) return;
  fs.appendFileSync(eventLogPath, JSON.stringify(entry) + "\n", "utf8");
}

function findBrowser() {
  const candidates = [
    process.env.LIRA_TEST_BROWSER,
    "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe",
    "C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe",
    "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
  ].filter(Boolean);
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) return candidate;
  }
  throw new Error("Nenhum navegador Chromium (Edge/Chrome) encontrado para o host PeerJS de teste.");
}

function sendWsText(socket, text) {
  if (socket.destroyed) return;
  const payload = Buffer.from(text, "utf8");
  let header;
  if (payload.length < 126) {
    header = Buffer.from([0x81, payload.length]);
  } else if (payload.length < 65536) {
    header = Buffer.alloc(4);
    header[0] = 0x81;
    header[1] = 126;
    header.writeUInt16BE(payload.length, 2);
  } else {
    header = Buffer.alloc(10);
    header[0] = 0x81;
    header[1] = 127;
    header.writeBigUInt64BE(BigInt(payload.length), 2);
  }
  socket.write(Buffer.concat([header, payload]));
}

const peers = new Map();

function attachWs(socket, peerId) {
  peers.set(peerId, socket);
  let buf = Buffer.alloc(0);
  sendWsText(socket, JSON.stringify({ type: "OPEN" }));
  socket.on("data", (chunk) => {
    buf = Buffer.concat([buf, chunk]);
    while (buf.length >= 2) {
      const opcode = buf[0] & 0x0f;
      const masked = (buf[1] & 0x80) !== 0;
      let len = buf[1] & 0x7f;
      let offset = 2;
      if (len === 126) {
        if (buf.length < 4) return;
        len = buf.readUInt16BE(2);
        offset = 4;
      } else if (len === 127) {
        if (buf.length < 10) return;
        len = Number(buf.readBigUInt64BE(2));
        offset = 10;
      }
      const maskLen = masked ? 4 : 0;
      if (buf.length < offset + maskLen + len) return;
      let payload = buf.subarray(offset + maskLen, offset + maskLen + len);
      if (masked) {
        const mask = buf.subarray(offset, offset + 4);
        const unmasked = Buffer.alloc(len);
        for (let i = 0; i < len; i++) unmasked[i] = payload[i] ^ mask[i & 3];
        payload = unmasked;
      }
      buf = buf.subarray(offset + maskLen + len);
      if (opcode === 0x8) {
        socket.end();
        return;
      }
      if (opcode === 0x9) {
        socket.write(Buffer.concat([Buffer.from([0x8a, payload.length]), payload]));
        continue;
      }
      if (opcode === 0x1) {
        try {
          const msg = JSON.parse(payload.toString("utf8"));
          if (msg.type === "HEARTBEAT") continue;
          if (msg.dst) {
            const target = peers.get(msg.dst);
            if (target) {
              sendWsText(target, JSON.stringify({ ...msg, src: peerId }));
            } else {
              sendWsText(socket, JSON.stringify({ type: "EXPIRE", src: msg.dst, dst: peerId }));
            }
          }
        } catch {}
      }
    }
  });
  socket.on("close", () => {
    if (peers.get(peerId) === socket) peers.delete(peerId);
  });
}

const hostHtml = `<!doctype html>
<html>
<head><meta charset="utf-8"><title>Lira host [--muted]</title><script src="/peerjs.min.js"></script></head>
<body>
<script>
const post = (url, body) => fetch(url, {
  method: "POST",
  headers: { "content-type": "application/json" },
  body: JSON.stringify(body),
}).catch(() => {});

const b64u = (buf) => btoa(String.fromCharCode(...new Uint8Array(buf)))
  .replace(/\\+/g, "-").replace(/\\//g, "_").replace(/=+$/g, "");
const fromB64u = (str) => {
  const pad = str.replace(/-/g, "+").replace(/_/g, "/") + "===".slice((str.length + 3) % 4);
  const bin = atob(pad);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
};
const hex = (buf) => Array.from(new Uint8Array(buf), b => b.toString(16).padStart(2, "0")).join("");
const dtlsFp = (sdp) => {
  const m = String(sdp || "").match(/a=fingerprint:sha-256\\s+([0-9a-fA-F:]+)/i);
  return m ? "sha-256:" + m[1].trim().toLowerCase() : "";
};
const canonicalHandshake = (p) => [
  "lira-e2ee-hs-v1", p.v, p.phase, p.from, p.to, p.sessionNonce,
  p.peerNonce || "", p.identityPub, p.ephemeralPub,
  p.dtlsFingerprint || "", p.remoteDtlsFingerprint || "", p.timestamp,
].join("|");
const canonicalCallDtls = (from, p) => [
  "lira-e2ee-call-dtls-v1", from, p.to, p.connectionId, p.dtlsFingerprint, p.timestamp,
].join("|");
const utf8 = (s) => new TextEncoder().encode(s);
const hkdfBytes = async (ikm, salt, info, len) => {
  const key = await crypto.subtle.importKey("raw", ikm, "HKDF", false, ["deriveBits"]);
  const bits = await crypto.subtle.deriveBits(
    { name: "HKDF", hash: "SHA-256", salt, info: utf8(info) },
    key,
    len * 8
  );
  return new Uint8Array(bits);
};
const chainStep = async (chainKey, info) => {
  const out = await hkdfBytes(chainKey, new Uint8Array(0), info, 64);
  return { next: out.slice(0, 32), msgKey: out.slice(32, 64) };
};

(async () => {
  const port = Number(location.port);
  const hostPeerId = "lira-ROOM-s-0123456789abcdef0123456789abcdef-host";
  const identity = await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, true, ["sign", "verify"]);
  const identityRaw = await crypto.subtle.exportKey("raw", identity.publicKey);
  const identityPub = b64u(identityRaw);
  const hostKeyFp = hex(await crypto.subtle.digest("SHA-256", identityRaw));

  const signHandshake = async (payload) => {
    const data = new TextEncoder().encode(canonicalHandshake(payload));
    const sig = await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-256" }, identity.privateKey, data);
    return { ...payload, signature: b64u(sig) };
  };

  const peer = new Peer(hostPeerId, {
    host: "127.0.0.1",
    port,
    path: "/",
    secure: false,
    config: { iceServers: [] },
  });

  await new Promise((resolve, reject) => {
    peer.on("open", resolve);
    peer.on("error", reject);
  });

  peer.on("connection", (conn) => {
    post("/event", { event: "connection", peer: conn.peer, serialization: conn.serialization });
    conn.on("open", () => post("/event", { event: "conn_open", peer: conn.peer }));
    conn.on("close", () => post("/event", { event: "conn_close", peer: conn.peer }));
    conn.on("error", (err) => post("/event", { event: "conn_error", error: String(err) }));
    let ephPair = null;
    let ephPub = null;
    let guestIdentityKey = null;
    let recvChain = null;
    let recvSeq = 0;
    let sendChain = null;
    let sendSeq = 0;
    const offerDtlsByConn = new Map();
    const hostNonce = b64u(crypto.getRandomValues(new Uint8Array(16)));
    let mapSent = false;
    let liveEditSent = false;
    let mediaKey, mediaSalt, unmutedAt;
    let muted = true, sharing = false, liveSound = false;
    const calls = new Map();
    const mediaError = (err) => post("/event", { event: "MEDIA_ERROR", error: String(err) });

    // Inverse SFrame transform before Chromium's jitter buffer/decoder.
    async function decryptFrame(frame) {
      const data = new Uint8Array(frame.data);
      const prefix = data.slice(0, data.at(-3));
      let tail = data.subarray(prefix.length, -2);
      if (data.at(-1) === 0x48) {
        const raw = new Uint8Array(tail.length);
        let size = 0, zeros = 0;
        for (const byte of tail) {
          if (zeros === 2 && byte === 3) { zeros = 0; continue; }
          raw[size++] = byte;
          zeros = byte === 0 ? zeros + 1 : 0;
        }
        tail = raw.subarray(0, size);
      }
      const counter = tail.slice(-6, -2);
      const iv = mediaSalt.slice();
      for (let i = 0; i < 4; i++) iv[i + 8] ^= counter[i];
      const additionalData = new Uint8Array([...prefix, tail.at(-2), ...counter, prefix.length]);
      const body = await crypto.subtle.decrypt(
        { name: "AES-GCM", iv, additionalData }, mediaKey, tail.subarray(0, -6)
      );
      const plain = new Uint8Array(prefix.length + body.byteLength);
      plain.set(prefix);
      plain.set(new Uint8Array(body), prefix.length);
      frame.data = plain.buffer;
    }

    async function answerMedia(p) {
      const pc = new RTCPeerConnection({ iceServers: [], encodedInsertableStreams: true });
      calls.set(p.connectionId, pc);
      pc.onconnectionstatechange = () => post("/event", { event: "MEDIA_STATE", state: pc.connectionState });
      pc.oniceconnectionstatechange = () => post("/event", { event: "ICE", state: pc.iceConnectionState });
      const signal = (type, payload) => conn.send({ __liraSignal: 1, message: {
        type, src: hostPeerId, dst: conn.peer,
        payload: { type: "media", connectionId: p.connectionId, ...payload },
      } });
      pc.onicecandidate = ({ candidate }) => {
        if (candidate) signal("CANDIDATE", { candidate: candidate.toJSON() });
      };
      pc.ontrack = ({ receiver, track }) => {
        const { readable, writable } = receiver.createEncodedStreams();
        let first = true;
        let decoder;
        if (track.kind === "audio" && p.metadata.kind === "main") {
          decoder = new AudioDecoder({
            error: mediaError,
            output(pcm) {
              const samples = new Float32Array(pcm.numberOfFrames);
              pcm.copyTo(samples, { planeIndex: 0, format: "f32-planar" });
              pcm.close();
              const rms = Math.sqrt(samples.reduce((sum, x) => sum + x * x, 0) / samples.length);
              if (muted && sharing && !liveSound && rms > 0.03) {
                liveSound = true;
                post("/event", { event: "SCREEN_AUDIO", rms });
              } else if (muted && !sharing && liveSound && rms < 0.01) {
                liveSound = false;
                post("/event", { event: "SILENCE", rms });
              }
              if (unmutedAt && rms > 0.03) {
                post("/event", { event: "VOICE", rms, delayMs: performance.now() - unmutedAt });
                unmutedAt = null;
              }
            },
          });
          decoder.configure({ codec: "opus", sampleRate: 48000, numberOfChannels: 1 });
          track.onended = () => decoder.close();
        }
        readable.pipeThrough(new TransformStream({ transform: async (frame, output) => {
          await decryptFrame(frame);
          if (decoder) decoder.decode(new EncodedAudioChunk({
            type: "key", timestamp: Math.round(performance.now() * 1000), data: frame.data,
          }));
          output.enqueue(frame);
          if (first) {
            first = false;
            post("/event", { event: "TRACK", kind: track.kind, call: p.metadata.kind });
          }
        } }))
          .pipeTo(writable).catch(mediaError);
        if (track.kind === "video") {
          const video = document.createElement("video");
          video.muted = true;
          video.onerror = () => mediaError(video.error.message);
          video.srcObject = new MediaStream([track]);
          document.body.append(video);
          video.play().catch(mediaError);
          // Headless Chromium can decode frames without a compositor callback.
          const check = setInterval(async () => {
            for (const stat of (await receiver.getStats()).values()) {
              if (stat.type === "inbound-rtp" && stat.framesDecoded >= 3 && video.videoWidth) {
                clearInterval(check);
                post("/event", {
                  event: "VIDEO", width: video.videoWidth, height: video.videoHeight,
                  frames: stat.framesDecoded,
                });
              }
            }
          }, 200);
          track.onended = () => clearInterval(check);
        }
      };
      await pc.setRemoteDescription(p.sdp);
      // Like Lira, negotiate bidirectional audio, with no physical input.
      pc.getTransceivers().find(t => t.receiver.track.kind === "audio").direction = "sendrecv";
      await pc.setLocalDescription(await pc.createAnswer());
      signal("ANSWER", { sdp: pc.localDescription.toJSON() });
      post("/event", { event: "ANSWER", codecs: pc.localDescription.sdp.split("\\r\\n").filter(l => l.startsWith("m=")) });
    }

    const ensureEph = async () => {
      if (!ephPub) {
        ephPair = await crypto.subtle.generateKey({ name: "ECDH", namedCurve: "P-256" }, true, ["deriveBits"]);
        ephPub = b64u(await crypto.subtle.exportKey("raw", ephPair.publicKey));
      }
      return ephPub;
    };

    const sendRoomState = () => {
      if (mapSent) return;
      mapSent = true;
      const floors = Array.from({ length: 40 }, () => Array.from({ length: 68 }, () => "wood_parquet"));
      const walls = Array.from({ length: 40 }, () => Array.from({ length: 68 }, () => null));
      conn.send({
        type: "MAP_SYNC",
        senderId: hostPeerId,
        timestamp: Date.now(),
        payload: {
          mapData: {
            id: "empty_workspace",
            name: "Espaço Teste",
            width: 68,
            height: 40,
            tileSize: 32,
            spawnPoint: { x: 34, y: 20 },
            floors,
            walls,
            zones: [
              { id: "zone-private", name: "Nova Sala Privada", color: "#4c6ef5", x: 10, y: 10, width: 10, height: 8, isLocked: false },
              { id: "zone-locked", name: "Cofre", color: "#ff0000", x: 2, y: 2, width: 5, height: 5, isLocked: true },
            ],
            furniture: [
              { id: "furn-a", defId: "lira_house_village_red_v1", x: 25, y: 12, houseName: "Casa da Vila" },
            ],
            houseInteriors: {
              "furn-a": {
                name: "Casa da Vila",
                width: 14,
                height: 11,
                floors: [["wood_parquet"]],
                walls: [[null]],
                zones: [
                  { id: "studio", name: "Estúdio", color: "#22c55e", x: 2, y: 2, width: 5, height: 5, isLocked: false },
                ],
              },
            },
          },
        },
      });
      conn.send({
        type: "PLAYER_JOIN",
        senderId: hostPeerId,
        timestamp: Date.now(),
        payload: {
          player: {
            id: hostPeerId,
            name: "Host",
            gameId: "u-hostfriend0000000001",
            x: 26,
            y: 13,
            currentHouseId: "furn-a",
            currentZoneId: "house-zone-furn-a",
            identityKey: identityPub,
            e2eeVersion: 2,
            appVersion: "1.1.218",
          },
        },
      });
      conn.send({
        type: "CHANNELS_SYNC",
        senderId: hostPeerId,
        timestamp: Date.now(),
        payload: { channels: [{ id: "general", name: "geral" }] },
      });
    };

    conn.on("data", async (msg) => {
      if (msg?.type) post("/event", { event: "data", type: msg?.type || null, keys: msg && typeof msg === "object" ? Object.keys(msg) : [] });
      if (!msg || typeof msg !== "object") return;
      if (msg.__liraSignal === 1 && msg.message?.type === "CANDIDATE") {
        const { connectionId, candidate } = msg.message.payload;
        calls.get(connectionId)?.addIceCandidate(candidate).catch(mediaError);
        return;
      }
      if (msg.__liraSignal === 1 && msg.message?.type === "OFFER") {
        const p = msg.message.payload || {};
        answerMedia(p).catch(mediaError);
        const offerFp = dtlsFp(p.sdp?.sdp);
        if (p.connectionId && offerFp) offerDtlsByConn.set(p.connectionId, offerFp);
        post("/event", {
          event: "MEDIA_OFFER",
          connectionId: p.connectionId || null,
          e2eeMedia: Boolean(p.metadata?.e2eeMedia),
          dtlsFingerprint: offerFp || null,
        });
        return;
      }
      if (msg.type === "E2EE_CALL_SIGNAL" && msg.payload) {
        const p = msg.payload;
        let signatureValid = false;
        if (guestIdentityKey && p.signature) {
          try {
            const canonical = new TextEncoder().encode(canonicalCallDtls(msg.senderId, p));
            signatureValid = await crypto.subtle.verify(
              { name: "ECDSA", hash: "SHA-256" },
              guestIdentityKey,
              fromB64u(p.signature),
              canonical
            );
          } catch {}
        }
        const expectedFp = offerDtlsByConn.get(p.connectionId) || "";
        post("/event", {
          event: "E2EE_CALL_SIGNAL_VERIFIED",
          connectionId: p.connectionId || null,
          signatureValid,
          dtlsMatch: Boolean(expectedFp && expectedFp === p.dtlsFingerprint),
        });
        return;
      }
      if (msg.type === "E2EE_HANDSHAKE" && msg.payload?.phase === "init") {
        if (msg.payload.identityPub) {
          try {
            guestIdentityKey = await crypto.subtle.importKey(
              "raw",
              fromB64u(msg.payload.identityPub),
              { name: "ECDSA", namedCurve: "P-256" },
              false,
              ["verify"]
            );
          } catch {}
        }
        const ep = await ensureEph();
        const pc = conn.peerConnection;
        const localFp = dtlsFp(pc?.localDescription?.sdp);
        const remoteFp = dtlsFp(pc?.remoteDescription?.sdp);
        const ack = await signHandshake({
          v: 1,
          phase: "ack",
          from: hostPeerId,
          to: msg.payload.from,
          sessionNonce: hostNonce,
          peerNonce: msg.payload.sessionNonce,
          identityPub,
          ephemeralPub: ep,
          dtlsFingerprint: localFp,
          remoteDtlsFingerprint: remoteFp,
          timestamp: Date.now(),
        });
        conn.send({ type: "E2EE_HANDSHAKE", senderId: hostPeerId, payload: ack, timestamp: Date.now() });
        try {
          const guestRaw = fromB64u(msg.payload.identityPub);
          const guestFp = hex(await crypto.subtle.digest("SHA-256", guestRaw));
          const guestEphKey = await crypto.subtle.importKey(
            "raw",
            fromB64u(msg.payload.ephemeralPub),
            { name: "ECDH", namedCurve: "P-256" },
            false,
            []
          );
          const shared = new Uint8Array(await crypto.subtle.deriveBits({ name: "ECDH", public: guestEphKey }, ephPair.privateKey, 256));
          const hostIsLow = hostKeyFp < guestFp;
          const lowFp = hostIsLow ? hostKeyFp : guestFp;
          const highFp = hostIsLow ? guestFp : hostKeyFp;
          const lowEph = hostIsLow ? ep : msg.payload.ephemeralPub;
          const highEph = hostIsLow ? msg.payload.ephemeralPub : ep;
          const lowNonce = hostIsLow ? hostNonce : msg.payload.sessionNonce;
          const highNonce = hostIsLow ? msg.payload.sessionNonce : hostNonce;
          const dtlsPart = [localFp, remoteFp].filter(Boolean).sort().join("|");
          const transcriptBuf = await crypto.subtle.digest(
            "SHA-256",
            utf8(["lira-e2ee-v1", lowFp, highFp, lowEph, highEph, lowNonce, highNonce, dtlsPart].join("|"))
          );
          const transcript = new Uint8Array(transcriptBuf);
          const root = await hkdfBytes(shared, transcript, "lira-e2ee-v1-root", 32);
          const media = await hkdfBytes(root, utf8("lira-sframe-v1|" + conn.peer + "|" + hostPeerId + "|0"),
            "lira-sframe-key-salt", 44);
          mediaKey = await crypto.subtle.importKey("raw", media.slice(0, 32), "AES-GCM", false, ["decrypt"]);
          mediaSalt = media.slice(32);
          const l2h = await hkdfBytes(root, transcript, "lira-e2ee-v1-l2h", 32);
          const h2l = await hkdfBytes(root, transcript, "lira-e2ee-v1-h2l", 32);
          sendChain = hostIsLow ? l2h : h2l;
          recvChain = hostIsLow ? h2l : l2h;
          sendSeq = 0;
          recvSeq = 0;
        } catch {}
        sendRoomState();
      } else if (msg.type === "E2EE_DIRECT_ENVELOPE" && msg.payload && recvChain) {
        try {
          const env = msg.payload;
          while (recvSeq < env.seq) {
            const step = await chainStep(recvChain, "lira-e2ee-v1-dm-chain");
            recvChain = step.next;
            recvSeq++;
          }
          const step = await chainStep(recvChain, "lira-e2ee-v1-dm-chain");
          recvChain = step.next;
          recvSeq++;
          const aesKey = await crypto.subtle.importKey("raw", step.msgKey, "AES-GCM", false, ["decrypt"]);
          const aad = utf8("lira-e2ee-v1-dm|" + env.senderId + "|" + env.recipientId + "|" + env.seq);
          const plainBuf = await crypto.subtle.decrypt(
            { name: "AES-GCM", iv: fromB64u(env.iv), additionalData: aad },
            aesKey,
            fromB64u(env.ciphertext)
          );
          const decoded = JSON.parse(new TextDecoder().decode(plainBuf));
          const dm = decoded?.message || {};
          post("/event", {
            event: "E2EE_DIRECT_DM",
            content: dm.content || null,
            hasFriendRequest: Boolean(dm.friendRequest),
            friendRequestTo: dm.friendRequest?.toUserId || null,
          });
          if (sendChain && dm.friendRequest) {
            const outStep = await chainStep(sendChain, "lira-e2ee-v1-dm-chain");
            sendChain = outStep.next;
            const outSeq = sendSeq++;
            const outKey = await crypto.subtle.importKey("raw", outStep.msgKey, "AES-GCM", false, ["encrypt"]);
            const iv = crypto.getRandomValues(new Uint8Array(12));
            const outAad = utf8("lira-e2ee-v1-dm|" + hostPeerId + "|" + env.senderId + "|" + outSeq);
            const replyBody = utf8(JSON.stringify({
              kind: "dm",
              message: {
                id: "dm-host-e2e-1",
                senderId: hostPeerId,
                senderName: "Host",
                channelId: "dm-" + dm.senderId,
                recipientId: dm.senderId,
                content: "oi do Host na sala",
                timestamp: Date.now(),
              },
            }));
            const ct = await crypto.subtle.encrypt(
              { name: "AES-GCM", iv, additionalData: outAad },
              outKey,
              replyBody
            );
            conn.send({
              type: "E2EE_DIRECT_ENVELOPE",
              senderId: hostPeerId,
              timestamp: Date.now(),
              payload: {
                version: 1,
                senderId: hostPeerId,
                recipientId: env.senderId,
                seq: outSeq,
                iv: b64u(iv),
                ciphertext: b64u(ct),
                kind: "dm",
              },
            });
          }
        } catch (err) {
          post("/event", { event: "E2EE_DIRECT_ERROR", error: String(err) });
        }
      } else if (msg.type === "PLAYER_UPDATE") {
        const player = msg.payload?.player || {};
        if (player.isMuted !== undefined) {
          muted = player.isMuted;
          unmutedAt = muted ? null : performance.now();
        }
        if (player.isScreenSharing !== undefined) sharing = player.isScreenSharing;
        post("/event", {
          event: "PLAYER_UPDATE",
          x: player.x ?? null,
          y: player.y ?? null,
          currentZoneId: player.currentZoneId ?? null,
          currentHouseId: player.currentHouseId ?? null,
        });
        if (player.currentZoneId === "zone-private" && !liveEditSent) {
          liveEditSent = true;
          conn.send({
            type: "MAP_EDIT",
            senderId: hostPeerId,
            timestamp: Date.now(),
            payload: {
              action: "add_zone",
              data: {
                zone: { id: "zone-live", name: "Sala Criada Ao Vivo", isLocked: false },
              },
            },
          });
        }
      }
    });
  });

  const invitePayload = JSON.stringify({
    version: 1,
    room: "ROOM",
    signaling: "public",
    hostPeerId,
    hostKeyFp,
  });
  const invite = "LIRA-ALL:" + b64u(new TextEncoder().encode(invitePayload));
  await post("/ready", { invite });
})().catch((err) => {
  post("/error", { message: String(err?.stack || err) });
});
</script>
</body>
</html>`;

let readyPrinted = false;
let port = 0;

const readBody = (req) =>
  new Promise((resolve) => {
    const chunks = [];
    req.on("data", (c) => chunks.push(c));
    req.on("end", () => resolve(Buffer.concat(chunks).toString("utf8")));
  });

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url || "/", "http://127.0.0.1");
  if (url.pathname === "/shutdown" && req.method === "POST") {
    res.writeHead(204);
    res.end();
    shutdown();
  } else if (url.pathname === "/host.html") {
    res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
    res.end(hostHtml);
  } else if (url.pathname === "/peerjs.min.js") {
    res.writeHead(200, { "content-type": "application/javascript; charset=utf-8" });
    res.end(peerJsSource);
  } else if (url.pathname === "/ready" && req.method === "POST") {
    const body = JSON.parse(await readBody(req));
    if (!readyPrinted) {
      readyPrinted = true;
      process.stdout.write(`READY ws://127.0.0.1:${port}/peerjs ${body.invite}\n`);
    }
    res.writeHead(204);
    res.end();
  } else if (url.pathname === "/event" && req.method === "POST") {
    appendLog(JSON.parse(await readBody(req)));
    res.writeHead(204);
    res.end();
  } else if (url.pathname === "/error" && req.method === "POST") {
    const body = JSON.parse(await readBody(req));
    process.stderr.write(`Host browser error: ${body.message}\n`);
    res.writeHead(204);
    res.end();
  } else {
    res.writeHead(404);
    res.end();
  }
});

server.on("upgrade", (req, socket) => {
  const key = req.headers["sec-websocket-key"];
  if (!key) {
    socket.destroy();
    return;
  }
  const accept = crypto
    .createHash("sha1")
    .update(key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11")
    .digest("base64");
  socket.write(
    "HTTP/1.1 101 Switching Protocols\r\n" +
      "Upgrade: websocket\r\n" +
      "Connection: Upgrade\r\n" +
      `Sec-WebSocket-Accept: ${accept}\r\n\r\n`
  );
  const url = new URL(req.url || "/", "http://127.0.0.1");
  const id = url.searchParams.get("id") || "unknown";
  attachWs(socket, id);
});

await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
port = server.address().port;

const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "lira-peerjs-host-"));
const browserBin = findBrowser();
const browser = spawn(
  browserBin,
  [
    "--headless=new",
    "--mute-audio",
    "--autoplay-policy=no-user-gesture-required",
    "--no-first-run",
    "--no-default-browser-check",
    `--user-data-dir=${userDataDir}`,
    `http://127.0.0.1:${port}/host.html`,
  ],
  { stdio: "ignore" }
);

const shutdown = () => {
  try { browser.kill(); } catch {}
  try { server.close(); } catch {}
  try { fs.rmSync(userDataDir, { recursive: true, force: true }); } catch {}
  process.exit(0);
};
process.on("SIGINT", shutdown);
process.on("SIGTERM", shutdown);
process.on("exit", () => {
  try { browser.kill(); } catch {}
});
