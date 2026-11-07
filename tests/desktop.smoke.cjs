const assert = require("node:assert/strict");
const { mkdtemp, rm } = require("node:fs/promises");
const path = require("node:path");
const test = require("node:test");
const { _electron } = require("playwright");

function launch(profile, args = []) {
  const packaged = process.env.LIRA_DESKTOP_EXE;
  return _electron.launch({
    executablePath: packaged || require("electron"),
    args: [
      ...(packaged ? [] : [path.resolve(".")]),
      "--user-data-dir=" + profile,
      ...args,
      "--no-discovery",
      "--mute-audio",
      "--use-fake-device-for-media-stream",
    ],
    timeout: 20_000,
  });
}

test("[--muted] janela do Lira, perfil persistente e captura nativa no Windows", { timeout: 70_000 }, async () => {
  const directory = await mkdtemp(path.resolve("target", "desktop-teste-"));
  let desktop;
  let other;
  let url;
  try {
    desktop = await launch(directory);
    let page = await desktop.firstWindow();
    await page.waitForSelector('#node-status[data-state="online"]', { timeout: 12_000 });
    url = page.url();
    assert.match(url, /^http:\/\/127\.0\.0\.1:\d+\/$/);
    assert.equal((await fetch(url)).status, 403);
    assert.equal(await page.evaluate(() => typeof window.require), "undefined");
    assert.equal(await page.evaluate(() => window.isSecureContext), true);
    const nickname = "Lira desktop teste";
    await page.getByRole("button", { name: /configurações do meu perfil/i }).click();
    await page.getByRole("textbox", { name: "Nickname" }).fill(nickname);
    await page.getByRole("button", { name: "Salvar configurações" }).click();
    await page.locator("#local-name").filter({ hasText: nickname }).waitFor();

    const address = await page.evaluate(async () => {
      const room = await (await fetch("/api/room")).json();
      return room.addresses.find((item) => item.startsWith("/ip4/127.0.0.1/"));
    });
    assert.ok(address);
    other = await launch(path.join(directory, "segunda-conta"), ["--peer=" + address]);
    const peerPage = await other.firstWindow();
    await page.getByRole("button", { name: "Visitante", exact: true }).click({ button: "right", timeout: 12_000 });
    await page.getByRole("button", { name: "Enviar solicitação de amizade" }).click();
    await page.getByText("Solicitação de amizade enviada.").waitFor();
    await page.getByRole("button", { name: "Fechar", exact: true }).click();
    await peerPage.getByRole("button", { name: "Amizades do Lira" }).click();
    await peerPage.getByRole("button", { name: /Lira desktop teste.*Aceitar/ }).click();
    await page.getByRole("button", { name: "Amizades do Lira" }).click();
    await page.getByRole("list", { name: "Online", exact: true }).getByRole("button", { name: "Visitante" }).click();
    await page.getByRole("button", { name: "Iniciar chamada privada" }).click();
    await peerPage.getByRole("button", { name: "Atender chamada privada" }).click();
    for (const tab of [page, peerPage]) {
      await tab.getByText(/1 de 1 conectados.*RNNoise ativo/).waitFor({ timeout: 15_000 });
    }
    async function showPicker() {
      const window = desktop.waitForEvent("window", { timeout: 10_000 });
      await page.getByRole("button", { name: "Compartilhar tela" }).click();
      const picker = await window;
      await picker.getByRole("radio", { name: "Tela 1", exact: true }).waitFor();
      return picker;
    }
    let picker = await showPicker();
    await picker.getByRole("button", { name: "Cancelar" }).click();
    await page.getByText(/Compartilhamento de tela não iniciado/).waitFor();
    picker = await showPicker();
    for (const control of [
      picker.getByRole("radio", { name: "Tela 1", exact: true }),
      picker.getByRole("checkbox", { name: "Compartilhar som do sistema" }),
    ]) {
      await control.hover();
      assert.equal(await control.evaluate((node) => getComputedStyle(node).cursor), "pointer");
      await control.check();
    }
    await picker.getByRole("button", { name: "Compartilhar", exact: true }).click();
    await page.getByText(/Tela com áudio/).waitFor({ timeout: 12_000 });
    await peerPage.getByText("Tela de " + nickname, { exact: true }).waitFor({ timeout: 12_000 });
    await peerPage.waitForFunction(() => {
      const video = document.querySelector("#call-stage video");
      return video?.videoWidth > 0 && video.srcObject.getAudioTracks().length === 1;
    }, undefined, { timeout: 12_000 });
    assert.deepEqual(await page.locator("#call-stage video").evaluate((video) =>
      video.srcObject.getTracks().map((track) => track.kind).sort()), ["audio", "video"]);
    await page.getByRole("button", { name: "Parar tela" }).click();
    await page.locator("#call-stage video").waitFor({ state: "detached" });
    await page.getByRole("button", { name: "Sair da chamada" }).click();

    await other.close();
    other = undefined;
    await desktop.close();
    desktop = undefined;
    await assert.rejects(fetch(url, { signal: AbortSignal.timeout(2000) }));
    desktop = await launch(directory);
    page = await desktop.firstWindow();
    await page.locator("#local-name").filter({ hasText: nickname }).waitFor({ timeout: 12_000 });
    assert.equal(page.url(), url);
  } finally {
    await other?.close();
    await desktop?.close();
    await rm(directory, { recursive: true, force: true, maxRetries: 4, retryDelay: 100 });
  }
});

