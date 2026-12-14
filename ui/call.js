import { CallPeer, captureMicrophone, filterMicrophone } from "./rtc.js";
import { audioDefaults, CallAudio } from "./audio.js";

const byId = (id) => document.getElementById(id);
const stop = (stream) => stream?.getTracks().forEach((track) => track.stop());

async function request(call, action, fields = {}, keepalive = false) {
  const response = await fetch("/api/call", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ group: call.group, session: call.session, action, ...fields }),
    keepalive,
    signal: keepalive ? undefined : AbortSignal.timeout(4000),
  });
  if (!response.ok) {
    const error = new Error((await response.json().catch(() => null))?.error ?? "O nó local não respondeu.");
    error.status = response.status;
    throw error;
  }
  return response.json();
}

export function createCall() {
  const enter = byId("call-enter");
  const microphone = byId("call-mic");
  const screen = byId("call-screen");
  const leave = byId("call-leave");
  const audioButton = byId("call-audio");
  const stage = byId("call-stage");
  const status = byId("call-status");
  let currentGroup;
  let currentChannel;
  let localId;
  let online = false;
  let active;
  let notice = "";
  let audioSettings = audioDefaults;
  let friendCalling = false;
  let liraClient;

  function render() {
    enter.hidden = Boolean(active);
    enter.disabled = !online || !currentGroup || !localId || !globalThis.RTCPeerConnection;
    leave.hidden = !active;
    microphone.hidden = !active;
    screen.hidden = !active;
    microphone.disabled = !active?.joined || Boolean(active?.openingMic);
    screen.disabled = !active?.joined || Boolean(active?.openingScreen) || !navigator.mediaDevices?.getDisplayMedia;
    microphone.textContent = active?.voice ? "Silenciar" : active?.raw ? "Ativar microfone" : "Abrir microfone";
    if (active?.raw && active.muted) microphone.textContent = "Ativar microfone";
    screen.textContent = active?.display ? "Parar tela" : "Compartilhar tela";
    audioButton.hidden = !active || ![...active.peers.values()].some((peer) => peer.blocked || peer.screenBlocked);

    const direct = currentGroup?.startsWith("dm/");
    enter.textContent = direct ? (friendCalling ? "Atender chamada privada" : "Iniciar chamada privada") : "Entrar na chamada";
    byId("call-bar").setAttribute("aria-label", direct ? "Chamada privada" : "Chamada do grupo");
    let text = notice || (direct ? (friendCalling ? "Seu amigo está chamando" : "Chamada de voz privada") : "Chamada de voz do grupo");
    if (active) {
      const connected = [...active.peers.values()].filter(({ state }) => state === "connected").length;
      const voice = active.openingMic ? "Preparando microfone…" : active.noise;
      const peers = active.peers.size === 0
        ? "Aguardando participantes"
        : [connected, " de ", active.peers.size, " conectados"].join("");
      const display = active.display
        ? (screenAudio(active) ? "Tela com áudio" : "Tela sem áudio")
        : "";
      text = !active.joined ? "Entrando na chamada…" : [peers, voice, display, notice].filter(Boolean).join(" · ");
    }
    if (status.textContent !== text) status.textContent = text;
    stage.hidden = !stage.childElementCount;
  }

  function stopCall(reason = "") {
    const call = active;
    active = undefined;
    notice = reason;
    if (call) {
      call.abort.abort();
      clearTimeout(call.timer);
      call.filter?.dispose();
      stop(call.raw);
      stop(call.display);
      for (const peer of call.peers.values()) removePeer(call, peer);
      if (call.joined && !reason) {
        call.audio.tone(false);
        setTimeout(() => call.audio.close(), 230);
      } else call.audio.close();
      call.preview?.remove();
      if (liraClient) {
        try {
          liraClient.setScreenStream(null);
          liraClient.endCall();
        } catch {}
      } else {
        void request(call, "leave", {}, true).catch(() => {});
      }
    }
    render();
  }

  async function openMic(call) {
    if (call.openingMic || call.raw) return;
    call.openingMic = true;
    notice = "";
    render();
    try {
      const settings = audioSettings;
      const raw = await captureMicrophone(settings);
      if (active !== call) {
        stop(raw);
        return;
      }
      call.raw = raw;
      const track = raw.getAudioTracks()[0];
      call.voice = call.audio.setMicrophone(track);
      track.enabled = !call.muted;
      call.noise = track.getSettings().noiseSuppression ? "Filtro do navegador" : "Sem filtro de ruído";
      track.addEventListener("ended", () => {
        if (active !== call) return;
        call.filter?.dispose();
        call.filter = undefined;
        call.raw = undefined;
        call.voice = call.audio.setMicrophone();
        call.noise = "Microfone desconectado";
        updateTracks(call);
      }, { once: true });
      if (settings.noise) try {
        const filter = await filterMicrophone(raw, (fallback) => {
          if (active !== call || call.raw !== raw) return;
          call.filter?.dispose();
          call.filter = undefined;
          call.voice = call.audio.setMicrophone(fallback);
          call.voice.enabled = !call.muted;
          call.noise = "RNNoise indisponível";
          updateTracks(call);
        }, call.abort.signal);
        if (active !== call || call.raw !== raw) {
          filter.dispose();
          return;
        }
        call.filter = filter;
        call.voice = call.audio.setMicrophone(filter.track);
        call.voice.enabled = !call.muted;
        call.noise = "RNNoise ativo";
        void track.applyConstraints({ noiseSuppression: false, echoCancellation: settings.echo, autoGainControl: true }).catch(() => {});
      } catch {
        // The capture stream already requested the browser's noise suppression.
      }
      if (active === call) updateTracks(call);
    } catch {
      if (active === call) call.noise = "Microfone indisponível · só ouvindo";
    } finally {
      call.openingMic = false;
      if (active === call) render();
    }
  }

  async function join() {
    if (enter.disabled || active) return;
    const call = {
      group: currentGroup, id: liraClient?.peerId || localId, session: crypto.randomUUID().replaceAll("-", ""),
      audio: new CallAudio(audioSettings), peers: new Map(), after: 0, errors: 0, abort: new AbortController(),
    };
    active = call;
    notice = "";
    void openMic(call);
    if (liraClient) {
      call.joined = true;
      call.audio.tone(true);
      render();
      const sendTrack = () => (call.voice ? new MediaStream([call.voice]) : call.raw);
      liraClient.startCall(
        sendTrack(),
        (peerId, remoteStream, track) => {
          if (active !== call) return;
          let peer = call.peers.get(peerId);
          if (!peer) {
            peer = { id: peerId, name: liraClient.remotePlayers.get(peerId)?.name || peerId, state: "connected", pending: [] };
            call.peers.set(peerId, peer);
          }
          peer.state = "connected";
          if (!peer.audio) {
            peer.audio = document.createElement("audio");
            peer.audio.autoplay = true;
            peer.audio.srcObject = new MediaStream([call.audio.attach(peer.audio, track)]);
            byId("call-media").append(peer.audio);
            tryAudio(call, peer);
          }
          render();
        },
        (peerId) => {
          if (active !== call) return;
          const peer = call.peers.get(peerId);
          if (peer) {
            call.audio.detach(peer.audio);
            peer.audio?.remove();
            peer.tile?.remove();
            call.peers.delete(peerId);
            render();
          }
        },
        (peerId, remoteStream, videoTrack) => {
          if (active !== call) return;
          let peer = call.peers.get(peerId);
          if (!peer) {
            peer = { id: peerId, name: liraClient.remotePlayers.get(peerId)?.name || peerId, state: "connected", pending: [] };
            call.peers.set(peerId, peer);
          }
          peer.videoTrack = videoTrack;
          peer.sharing = true;
          if (!peer.tile) {
            peer.tile = showVideo("Tela de " + peer.name, remoteStream || new MediaStream([videoTrack]));
          } else {
            const vid = peer.tile.querySelector("video");
            if (vid) vid.srcObject = remoteStream || new MediaStream([videoTrack]);
          }
          render();
        },
        (peerId) => {
          if (active !== call) return;
          const peer = call.peers.get(peerId);
          if (peer) {
            peer.sharing = false;
            peer.videoTrack = undefined;
            peer.tile?.remove();
            peer.tile = undefined;
            render();
          }
        }
      );
      if (call.display) {
        liraClient.setScreenStream(call.display);
      }
      return;
    }
    try {
      const view = await request(call, "join", { channel: currentChannel });
      if (active !== call) {
        void request(call, "leave", {}, true).catch(() => {});
        return;
      }
      call.joined = true;
      call.audio.tone(true);
      applyView(call, view);
      void poll(call);
    } catch (error) {
      if (active === call) stopCall(error.message);
    }
  }

  function updateTracks(call) {
    if (liraClient && active === call) {
      const stream = call.voice ? new MediaStream([call.voice]) : call.raw;
      if (stream) {
        liraClient.localStream = stream;
        liraClient.checkZoneCalls();
      }
      if (call.display) {
        liraClient.setScreenStream(call.display);
      } else {
        liraClient.setScreenStream(null);
      }
      render();
      return;
    }
    for (const peer of call.peers.values()) {
      void peer.rtc?.updateTracks().catch(() => {
        if (active !== call) return;
        notice = "Não foi possível atualizar a mídia de um participante.";
        render();
      });
    }
    render();
  }

  function screenAudio(call) {
    return call.display?.getAudioTracks().find((track) => track.readyState === "live");
  }

  function showVideo(label, stream) {
    const tile = document.createElement("figure");
    const caption = document.createElement("figcaption");
    const video = document.createElement("video");
    tile.className = "screen-tile";
    caption.textContent = label;
    video.autoplay = true;
    video.playsInline = true;
    video.controls = true;
    video.setAttribute("aria-label", label);
    video.muted = true;
    video.srcObject = stream;
    tile.append(caption, video);
    stage.append(tile);
    return tile;
  }

  function stopScreen(call) {
    stop(call.display);
    call.display = undefined;
    call.preview?.remove();
    call.preview = undefined;
    if (liraClient && active === call) {
      liraClient.setScreenStream(null);
    }
    updateTracks(call);
  }

  async function toggleScreen() {
    const call = active;
    if (!call?.joined || call.openingScreen) return;
    notice = "";
    if (call.display) {
      stopScreen(call);
      return;
    }
    call.openingScreen = true;
    render();
    try {
      const display = await navigator.mediaDevices.getDisplayMedia({
        video: { frameRate: { ideal: 15, max: 30 } },
        audio: { restrictOwnAudio: true },
        systemAudio: "include",
      });
      if (active !== call) {
        stop(display);
        return;
      }
      call.display = display;
      call.preview = showVideo("Sua tela", display);
      screenAudio(call)?.addEventListener("ended", () => {
        if (active === call && call.display === display) updateTracks(call);
      }, { once: true });
      display.getVideoTracks()[0].addEventListener("ended", () => {
        if (active === call && call.display === display) stopScreen(call);
      }, { once: true });
      updateTracks(call);
    } catch {
      if (active === call) notice = "Compartilhamento de tela não iniciado.";
    } finally {
      call.openingScreen = false;
      if (active === call) render();
    }
  }

  function tryAudio(call, peer) {
    if (!peer.audio) return;
    call.audio.resume();
    void peer.audio.play().then(() => {
      peer.blocked = false;
      render();
    }).catch(() => {
      peer.blocked = true;
      render();
    });
  }

  function playScreenAudio(call, peer) {
    call.audio.resume();
    const video = peer.tile?.querySelector("video");
    if (!video?.srcObject.getAudioTracks().length) return;
    video.muted = false;
    void video.play().then(() => {
      if (!video.isConnected || video.muted) return;
      peer.screenBlocked = false;
      render();
    }).catch(() => {
      if (!video.isConnected || video.muted) return;
      video.muted = true;
      peer.screenBlocked = true;
      void video.play().catch(() => {});
      render();
    });
  }

  function syncVideo(call, peer) {
    if (!peer.sharing) {
      call.audio.detach(peer.tile?.querySelector("video"));
      peer.screenSource = undefined;
      peer.tile?.remove();
      peer.tile = undefined;
      peer.screenBlocked = false;
      return;
    }
    if (!peer.videoTrack) return;
    peer.tile ??= showVideo("Tela de " + peer.name, new MediaStream([peer.videoTrack]));

    const video = peer.tile.querySelector("video");
    const stream = video.srcObject;
    const nextAudio = peer.screenAudioTrack;
    const currentAudio = stream.getAudioTracks()[0];
    const audibleTrack = peer.screen_audio && nextAudio?.readyState === "live" && !nextAudio.muted
      ? nextAudio : undefined;
    if (peer.screenSource === audibleTrack) return;
    peer.screenSource = audibleTrack;
    call.audio.detach(video);
    if (currentAudio) stream.removeTrack(currentAudio);
    if (audibleTrack) {
      stream.addTrack(call.audio.attach(video, audibleTrack));
      playScreenAudio(call, peer);
    } else {
      video.muted = true;
      peer.screenBlocked = false;
    }
  }

  function removePeer(call, peer) {
    call.audio.detach(peer.audio);
    call.audio.detach(peer.tile?.querySelector("video"));
    peer.rtc?.close?.();
    peer.audio?.remove();
    peer.tile?.remove();
  }

  function makePeer(call, participant) {
    const peer = { ...participant, state: "new", pending: [] };
    peer.rtc = new CallPeer({
      initiator: call.id < peer.id,
      tracks: () => ({
        voice: call.voice,
        screenVideo: call.display?.getVideoTracks()[0],
        screenAudio: screenAudio(call),
      }),
      send: (description) => request(call, "signal", { to: peer.id, to_session: peer.session, description }),
      onTrack(role, track) {
        const isCurrent = () => active === call && call.peers.get(peer.id) === peer;
        if (!isCurrent()) return;
        if (role === "screenVideo") {
          peer.videoTrack = track;
          syncVideo(call, peer);
        } else if (role === "screenAudio") {
          peer.screenAudioTrack = track;
          const update = () => {
            if (!isCurrent() || peer.screenAudioTrack !== track) return;
            syncVideo(call, peer);
            render();
          };
          for (const event of ["mute", "unmute", "ended"]) track.addEventListener(event, update);
          syncVideo(call, peer);
        } else {
          call.audio.detach(peer.audio);
          peer.audio?.remove();
          peer.audio = document.createElement("audio");
          peer.audio.autoplay = true;
          peer.audio.srcObject = new MediaStream([call.audio.attach(peer.audio, track)]);
          byId("call-media").append(peer.audio);
          tryAudio(call, peer);
        }
        render();
      },
      onState(state) {
        peer.state = state;
        if (active === call) render();
      },
    });
    return peer;
  }

  function applyView(call, view) {
    const present = new Map(view.peers.map((peer) => [peer.id, peer]));
    for (const [id, peer] of call.peers) {
      if (present.get(id)?.session !== peer.session) {
        removePeer(call, peer);
        call.peers.delete(id);
      }
    }
    for (const participant of present.values()) {
      if (!call.peers.has(participant.id)) call.peers.set(participant.id, makePeer(call, participant));
      const peer = call.peers.get(participant.id);
      peer.sharing = participant.sharing;
      peer.screen_audio = participant.screen_audio;
      syncVideo(call, peer);
    }
    for (const signal of view.signals) {
      call.after = Math.max(call.after, signal.sequence);
      const peer = call.peers.get(signal.from);
      if (peer?.session === signal.session) {
        if (peer.pending.length >= 8) peer.pending.shift();
        peer.pending.push(signal.description);
      }
    }
    for (const peer of call.peers.values()) {
      if (peer.busy) continue;
      peer.busy = true;
      void peer.rtc.step(peer.pending.splice(0)).catch(() => {
        // The offerer retries signaling on the next ticks.
      }).finally(() => { peer.busy = false; });
    }
    render();
  }

  async function poll(call) {
    try {
      const view = await request(call, "sync", {
        sharing: Boolean(call.display), screen_audio: Boolean(screenAudio(call)), after: call.after,
      });
      if (active !== call) return;
      call.errors = 0;
      applyView(call, view);
    } catch (error) {
      if (active !== call) return;
      call.errors += 1;
      if (error.status === 410 || error.status === 404 || call.errors >= 3) {
        stopCall("Conexão com a chamada encerrada. Entre novamente.");
        return;
      }
    }
    call.timer = setTimeout(() => void poll(call), 450);
  }

  enter.addEventListener("click", () => void join());
  leave.addEventListener("click", () => stopCall());
  screen.addEventListener("click", () => void toggleScreen());
  audioButton.addEventListener("click", () => {
    const call = active;
    call?.peers.forEach((peer) => {
      if (peer.blocked) tryAudio(call, peer);
      if (peer.screenBlocked) playScreenAudio(call, peer);
    });
  });
  microphone.addEventListener("click", () => {
    const call = active;
    if (!call?.joined || call.openingMic) return;
    if (!call.raw) {
      void openMic(call);
      return;
    }
    call.muted = !call.muted;
    for (const track of call.raw.getAudioTracks()) track.enabled = !call.muted;
    if (call.voice) call.voice.enabled = !call.muted;
    if (liraClient) liraClient.updateMicrophone(!call.muted);
    render();
  });
  window.addEventListener("pagehide", () => stopCall());

  return {
    setAudio(settings) {
      audioSettings = { ...audioDefaults, ...settings };
      active?.audio.setSettings(audioSettings);
    },
    setLiraClient(client) {
      if (liraClient !== client && active) stopCall();
      liraClient = client;
    },
    setGroup(group, id, connected, channel, incoming = false) {
      const targetId = liraClient?.peerId || id;
      if (active && (active.group !== group || (targetId && active.id !== targetId))) stopCall();
      if (currentGroup !== group) notice = "";
      currentGroup = group;
      friendCalling = incoming;
      currentChannel = channel;
      localId = targetId;
      online = connected;
      render();
    },
  };
}

