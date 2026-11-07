import { expect, test } from "@playwright/test";
import AxeBuilder from "@axe-core/playwright";

test("[--muted] cursor indica ações disponíveis na interface", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto("/");
  const send = page.getByRole("button", { name: "Enviar mensagem" });
  await expect(send).toBeDisabled();
  await send.hover();
  await expect(send).not.toHaveCSS("cursor", "pointer");

  const channel = page.getByRole("link", { name: "geral", exact: true });
  await channel.hover();
  await expect(channel).toHaveCSS("cursor", "pointer");

  await page.getByRole("button", { name: /configurações do meu perfil/i }).click();
  const profile = page.getByRole("dialog", { name: "Meu perfil" });
  for (const control of [
    profile.getByRole("combobox", { name: "Entrada de áudio" }),
    profile.getByRole("slider", { name: /Volume de saída/ }),
    profile.getByRole("checkbox", { name: "Efeitos sonoros do Lira" }),
    profile.getByText("Efeitos sonoros do Lira", { exact: true }),
  ]) {
    await control.hover();
    await expect(control).toHaveCSS("cursor", "pointer");
  }
});

test("chat local, validação e troca de temas", async ({ page }) => {
  await page.setViewportSize({ width: 1680, height: 900 });
  await page.goto("/");
  const [rail, panel, chat, users] = await Promise.all([
    page.getByRole("navigation", { name: "Grupos", exact: true }).boundingBox(),
    page.getByRole("complementary", { name: "Painel do grupo" }).boundingBox(),
    page.locator("#chat").boundingBox(),
    page.getByRole("complementary", { name: "Usuários", exact: true }).boundingBox(),
  ]);
  expect(rail.x).toBe(0);
  expect(panel.x).toBe(rail.width);
  expect(chat.x).toBe(panel.x + panel.width);
  expect(chat.x + chat.width).toBe(users.x);
  expect(users.x + users.width).toBe(1680);
  expect(chat.y + chat.height).toBe(900);
  await expect(page.getByText("Mika (você)", { exact: true })).toBeVisible();
  const draft = page.getByRole("textbox", { name: "Mensagem para geral" });
  const send = page.getByRole("button", { name: "Enviar mensagem" });
  await expect(send).toBeDisabled();
  await draft.fill("á".repeat(501));
  await expect(page.getByText("Limite de 500 caracteres.")).toBeVisible();
  await expect(send).toBeDisabled();

  await draft.fill("<img src=x onerror=alert(1)> Oi!");
  await draft.press("Enter");
  await expect(page.getByText("<img src=x onerror=alert(1)> Oi!", { exact: true })).toBeVisible();
  await expect(page.getByText("Só neste nó", { exact: true })).toBeVisible();
  await expect(draft).toHaveValue("");
  await expect(draft).toBeFocused();

  const theme = page.getByRole("button", { name: /Alternar para/ });
  for (const [label, themeKey] of [["Dia", "day"], ["Natureza", "nature"], ["Noite", "night"]]) {
    await theme.focus();
    await theme.press("Enter");
    await expect(theme).toHaveAccessibleName(new RegExp(`Tema ${label}\\.`));
    await expect(page.locator("html")).toHaveAttribute("data-theme", themeKey);
  }
  expect((await new AxeBuilder({ page }).analyze()).violations).toEqual([]);
});

test("largura móvel, recuperação da conexão e rascunho preservado", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto("/");
  const draft = page.getByRole("textbox", { name: "Mensagem para geral" });
  const send = page.getByRole("button", { name: "Enviar mensagem" });
  await expect(draft).toBeEnabled();
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(390);
  const rail = await page.getByRole("navigation", { name: "Grupos", exact: true }).boundingBox();
  const panel = page.getByRole("complementary", { name: "Painel do grupo" });
  const toggle = page.getByRole("button", { name: "Painel do grupo" });
  expect(rail.x).toBe(0);
  expect((await page.locator("#chat").boundingBox()).x).toBe(rail.width);
  await expect(panel).toBeHidden();
  await toggle.click();
  await expect(panel).toBeVisible();
  await expect(toggle).toHaveAttribute("aria-expanded", "true");
  await expect(panel.getByRole("link", { name: "geral" })).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(panel).toBeHidden();
  await expect(toggle).toBeFocused();
  const usersToggle = page.getByRole("button", { name: "Usuários do grupo" });
  const users = page.getByRole("complementary", { name: "Usuários", exact: true });
  await usersToggle.click();
  await expect(users).toBeVisible();
  await expect(panel).toBeHidden();
  await page.keyboard.press("Escape");
  await expect(users).toBeHidden();

  await page.route("**/api/messages", (route) => route.fulfill({
    status: 503,
    json: { error: "A mensagem não foi enviada. Tente novamente." },
  }));
  await draft.fill("rascunho em andamento");
  await send.click();
  await expect(page.getByText("A mensagem não foi enviada. Tente novamente.")).toBeVisible();
  await expect(draft).toHaveValue("rascunho em andamento");

  await page.route("**/api/room*", (route) => route.abort());
  await expect(send).toBeDisabled();
  await expect(draft).toHaveValue("rascunho em andamento");
  await page.unroute("**/api/room*");
  await expect(send).toBeEnabled();
  await draft.clear();
  expect((await new AxeBuilder({ page }).analyze()).violations).toEqual([]);
});

test("cria grupos em bolhas, separa conversas e entra por código", async ({ page }) => {
  await page.goto("/");
  const initial = page.getByRole("button", { name: "SL · sala-lira", exact: true });
  const draft = page.getByRole("textbox", { name: "Mensagem para geral" });
  await expect(initial).toHaveAttribute("aria-current", "true");
  await expect(draft).toBeEnabled();
  await draft.fill("rascunho do grupo inicial");

  await page.getByRole("button", { name: "Criar grupo" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("textbox", { name: "Nome do grupo" })).toBeFocused();
  await dialog.getByRole("textbox", { name: "Nome do grupo" }).fill("Mesa de jogos");
  await expect(dialog.getByRole("textbox", { name: "Código do grupo" })).toHaveValue("mesa-de-jogos");
  await dialog.getByRole("button", { name: "Criar grupo" }).click();
  const group = page.getByRole("button", { name: "Mesa de jogos" });
  await expect(group).toHaveAttribute("aria-current", "true");
  await expect(draft).toHaveValue("");
  await draft.fill("mensagem exclusiva da mesa");
  await draft.press("Enter");
  await expect(page.getByText("mensagem exclusiva da mesa", { exact: true })).toBeVisible();

  await initial.click();
  await expect(initial).toHaveAttribute("aria-current", "true");
  await expect(draft).toHaveValue("rascunho do grupo inicial");
  await expect(page.getByText("mensagem exclusiva da mesa", { exact: true })).toHaveCount(0);

  await page.getByRole("button", { name: "Entrar com código" }).click();
  await dialog.getByRole("textbox", { name: "Código do grupo" }).fill("mesa-de-jogos");
  await dialog.getByRole("button", { name: "Entrar no grupo" }).click();
  await expect(group).toHaveCount(1);
  await expect(group).toHaveAttribute("aria-current", "true");
  await expect(page.getByText("mensagem exclusiva da mesa", { exact: true })).toBeVisible();
});
