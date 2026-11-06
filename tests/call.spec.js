import { spawn } from "node:child_process";
import { resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { expect, test } from "@playwright/test";
import AxeBuilder from "@axe-core/playwright";

const local = "http://127.0.0.1:14317";
const other = "http://127.0.0.1:14318";
const group = "chamada-teste";

test("[--muted] conecta dois nós com RNNoise e transmite o áudio da tela com o microfone silenciado", async ({ browser, page, request }) => {
  test.setTimeout(60_000);
  const created = await request.post("/api/groups", {
    headers: { origin: local }, data: { code: group, name: "Chamada teste" },
  });
  expect(created.ok()).toBeTruthy();
  const snapshot = await (await request.get("/api/room")).json();
  const address = snapshot.addresses.find((item) => item.startsWith("/ip4/127.0.0.1/"));
  expect(address).toBeTruthy();
  const executable = process.platform === "win32" ? "lira-clean.exe" : "lira-clean";
  const second = spawn(resolve("target", "debug", executable), [
    "--port", "14318", "--name", "Nara", "--room", group, "--no-discovery", "--peer", address,
  ], { stdio: "ignore", windowsHide: true });
  let context;
  try {
    await expect.poll(async () => {
      try { return (await request.get(other, { timeout: 1000 })).status(); } catch { return 0; }
    }).toBe(200);

    await page.addInitScript(() => {
      // The native picker is interactive. This substitutes only the selected capture source.
      let picks = 0;
      Object.defineProperty(navigator.mediaDevices, "getDisplayMedia", { value: async ({ audio }) => {
        if (!audio) throw new Error("A captura precisa solicitar áudio.");
        const withAudio = picks++ === 0;
        const canvas = document.createElement("canvas");
        canvas.width = 320;
        canvas.height = 180;
        const drawing = canvas.getContext("2d");
        drawing.fillStyle = "#eab075";
        drawing.fillRect(0, 0, canvas.width, canvas.height);
        const stream = canvas.captureStream(15);
        const frame = setInterval(() => drawing.fillRect(0, 0, canvas.width, canvas.height), 100);
        const track = stream.getVideoTracks()[0];
        let tone;
        if (withAudio) {
          tone = new AudioContext();
          const destination = tone.createMediaStreamDestination();
          const oscillator = tone.createOscillator();
          const level = tone.createGain();
          level.gain.value = 0.2;
          oscillator.frequency.value = 660;
          oscillator.connect(level).connect(destination);
          oscillator.start();
          await tone.resume();
          stream.addTrack(destination.stream.getAudioTracks()[0]);
        }
        const stop = track.stop.bind(track);
        track.stop = () => {
          clearInterval(frame);
          void tone?.close();
          stop();
        };
        return stream;
      } });
    });
    context = await browser.newContext();
    const nara = await context.newPage();
    await Promise.all([page.goto("/"), nara.goto(other)]);
    await page.getByRole("button", { name: /Chamada teste/ }).click();
    await expect(page.getByText("Nara", { exact: true })).toBeVisible({ timeout: 15_000 });
    await page.getByRole("button", { name: "Criar canal" }).click();
    await page.getByRole("textbox", { name: "Nome do canal" }).fill("Jogos");
    await page.getByRole("button", { name: "Adicionar" }).click();
    const gameDraft = page.getByRole("textbox", { name: "Mensagem para jogos" });
    await expect(gameDraft).toBeEnabled();
    await nara.getByRole("link", { name: "jogos", exact: true }).click();
    await gameDraft.fill("Mensagem só no canal jogos");
    await gameDraft.press("Enter");
    await expect(nara.getByText("Mensagem só no canal jogos", { exact: true })).toBeVisible();
    await nara.getByRole("link", { name: "geral", exact: true }).click();
    await expect(nara.getByText("Mensagem só no canal jogos", { exact: true })).toHaveCount(0);
    await page.getByRole("button", { name: "Entrar na chamada" }).click();
    const roster = (tab, channel) => tab.getByRole("list", { name: "Em chamada em #" + channel });
    await expect(roster(page, "jogos").getByText("Mika", { exact: true })).toBeVisible();
    await expect(roster(nara, "jogos").getByText("Mika", { exact: true })).toBeVisible();
    await expect(nara.getByRole("button", { name: "Entrar na chamada" })).toBeVisible();
    await nara.getByRole("button", { name: "Entrar na chamada" }).click();
    await expect(roster(page, "geral").getByText("Nara", { exact: true })).toBeVisible();
    for (const tab of [page, nara]) {
      await expect(tab.locator("#call-status")).toContainText("RNNoise ativo", { timeout: 15_000 });
      await expect(tab.locator("#call-status")).toContainText("1 de 1 conectados", { timeout: 15_000 });
      await expect.poll(() => tab.locator("#call-media audio").evaluate((audio) => audio.readyState)).toBeGreaterThanOrEqual(2);
    }

    await page.getByRole("link", { name: "geral", exact: true }).click();
    await expect(page.locator("#call-status")).toContainText("1 de 1 conectados");
    await expect(roster(page, "jogos").getByText("Mika", { exact: true })).toBeVisible();
    await page.getByRole("button", { name: "Silenciar" }).click();
    await expect(page.getByRole("button", { name: "Ativar microfone" })).toBeVisible();
    await page.getByRole("button", { name: "Compartilhar tela" }).click();
    await expect(nara.getByText("Tela de Mika", { exact: true })).toBeVisible();
    await expect.poll(() => nara.locator("#call-stage video").evaluate((video) => video.videoWidth)).toBe(320);
    const video = nara.locator("#call-stage video");
    await expect(page.locator("#call-status")).toContainText("Tela com áudio");
    await expect.poll(() => video.evaluate((element) => element.srcObject.getAudioTracks().length)).toBe(1);
    const receivedLevel = (target) => video.evaluate(async (element, target) => {
      const context = new AudioContext();
      try {
        const source = context.createMediaStreamSource(element.srcObject);
        const analyser = context.createAnalyser();
        const silence = context.createGain();
        silence.gain.value = 0;
        source.connect(analyser).connect(silence).connect(context.destination);
        await context.resume();
        const samples = new Float32Array(analyser.fftSize);
        let peak = 0;
        await new Promise((ready) => setTimeout(ready, 350));
        for (let attempt = 0; attempt < 25; attempt += 1) {
          await new Promise((ready) => setTimeout(ready, 40));
          analyser.getFloatTimeDomainData(samples);
          for (const sample of samples) peak = Math.max(peak, Math.abs(sample));
          if (peak > target) break;
        }
        return peak;
      } finally {
        await context.close();
      }
    }, target);
    const baseline = await receivedLevel(0.04);
    expect(baseline, "O receptor deve medir sinal de áudio da tela em 100%.").toBeGreaterThan(0.04);
    async function setVolume(value) {
      await nara.getByRole("button", { name: /configurações do meu perfil/i }).click();
      const settings = nara.getByRole("dialog", { name: "Meu perfil" });
      await settings.getByRole("slider", { name: /Volume de saída/ }).fill(value);
      await settings.getByRole("button", { name: "Salvar configurações" }).click();
      await expect(settings).toBeHidden();
    }
    await setVolume("200");
    expect(await receivedLevel(baseline * 1.5), "O ganho de 200% deve amplificar o sinal recebido.").toBeGreaterThan(baseline * 1.5);
    await setVolume("0");
    expect(await receivedLevel(0.01), "O ganho de 0% deve silenciar o sinal processado.").toBeLessThan(0.01);
    await expect(video).toHaveJSProperty("muted", false);
    expect((await new AxeBuilder({ page: nara }).analyze()).violations).toEqual([]);
    await page.getByRole("button", { name: "Parar tela" }).click();
    await expect(nara.getByText("Tela de Mika", { exact: true })).toHaveCount(0);

    await page.getByRole("button", { name: "Compartilhar tela" }).click();
    await expect(page.locator("#call-status")).toContainText("Tela sem áudio");
    await expect(video).toBeVisible();
    await expect.poll(() => video.evaluate((element) => element.srcObject.getAudioTracks().length)).toBe(0);

    await page.getByRole("button", { name: "Sair da chamada" }).click();
    await expect(video).toHaveCount(0);
    await expect(nara.locator("#call-status")).toContainText("Aguardando participantes");
    await expect(roster(nara, "jogos")).toBeHidden();
    await expect(nara.locator("#call-media audio")).toHaveCount(0);
    await nara.getByRole("button", { name: "Sair da chamada" }).click();
  } finally {
    await context?.close();
    if (second.exitCode === null) second.kill();
    await delay(100);
  }
});

