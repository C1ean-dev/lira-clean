import { resolve } from "node:path";
import { defineConfig } from "@playwright/test";

const executable = process.platform === "win32" ? "lira-clean.exe" : "lira-clean";
const url = "http://127.0.0.1:14317";

export default defineConfig({
  testDir: "tests",
  testMatch: "**/*.spec.js",
  workers: 1,
  use: {
    baseURL: url,
    browserName: "chromium",
    launchOptions: {
      args: [
        "--mute-audio",
        "--use-fake-device-for-media-stream",
        "--use-fake-ui-for-media-stream",
        // Match the installed app's direct LAN candidates in this loopback fixture.
        "--disable-features=WebRtcHideLocalIpsWithMdns",
      ],
    },
  },
  webServer: {
    command: `"${resolve("target", "debug", executable)}" --port 14317 --name Mika --room sala-lira --no-discovery`,
    url,
    timeout: 30_000,
  },
});