test("[--muted] --duas-contas exibe Mika e Nara em janelas conectadas com idioma de sistema diferente", { timeout: 45_000 }, async () => {
  const directory = await mkdtemp(path.resolve("target", "desktop-duas-contas-"));
  let desktop;
  try {
    desktop = await launch(directory, ["--duas-contas", "--lang=de"]);
    const mika = await desktop.firstWindow();
    const nara = desktop.windows().find((page) => page !== mika)
      ?? await desktop.waitForEvent("window", { timeout: 15_000 });
    await Promise.all([mika, nara].map(async (page) => {
      await page.waitForLoadState("domcontentloaded");
      const users = page.getByRole("button", { name: "Usuários do grupo" });
      if (await users.isVisible()) await users.click();
    }));
    await Promise.all([
      mika.getByText("Mika (você)", { exact: true }).waitFor({ timeout: 12_000 }),
      nara.getByText("Nara (você)", { exact: true }).waitFor({ timeout: 12_000 }),
      mika.getByRole("button", { name: "Nara", exact: true }).waitFor({ timeout: 12_000 }),
      nara.getByRole("button", { name: "Mika", exact: true }).waitFor({ timeout: 12_000 }),
    ]);
    const windows = await desktop.evaluate(({ BrowserWindow }) =>
      BrowserWindow.getAllWindows().map((window) => ({
        visible: window.isVisible(),
        ...window.getBounds(),
      })));
    assert.equal(windows.length, 2);
    assert.ok(windows.every((window) => window.visible));
    assert.notEqual(windows[0].x, windows[1].x, "As duas janelas devem ficar visíveis em posições diferentes.");
    assert.notEqual(new URL(mika.url()).origin, new URL(nara.url()).origin);
    const draft = mika.getByRole("textbox", { name: "Mensagem para geral" });
    await draft.fill("Olá, Nara! Você recebeu a mensagem?");
    await draft.press("Enter");
    await nara.getByText("Olá, Nara! Você recebeu a mensagem?", { exact: true }).waitFor();

    await mika.getByRole("button", { name: "Entrar na chamada" }).click();
    await nara.getByRole("button", { name: "Entrar na chamada" }).click();
    await Promise.all([mika, nara].map((page) =>
      page.getByText(/1 de 1 conectados.*RNNoise ativo/).waitFor({ timeout: 15_000 })));

    const naraUrl = nara.url();
    await desktop.evaluate(({ BrowserWindow }, url) => {
      BrowserWindow.getAllWindows().find((window) => window.webContents.getURL() === url).close();
    }, naraUrl);
    assert.equal(await mika.evaluate(async () => (await fetch("/api/room")).ok), true);
  } finally {
    await desktop?.close();
    await rm(directory, { recursive: true, force: true, maxRetries: 4, retryDelay: 100 });
  }
});

