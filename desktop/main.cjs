const { app, BrowserWindow, desktopCapturer, dialog, screen, session, Tray, Menu } = require("electron");
const { spawn } = require("node:child_process");
const { randomBytes } = require("node:crypto");
const { mkdirSync } = require("node:fs");
const { readFile, writeFile } = require("node:fs/promises");
const path = require("node:path");
const { createInterface } = require("node:readline");
const { setTimeout: delay } = require("node:timers/promises");

const appId = "com.lira.clean";
const timeout = 20_000;
const windows = new Set();
let quitting = false;

app.setAppUserModelId(appId);
// Only the locked local UI can negotiate calls. Use LAN addresses directly when multicast is unavailable.
const disabledFeatures = app.commandLine.getSwitchValue("disable-features");
app.commandLine.appendSwitch("disable-features", [disabledFeatures, "WebRtcHideLocalIpsWithMdns"].filter(Boolean).join(","));
const dataOverride = app.commandLine.getSwitchValue("user-data-dir");
const twoAccounts = app.commandLine.hasSwitch("duas-contas");
const profileRoot = dataOverride && path.isAbsolute(dataOverride) ? dataOverride : app.getPath("userData");
const userData = twoAccounts ? path.join(profileRoot, "duas-contas") : profileRoot;
if (userData !== app.getPath("userData")) {
  mkdirSync(userData, { recursive: true });
  app.setPath("userData", userData);
}

function launchNode(port, directory, token, { name, peer, noDiscovery }) {
  const filename = process.platform === "win32" ? "lira-clean.exe" : "lira-clean";
  const binary = app.isPackaged
    ? path.join(process.resourcesPath, "node", filename)
    : path.join(__dirname, "..", "target", "release", filename);
  const args = ["--desktop", "--port", String(port), "--profile", path.join(directory, "profile")];
  if (name) args.push("--name", name);
  if (peer) args.push("--peer", peer);
  if (noDiscovery) args.push("--no-discovery");
  const child = spawn(binary, args, {
    cwd: directory, windowsHide: true,
    env: { ...process.env, LIRA_DESKTOP_TOKEN: token },
    stdio: ["pipe", "pipe", "pipe"],
  });
  child.stdin.on("error", () => {});
  const lines = createInterface({ input: child.stdout });
  let diagnostics = "";
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (chunk) => { diagnostics = (diagnostics + chunk).slice(-1600); });

  return new Promise((resolve, reject) => {
    const fail = (error) => {
      clearTimeout(timer);
      child.kill();
      reject(error);
    };
    const onExit = (code) => fail(new Error(diagnostics.trim() || "O serviço local encerrou com código " + code + "."));
    const timer = setTimeout(() => fail(new Error("O serviço local demorou para responder.")), timeout);
    child.once("error", fail);
    child.once("exit", onExit);
    const ready = (line) => {
      const url = /^Abra (http:\/\/127\.0\.0\.1:[0-9]+) para entrar na sala\.$/.exec(line)?.[1];
      if (!url) return;
      clearTimeout(timer);
      lines.off("line", ready);
      child.off("error", fail);
      child.off("exit", onExit);
      resolve({ origin: url, child });
    };
    lines.on("line", ready);
  });
}

async function startNode(directory, token, options) {
  // Keeping the same local origin also keeps Chromium's saved theme and device IDs.
  const portFile = path.join(directory, "desktop-port");
  const previous = Number(await readFile(portFile, "utf8").catch(() => ""));
  const preferred = Number.isInteger(previous) && previous >= 1024 && previous <= 65535 ? previous : 0;
  let local;
  try {
    local = await launchNode(preferred, directory, token, options);
  } catch (error) {
    if (!preferred) throw error;
    local = await launchNode(0, directory, token, options);
  }
  await writeFile(portFile, new URL(local.origin).port, { encoding: "utf8" }).catch(() => {});
  return local;
}

