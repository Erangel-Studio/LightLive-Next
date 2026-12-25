import { defineConfig } from "@playwright/test";

export default defineConfig({
  testDir: "./e2e",
  fullyParallel: false,
  workers: 1,
  timeout: 30_000,
  use: {
    baseURL: "http://127.0.0.1:14771",
    channel: "chrome",
    viewport: { width: 1280, height: 900 },
    trace: "retain-on-failure",
    screenshot: "only-on-failure",
  },
  webServer: {
    command: "pnpm dev --host 127.0.0.1 --port 14771",
    url: "http://127.0.0.1:14771",
    reuseExistingServer: false,
    timeout: 60_000,
  },
  projects: [
    { name: "browser-ui", testMatch: "**/*.ui.e2e.ts" },
    { name: "webcodecs", testMatch: "**/*.decode.e2e.ts" },
  ],
});
