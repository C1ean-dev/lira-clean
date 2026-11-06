import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, rm } from "node:fs/promises";
import { join, resolve } from "node:path";
import { expect, test } from "@playwright/test";
import AxeBuilder from "@axe-core/playwright";

const local = "http://127.0.0.1:14317";
const naraUrl = "http://127.0.0.1:14319";
const observerUrl = "http://127.0.0.1:14320";
const executable = process.platform === "win32" ? "lira-clean.exe" : "lira-clean";
const friends = (page) => page.getByRole("button", { name: "Amizades do Lira" });

function start(name, port, address, profile) {
  const args = ["--port", port, "--name", name, "--no-discovery", "--peer", address];
  if (profile) args.push("--profile", profile);
  return spawn(resolve("target", "debug", executable), args, { stdio: "ignore", windowsHide: true });
}

async function stop(node) {
  if (!node || node.exitCode !== null || node.signalCode !== null) return;
  const exited = once(node, "exit");
  node.kill();
  await exited;
}

test("[--muted] perfil persistente, amizade, mensagem e chamada privadas com três nós", async ({ browser, page, request }) => {
  test.setTimeout(90_000);
  const directory = await mkdtemp(resolve("target", "perfil-teste-"));
  let naraNode;
  let observerNode;
  let context;
  try {
    const snapshot = await (await request.get("/api/room")).json();
    const address = snapshot.addresses.find((value) => value.startsWith("/ip4/127.0.0.1/"));
    expect(address).toBeTruthy();
    naraNode = start("Nara", "14319", address, join(directory, "nara"));
    observerNode = start("Ivo", "14320", address);
    for (const url of [naraUrl, observerUrl]) {
      await expect.poll(async () => {
        try { return (await request.get(url, { timeout: 1000 })).status(); } catch { return 0; }
      }).toBe(200);
    }
    const naraId = (await (await request.get(naraUrl + "/api/room")).json()).local.id;
    context = await browser.newContext();
    const nara = await context.newPage();
    await Promise.all([page.goto("/"), nara.goto(naraUrl)]);
    await expect(page.getByRole("button", { name: "Nara", exact: true })).toBeVisible({ timeout: 15_000 });

    await nara.getByRole("button", { name: /configurações do meu perfil/i }).click();
    const settings = nara.getByRole("dialog", { name: "Meu perfil" });
    await settings.getByRole("textbox", { name: "Nickname" }).fill("Nara nova");
    await settings.getByRole("textbox", { name: "Descrição" }).fill("Gosto de jogos cooperativos.");
    await settings.getByRole("slider", { name: /Volume de saída/ }).fill("200");
    await settings.getByRole("slider", { name: /Ganho do microfone/ }).fill("125");
    await settings.getByRole("checkbox", { name: /Supressão de ruído/ }).uncheck();
    await settings.getByRole("checkbox", { name: /Cancelamento de eco/ }).uncheck();
    expect((await new AxeBuilder({ page: nara }).analyze()).violations).toEqual([]);
    await settings.getByRole("button", { name: "Salvar configurações" }).click();
    await expect(settings).toBeHidden();
    await expect(nara.locator("#local-name")).toHaveText("Nara nova");
    await page.getByRole("button", { name: "Nara nova", exact: true }).click({ button: "right" });
    const invite = page.getByRole("dialog", { name: "Nara nova" });
    await invite.getByRole("button", { name: "Enviar solicitação de amizade" }).click();
    await expect(invite.getByText("Solicitação de amizade enviada.")).toBeVisible();
    await invite.getByRole("button", { name: "Fechar" }).click();

    await friends(nara).click();
    await nara.getByRole("button", { name: "Mika Aceitar solicitação de amizade" }).click();
    await friends(page).click();
    const contact = page.getByRole("list", { name: "Online", exact: true }).getByRole("button", { name: "Nara nova" });
    await contact.click();
    await expect(page.getByText("Gosto de jogos cooperativos.")).toBeVisible();
    const draft = page.getByRole("textbox", { name: "Mensagem privada" });
    await expect(draft).toBeEnabled();
    await draft.fill("Mensagem privada só para Nara");
    await draft.press("Enter");
    await expect(nara.getByText("Mensagem privada só para Nara", { exact: true })).toBeVisible();
    const observerRoom = await (await request.get(observerUrl + "/api/room")).json();
    expect(observerRoom.messages.some(({ text }) => text === "Mensagem privada só para Nara")).toBe(false);

    await page.getByRole("button", { name: "Iniciar chamada privada" }).click();
    await expect(nara.getByText("Seu amigo está chamando")).toBeVisible();
    await nara.getByRole("button", { name: "Atender chamada privada" }).click();
    for (const tab of [page, nara]) {
      await expect(tab.locator("#call-status")).toContainText("1 de 1 conectados", { timeout: 15_000 });
    }
    await expect(page.locator("#call-status")).toContainText("RNNoise ativo");
    await expect(nara.locator("#call-status")).toContainText("Sem filtro de ruído");
    const observerSocial = await (await request.get(observerUrl + "/api/social?peer=" + naraId)).json();
    expect(observerSocial.contacts).toEqual([]);
    expect(observerSocial.messages).toEqual([]);
    const refused = await request.post(observerUrl + "/api/call", {
      headers: { origin: observerUrl },
      data: { group: "dm/" + naraId, session: "0".repeat(32), action: "join" },
    });
    expect(refused.status()).toBe(409);

    await page.getByRole("button", { name: "Sair da chamada" }).click();
    await stop(naraNode);
    await expect(page.getByRole("list", { name: "Offline", exact: true }).getByRole("button", { name: "Nara nova" })).toBeVisible({ timeout: 20_000 });
    await expect(page.getByRole("button", { name: "Iniciar chamada privada" })).toBeDisabled();
    await expect(page.getByText("Mensagem privada só para Nara", { exact: true })).toBeVisible();

    naraNode = start("Nara", "14319", address, join(directory, "nara"));
    await expect.poll(async () => {
      try { return (await request.get(naraUrl, { timeout: 1000 })).status(); } catch { return 0; }
    }).toBe(200);
    const restored = await (await request.get(naraUrl + "/api/room")).json();
    expect(restored.local.id).toBe(naraId);
    await nara.reload();
    await nara.setViewportSize({ width: 390, height: 844 });
    await nara.getByRole("button", { name: /configurações do meu perfil/i }).click();
    await expect(settings.getByRole("textbox", { name: "Nickname" })).toHaveValue("Nara nova");
    await expect(settings.getByRole("slider", { name: /Volume de saída/ })).toHaveValue("200");
    await settings.getByRole("button", { name: "Cancelar" }).click();
    await friends(nara).click();
    await nara.getByRole("list", { name: "Online", exact: true }).getByRole("button", { name: "Mika" }).click();
    await expect(nara.getByText("Mensagem privada só para Nara", { exact: true })).toBeVisible();
    expect(await nara.evaluate(() => document.documentElement.scrollWidth)).toBe(390);
    expect((await new AxeBuilder({ page: nara }).analyze()).violations).toEqual([]);
  } finally {
    await context?.close();
    await stop(naraNode);
    await stop(observerNode);
    await rm(directory, { recursive: true, force: true });
  }
});

