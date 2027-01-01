import { defineConfig, devices } from "@playwright/test";

/**
 * Records the Web UI demo video (e2e/demo/) against the same isolated, seeded `horsie-server`
 * as the E2E suite. Not part of `npm run e2e`; run `npm run demo:record`, then convert the
 * WebM in e2e-results/demo/ to MP4 (see e2e/demo/README.md).
 */
const size = { width: 1920, height: 1080 };

export default defineConfig({
  testDir: "./e2e/demo",
  globalSetup: "./e2e/global-setup.ts",
  outputDir: "./e2e-results/demo",
  fullyParallel: false,
  workers: 1,
  retries: 0,
  timeout: 120_000,
  expect: { timeout: 10_000 },
  reporter: [["list"]],
  use: {
    ...devices["Desktop Chrome"],
    viewport: size,
    deviceScaleFactor: 1,
    video: { mode: "on", size },
  },
  projects: [
    { name: "light", use: { colorScheme: "light" } },
    { name: "dark", use: { colorScheme: "dark" } },
  ],
});
