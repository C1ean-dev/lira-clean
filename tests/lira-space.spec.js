import { expect, test } from "@playwright/test";

function createLiraInviteToken({ room = "087CBBD7-48E7-47E4-ABD1-554505B1A968" } = {}) {
  const payload = {
    version: 1,
    room,
    signaling: "render",
    direct: {
      version: 1,
      kind: "offer",
      session: "session-lira-clean-test",
      room,
      host: `lira-${room}-host`,
      guest: `lira-${room}-peer-guest`,
      expiresAt: Date.now() + 3600_000,
      description: {
        type: "offer",
        sdp: "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n",
      },
    },
  };
  const json = JSON.stringify(payload);
  const bytes = new TextEncoder().encode(json);
  const binary = Array.from(bytes, (b) => String.fromCharCode(b)).join("");
  const base64 = btoa(binary).replace(/\+/g, "-").replace(/\//g, "_");
  return `https://lira-signaling.onrender.com/join#invite=LIRA-ALL:${base64}`;
}

test("[--muted] entra em chamadas do Lira em salas, casas e cômodos sem misturar participantes", async ({ page }) => {
  test.setTimeout(60_000);

  await page.addInitScript(() => {
    class MockDataConnection {
      constructor(peerId, targetId) {
        this.peer = targetId;
        this.open = false;
        this.handlers = new Map();

        setTimeout(() => {
          this.open = true;
          this._emit("open");
        }, 30);
      }

      on(event, handler) {
        if (!this.handlers.has(event)) this.handlers.set(event, []);
        this.handlers.get(event).push(handler);
      }

      _emit(event, data) {
        const list = this.handlers.get(event) || [];
        for (const fn of list) fn(data);
      }

      send(msg) {
        if (!msg) return;
        window.__liraMessages = window.__liraMessages || [];
        window.__liraMessages.push(msg);
        if (msg.type === "PLAYER_JOIN") {
          // Simulated host sends MAP_SYNC and existing remote player in cozinha
          setTimeout(() => {
            this._emit("data", {
              type: "MAP_SYNC",
              payload: {
                mapData: {
                  name: "Espaço Lira Teste",
                  zones: [
                    { id: "zone-cozinha", name: "cozinha", color: "#eab075" },
                    { id: "zone-sala", name: "Sala", color: "#56b6c2" },
                    { id: "zone-privada", name: "Nova Sala Privada", color: "#98c379" },
                  ],
                },
              },
            });

            this._emit("data", {
              type: "PLAYER_JOIN",
              payload: {
                player: {
                  id: "lira-087CBBD7-48E7-47E4-ABD1-554505B1A968-peer-remote",
                  name: "clean",
                  currentZoneId: "zone-cozinha",
                  isMuted: false,
                },
              },
            });
          }, 30);
        } else if (msg.type === "CHAT_MESSAGE") {
          const chat = msg.payload?.message;
          if (chat) {
            setTimeout(() => {
              this._emit("data", {
                type: "CHAT_MESSAGE",
                payload: {
                  message: {
                    id: "msg-echo-" + Date.now(),
                    senderId: "lira-087CBBD7-48E7-47E4-ABD1-554505B1A968-peer-remote",
                    senderName: "clean",
                    text: `Olá! Recebi: "${chat.text}"`,
                    channelId: chat.channelId,
                    timestamp: Date.now(),
                  },
                },
              });
            }, 50);
          }
        }
      }

      close() {
        this.open = false;
        this._emit("close");
      }
    }

    class MockMediaConnection {
      constructor(peerId, localStream) {
        this.peer = peerId;
        this.open = true;
        this.handlers = new Map();
        this.localStream = localStream;

        const videoTrack = localStream?.getVideoTracks?.()[0] || null;
        const audioTrack = localStream?.getAudioTracks?.()[0] || null;
        this.videoSender = {
          track: videoTrack,
          kind: "video",
          replaceTrack: async (track) => {
            this.videoSender.track = track;
            return Promise.resolve();
          },
        };
        this.audioSender = {
          track: audioTrack,
          kind: "audio",
          replaceTrack: async (track) => {
            this.audioSender.track = track;
            return Promise.resolve();
          },
        };
        this.peerConnection = {
          getSenders: () => [this.audioSender, this.videoSender],
          addEventListener: () => {},
          removeEventListener: () => {},
        };

        // Create an oscillator audio track + dummy video track (like real Lira)
        const ctx = new AudioContext();
        const dest = ctx.createMediaStreamDestination();
        const osc = ctx.createOscillator();
        const gain = ctx.createGain();
        gain.gain.value = 0.0001; // nearly silent, muted for test
        osc.connect(gain).connect(dest);
        osc.start();
        const dummyCanvas = document.createElement("canvas");
        dummyCanvas.width = 16;
        dummyCanvas.height = 16;
        const dummyCtx = dummyCanvas.getContext("2d");
        dummyCtx.fillStyle = "#0c0e14";
        dummyCtx.fillRect(0, 0, 16, 16);
        const dummyVideoTrack = dummyCanvas.captureStream(5).getVideoTracks()[0];
        this.remoteStream = new MediaStream([
          ...dest.stream.getAudioTracks(),
          ...(dummyVideoTrack ? [dummyVideoTrack] : []),
        ]);

        setTimeout(() => {
          this._emit("stream", this.remoteStream);
        }, 40);
      }

      on(event, handler) {
        if (!this.handlers.has(event)) this.handlers.set(event, []);
        this.handlers.get(event).push(handler);
      }

      _emit(event, data) {
        const list = this.handlers.get(event) || [];
        for (const fn of list) fn(data);
      }

      close() {
        this.open = false;
        this._emit("close");
      }
    }

    class MockPeer {
      constructor(id, options) {
        this.id = id || `mock-peer-${Math.random().toString(36).slice(2, 7)}`;
        this.options = options;
        this.destroyed = false;
        this.handlers = new Map();

        setTimeout(() => {
          this._emit("open", this.id);
        }, 20);
      }

      on(event, handler) {
        if (!this.handlers.has(event)) this.handlers.set(event, []);
        this.handlers.get(event).push(handler);
      }

      _emit(event, data) {
        const list = this.handlers.get(event) || [];
        for (const fn of list) fn(data);
      }

      connect(targetId) {
        const connection = new MockDataConnection(this.id, targetId);
        window.sendFromLira = (type, payload, senderId) => connection._emit("data", { type, payload, senderId });
        return connection;
      }

      call(targetId, stream, options) {
        window.__liraCalls = window.__liraCalls || [];
        window.__liraCalls.push({ targetId, stream, options });
        return new MockMediaConnection(targetId, stream);
      }

      destroy() {
        this.destroyed = true;
      }
    }

    Object.defineProperty(window, "Peer", {
      get: () => MockPeer,
      set: () => {},
      configurable: true,
    });

    if (!navigator.mediaDevices) navigator.mediaDevices = {};
    navigator.mediaDevices.getDisplayMedia = async () => {
      const canvas = document.createElement("canvas");
      canvas.width = 320;
      canvas.height = 240;
      const ctx = canvas.getContext("2d");
      ctx.fillStyle = "#336699";
      ctx.fillRect(0, 0, 320, 240);
      return canvas.captureStream(10);
    };
  });

  page.on("console", (msg) => console.log("[BROWSER]", msg.text()));
  await page.goto("/");
  await expect(page.getByText("Mika (você)", { exact: true })).toBeVisible({ timeout: 15_000 });

  // Open "Entrar com código" dialog
  await page.getByRole("button", { name: "Entrar com código" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog).toBeVisible();

  // Paste the Lira space invite URL into group-code
  const inviteUrl = createLiraInviteToken();
  const codeInput = page.locator("#group-code");
  await codeInput.fill(inviteUrl);

  // Submit dialog
  await dialog.getByRole("button", { name: "Entrar no grupo" }).click();
  await expect(dialog).toBeHidden();

  // Verify Lira Space appeared in the left navigation rail
  const spaceGroupCode = "lira:087cbbd7-48e7-47e4-abd1-554505b1a968";
  const spaceBubble = page.locator(`#groups button[data-group="${spaceGroupCode}"]`);
  await expect(spaceBubble).toBeVisible({ timeout: 10_000 });
  await expect(spaceBubble).toHaveAttribute("aria-current", "true");

  // Verify Space Title and Public Code
  await expect(page.locator("#active-group-name")).toHaveText("Espaço Lira Teste", { timeout: 10_000 });
  await expect(page.locator("#room-code")).toHaveText("087CBBD7-48E7-47E4-ABD1-554505B1A968");

  // Verify channels/structures derived from map zones
  const channelsList = page.locator("#channels");
  await expect(channelsList.locator('[data-channel="corredor"]')).toContainText("Corredor Geral");
  await expect(channelsList.locator('[data-channel="cozinha"]')).toContainText("cozinha");
  await expect(channelsList.locator('[data-channel="sala"]')).toContainText("Sala");
  await expect(channelsList.locator('[data-channel="nova-sala-privada"]')).toContainText("Nova Sala Privada");

  // Verify member list displays remote player from Lira with their current zone tag
  const membersList = page.locator("#members");
  await expect(membersList.getByText("Mika", { exact: false })).toBeVisible();
  await expect(membersList.getByText("clean [cozinha]", { exact: false })).toBeVisible({ timeout: 10_000 });

  // Switch to the "#cozinha" channel
  await channelsList.locator('[data-channel="cozinha"]').click();
  await expect(page.locator("#active-channel-name")).toHaveText("cozinha");
  await expect(page.locator("#draft")).toHaveAttribute("placeholder", "Mensagem em #cozinha");

  // Enter the voice call in "#cozinha"
  await page.getByRole("button", { name: "Entrar na chamada" }).click();
  await expect(page.getByRole("button", { name: "Sair da chamada" })).toBeVisible({ timeout: 5000 });
  await expect(page.locator("#call-status")).toContainText("conectados", { timeout: 10_000 });

  // Verify that the call roster in channels displays both Mika and clean under #cozinha
  const cozinhaRoster = channelsList.locator('[data-call-channel="cozinha"]');
  await expect(cozinhaRoster).toBeVisible({ timeout: 10_000 });
  await expect(cozinhaRoster.getByText("Mika", { exact: false })).toBeVisible();
  await expect(cozinhaRoster.getByText("clean", { exact: false })).toBeVisible();

  // Remote peer sent a dummy video track without an active live: live screen must NOT appear
  await expect(page.getByText("Tela de clean", { exact: true })).toHaveCount(0);

  // When remote peer announces a live (isScreenSharing: true), live screen appears;
  // when remote peer ends the live (isScreenSharing: false), live screen disappears.
  await page.evaluate(() => {
    window.sendFromLira("PLAYER_UPDATE", {
      player: {
        id: "lira-087CBBD7-48E7-47E4-ABD1-554505B1A968-peer-remote",
        isScreenSharing: true,
      },
    }, "lira-087CBBD7-48E7-47E4-ABD1-554505B1A968-peer-remote");
  });
  await expect(page.getByText("Tela de clean", { exact: true })).toBeVisible({ timeout: 5000 });
  await page.evaluate(() => {
    window.sendFromLira("PLAYER_UPDATE", {
      player: {
        id: "lira-087CBBD7-48E7-47E4-ABD1-554505B1A968-peer-remote",
        isScreenSharing: false,
      },
    }, "lira-087CBBD7-48E7-47E4-ABD1-554505B1A968-peer-remote");
  });
  await expect(page.getByText("Tela de clean", { exact: true })).toHaveCount(0);

  // Screen sharing: start screen share
  const screenButton = page.getByRole("button", { name: "Compartilhar tela" });
  await expect(screenButton).toBeVisible();
  await screenButton.click();

  // Expect button text changes to "Parar tela"
  await expect(page.getByRole("button", { name: "Parar tela" })).toBeVisible({ timeout: 5000 });

  // Expect preview tile with "Sua tela" to appear in #call-stage
  const screenTile = page.locator("#call-stage .screen-tile");
  await expect(screenTile).toBeVisible({ timeout: 5000 });
  await expect(screenTile.locator("figcaption")).toHaveText("Sua tela");

  // Verify PLAYER_UPDATE with isScreenSharing: true was sent to host
  const sentShareUpdate = await page.evaluate(() => {
    return (window.__liraMessages || []).some(
      (m) => m.type === "PLAYER_UPDATE" && m.payload?.player?.isScreenSharing === true
    );
  });
  expect(sentShareUpdate).toBe(true);

  // Stop screen share
  await page.getByRole("button", { name: "Parar tela" }).click();
  await expect(page.getByRole("button", { name: "Compartilhar tela" })).toBeVisible({ timeout: 5000 });
  await expect(screenTile).toHaveCount(0);

  // Verify PLAYER_UPDATE with isScreenSharing: false was sent to host
  const sentStopUpdate = await page.evaluate(() => {
    return (window.__liraMessages || []).some(
      (m) => m.type === "PLAYER_UPDATE" && m.payload?.player?.isScreenSharing === false
    );
  });
  expect(sentStopUpdate).toBe(true);

  // Send a message in #cozinha
  const draft = page.locator("#draft");
  await draft.fill("Olá turma da cozinha!");
  await draft.press("Enter");

  // Check that the sent message and the simulated remote response appear
  await expect(page.locator("#messages").getByText("Olá turma da cozinha!", { exact: true })).toBeVisible();
  await expect(page.locator("#messages").getByText('Olá! Recebi: "Olá turma da cozinha!"', { exact: true })).toBeVisible({ timeout: 10_000 });

  // Switch to "#sala"
  await channelsList.locator('[data-channel="sala"]').click();
  await expect(page.locator("#active-channel-name")).toHaveText("Sala");

  // Because "clean" is in cozinha, clean should not be in the call for sala
  const salaRoster = channelsList.locator('[data-call-channel="sala"]');
  await expect(cozinhaRoster.getByText("clean", { exact: false })).toHaveCount(0);
  await expect(salaRoster).toContainText("Mika");
  await expect(page.locator("#call-media audio")).toHaveCount(0);

  // Lira creates houses while the Clean user is already in a call.
  await page.evaluate(() => {
    window.sendFromLira("MAP_SYNC", { mapData: {
      zones: [{ id: "zone-sala", name: "Sala" }, { id: "house-zone-furn-b", name: "Casa" }],
      furniture: [{ id: "furn-a", houseName: "Casa Azul" }, { id: "chair" }],
      houseInteriors: {
        "furn-a": { name: "Casa", zones: [{ id: "music", name: "Estúdio" }] },
        "furn-b": { name: "Casa Verde", zones: [{ id: "music", name: "Estúdio" }] },
      },
    } });
    window.sendFromLira("PLAYER_UPDATE", { player: {
      currentHouseId: "furn-a", currentZoneId: "house-zone-furn-a",
    } }, window.__liraCalls[0].targetId);
    window.sendFromLira("PLAYER_JOIN", { player: {
      id: "other", name: "Nara", currentHouseId: "furn-b", currentZoneId: "music",
    } });
  });
  await expect(channelsList.getByRole("link")).toHaveCount(6);
  await expect(membersList).toContainText("clean [Casa Azul]");
  await expect(membersList).toContainText("Nara [Casa Verde · Estúdio]");
  await channelsList.getByRole("link", { name: "Casa Azul", exact: true }).click();
  await expect(page.locator("#active-channel-name")).toHaveText("Casa Azul");
  await expect(page.locator("#call-status")).toContainText("1 de 1 conectados");
  const lastPosition = () => page.evaluate(() => window.__liraMessages
    .filter((m) => m.type === "PLAYER_UPDATE" && "currentZoneId" in m.payload.player).at(-1).payload.player);
  expect(await lastPosition()).toMatchObject({ currentHouseId: "furn-a", currentZoneId: "house-zone-furn-a" });
  const audio = page.locator("#call-media audio");
  await expect(audio).toHaveCount(1);
  const signal = await audio.evaluate(async (element) => {
    const ctx = new AudioContext();
    try {
      const stream = element.srcObject;
      const analyser = ctx.createAnalyser();
      ctx.createMediaStreamSource(stream).connect(analyser);
      await ctx.resume();
      const samples = new Float32Array(analyser.fftSize);
      let peak = 0;
      for (let i = 0; i < 30 && !peak; i++) {
        await new Promise((resolve) => setTimeout(resolve, 50));
        analyser.getFloatTimeDomainData(samples);
        for (const sample of samples) peak = Math.max(peak, Math.abs(sample));
      }
      return { peak, tracks: stream.getAudioTracks().map((track) => track.readyState) };
    } finally { await ctx.close(); }
  });
  expect(signal.tracks).toEqual(["live"]);
  expect(signal.peak).toBeGreaterThan(0.00001);
  await page.evaluate(() => window.sendFromLira("PLAYER_UPDATE", { player: {
    id: window.__liraCalls[0].targetId, currentZoneId: "music",
  } }));
  await expect(audio).toHaveCount(0);
  await channelsList.getByRole("link", { name: "Casa Azul · Estúdio" }).click();
  await expect(page.locator("#call-status")).toContainText("1 de 1 conectados");
  const studio = channelsList.locator('[data-call-channel="casa-azul-estudio"]');
  await expect(studio).toContainText("clean");
  await expect(studio).not.toContainText("Nara");
  await channelsList.getByRole("link", { name: "Corredor Geral" }).click();
  expect(await lastPosition()).toMatchObject({ currentHouseId: null, currentZoneId: null });
  await expect(audio).toHaveCount(0);

  // A large MAP_SYNC may be missing. The roster still announces the house.
  await page.evaluate(() => window.sendFromLira("PLAYER_UPDATE", { player: {
    currentHouseId: "furn-c", currentZoneId: "house-zone-furn-c",
  } }, "other"));
  await expect(membersList).toContainText("Nara [Casa furn-c]");
  await channelsList.getByRole("link", { name: "Casa furn-c" }).click();
  await expect(page.locator("#call-status")).toContainText("1 de 1 conectados");
  await page.evaluate(() => window.sendFromLira("PLAYER_UPDATE", { player: {
    currentHouseId: null, currentZoneId: null,
  } }, "other"));
  await expect(membersList).toContainText("Nara [Corredor Geral]");
  await expect(page.locator("#active-channel-name")).toHaveText("Casa furn-c");
  await expect(audio).toHaveCount(0);

  // Leave call
  await page.getByRole("button", { name: "Sair da chamada" }).click();
  await expect(page.getByRole("button", { name: "Entrar na chamada" })).toBeVisible();
});
