import { defineConfig, devices } from "@playwright/test";

/**
 * Headless smoke tests against an isolated `horsie-server` (see e2e/global-setup.ts) that
 * serves the built `web/dist`: run `npm run build` and build `horsie-server` first.
 * Each project runs the whole suite once, in light and in dark mode.
 */
export default defineConfig({
  testDir: "./e2e",
  // The demo recording has its own config (playwright.demo.config.ts).
  testIgnore: "demo/**",
  globalSetup: "./e2e/global-setup.ts",
  outputDir: "./e2e-results/artifacts",
  // One shared server and data dir: run the flows in order.
  fullyParallel: false,
  workers: 1,
  retries: 0,
  timeout: 60_000,
  expect: { timeout: 10_000 },
  forbidOnly: !!process.env.CI,
  reporter: [["list"], ["html", { outputFolder: "./e2e-results/report", open: "never" }]],
  use: {
    ...devices["Desktop Chrome"],
    viewport: { width: 1440, height: 900 },
    trace: "retain-on-failure",
    screenshot: "only-on-failure",
  },
  projects: [
    { name: "light", use: { colorScheme: "light" } },
    { name: "dark", use: { colorScheme: "dark" } },
  ],
});