function lockNavigation(contents) {
  contents.setWindowOpenHandler(() => ({ action: "deny" }));
  contents.on("will-frame-navigate", (event) => event.preventDefault());
  contents.on("will-redirect", (event) => event.preventDefault());
  contents.on("will-attach-webview", (event) => event.preventDefault());
}

async function chooseSource(parent, audioRequested) {
  const sources = await desktopCapturer.getSources({
    types: ["screen", "window"], thumbnailSize: { width: 240, height: 135 },
  });
  if (!sources.length || parent.isDestroyed()) return {};
  const picker = new BrowserWindow({
    parent, modal: true, show: false, title: "Compartilhar tela · Lira Clean",
    width: 740, height: 590, minWidth: 450, minHeight: 430, autoHideMenuBar: true,
    backgroundColor: "#100c18",
    webPreferences: {
      preload: path.join(__dirname, "picker-preload.cjs"), partition: "lira-capture-picker",
      contextIsolation: true, sandbox: true, nodeIntegration: false,
    },
  });
  const contents = picker.webContents;
  lockNavigation(contents);
  contents.session.setPermissionRequestHandler((_contents, _permission, done) => done(false));
  contents.ipc.handle("lira-capture:sources", () => ({
    audioAvailable: audioRequested && process.platform === "win32",
    sources: sources.map((source) => ({
      id: source.id, name: source.name,
      image: source.thumbnail.isEmpty() ? "" : source.thumbnail.toDataURL(),
    })),
  }));

  return new Promise((resolve) => {
    let selection = {};
    contents.ipc.on("lira-capture:choose", (_event, id, shareAudio) => {
      const source = sources.find((item) => item.id === id);
      if (!source) return;
      selection = { video: source };
      if (audioRequested && process.platform === "win32" && shareAudio === true) selection.audio = "loopback";
      picker.close();
    });
    contents.ipc.on("lira-capture:cancel", () => picker.close());
    picker.once("closed", () => resolve(selection));
    picker.once("ready-to-show", () => picker.show());
    void picker.loadFile(path.join(__dirname, "picker.html")).catch(() => {
      if (!picker.isDestroyed()) picker.destroy();
    });
  });
}

function configureSession(local, origin, token, window) {
  const contents = window.webContents;
  let choosingSource = false;
  const sameOrigin = (url) => {
    try { return new URL(url).origin === origin; } catch { return false; }
  };
  local.webRequest.onBeforeSendHeaders({ urls: ["http://127.0.0.1/*"] }, (request, done) => {
    if (sameOrigin(request.url)) request.requestHeaders["X-Lira-Desktop"] = token;
    done({ requestHeaders: request.requestHeaders });
  });
  const allowed = new Set(["media", "speaker-selection", "display-capture"]);
  local.setPermissionCheckHandler((sender, permission, requestingOrigin, details) =>
    sender === contents && details.isMainFrame && sameOrigin(requestingOrigin) && allowed.has(permission)
      && (permission !== "media" || details.mediaType !== "video"));
  local.setPermissionRequestHandler((sender, permission, done, details) => {
    done(sender === contents && details.isMainFrame && sameOrigin(details.requestingUrl)
      && allowed.has(permission)
      && (permission !== "media" || (details.mediaTypes?.length > 0 && details.mediaTypes.every((type) => type === "audio"))));
  });
  local.setDisplayMediaRequestHandler(async (request, done) => {
    if (window.isDestroyed() || choosingSource || !request.userGesture || !request.videoRequested
      || !sameOrigin(request.securityOrigin) || request.frame !== contents.mainFrame) {
      done({});
      return;
    }
    choosingSource = true;
    try {
      done(await chooseSource(window, request.audioRequested));
    } catch {
      done({});
    } finally {
      choosingSource = false;
    }
  });
}

async function openWindow(directory, options) {
  mkdirSync(directory, { recursive: true });
  const token = randomBytes(32).toString("hex");
  const { origin, child } = await startNode(directory, token, options);
  if (child.exitCode !== null || child.signalCode !== null) throw new Error("O serviço local foi encerrado.");
  const local = session.fromPartition(options.partition ?? "persist:lira-clean");
  const title = options.name ? "Lira Clean — " + options.name : "Lira Clean";
  const window = new BrowserWindow({
    title, show: false, width: 1260, height: 820, minWidth: 390, minHeight: 480,
    ...options.bounds,
    autoHideMenuBar: true, backgroundColor: "#100c18",
    icon: path.join(__dirname, "lira.ico"),
    webPreferences: { session: local, contextIsolation: true, sandbox: true, nodeIntegration: false },
  });
  windows.add(window);
  const tray = new Tray(path.join(__dirname, "lira.ico"));
  tray.setToolTip(title);
  const restore = () => { if (!window.isDestroyed()) { window.show(); if (window.isMinimized()) window.restore(); window.focus(); } };
  tray.setContextMenu(Menu.buildFromTemplate([
    { label: "Abrir Lira Clean", click: restore },
    { label: "Sair do Lira Clean", click: () => window.close() },
  ]));
  tray.on("double-click", restore);
  window.on("minimize", (event) => { event.preventDefault(); window.hide(); });
  window.once("closed", () => {
    tray.destroy();
    windows.delete(window);
    child.stdin.end();
  });
  child.once("exit", () => {
    if (quitting || window.isDestroyed()) return;
    dialog.showErrorBox(title, "A conexão local foi encerrada. Abra o Lira novamente.");
    window.close();
  });
  if (options.name) window.on("page-title-updated", (event) => event.preventDefault());
  window.setMenuBarVisibility(false);
  lockNavigation(window.webContents);
  configureSession(local, origin, token, window);
  window.once("ready-to-show", () => window.show());
  await window.loadURL(origin + "/");
  return { origin, token };
}

async function waitLoopbackPeer({ origin, token }) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    try {
      const response = await fetch(origin + "/api/room", {
        headers: { "X-Lira-Desktop": token }, signal: AbortSignal.timeout(1000),
      });
      if (response.ok) {
        const room = await response.json();
        const address = room.addresses.find((item) => item.startsWith("/ip4/127.0.0.1/"));
        if (address) return address;
      }
    } catch {
      // The node can still be starting its listener.
    }
    await delay(100);
  }
  throw new Error("Mika não publicou um endereço para conectar Nara.");
}

function accountBounds({ x, y, width, height }, index) {
  const half = Math.floor(width / 2);
  if (half >= 390) {
    return { x: x + index * half, y, width: index === 0 ? half : width - half, height };
  }
  return { x: x + index * 28, y: y + index * 28, width: width - 28, height: height - 28 };
}

async function openApp() {
  if (!twoAccounts) {
    await openWindow(userData, {
      peer: app.commandLine.getSwitchValue("peer"),
      noDiscovery: app.commandLine.hasSwitch("no-discovery"),
    });
    return;
  }

  const area = screen.getPrimaryDisplay().workArea;
  const first = await openWindow(path.join(userData, "Mika"), {
    name: "Mika", noDiscovery: true, partition: "persist:lira-mika",
    bounds: accountBounds(area, 0),
  });
  const peer = await waitLoopbackPeer(first);
  await openWindow(path.join(userData, "Nara"), {
    name: "Nara", peer, noDiscovery: true, partition: "persist:lira-nara",
    bounds: accountBounds(area, 1),
  });
}

if (!app.requestSingleInstanceLock()) {
  app.quit();
} else {
  app.on("second-instance", () => {
    for (const window of windows) {
      if (window.isMinimized()) window.restore();
      window.focus();
    }
  });
  app.on("window-all-closed", () => app.quit());
  app.on("before-quit", () => { quitting = true; });
  void app.whenReady().then(openApp).catch((error) => {
    dialog.showErrorBox("Não foi possível abrir o Lira", error.message);
    app.quit();
  });
}

