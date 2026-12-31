/**
 * Web UI smoke walkthrough against an isolated, demo-seeded `horsie-server` (global-setup.ts).
 * Runs once per project (light / dark colour scheme) and fails on any console error.
 */
import { expect, test } from "@playwright/test";

const SCREENSHOT_DIR = "e2e-results/screenshots";

test.describe.configure({ mode: "serial" });

test("web UI smoke walkthrough", async ({ page }, testInfo) => {
  test.setTimeout(180_000);
  const scheme = testInfo.project.name; // "light" | "dark"
  const suffix = `${scheme}-${Date.now().toString(36)}`;
  const consoleErrors: string[] = [];
  page.on("console", (msg) => {
    if (msg.type() === "error") consoleErrors.push(`console: ${msg.text()}`);
  });
  page.on("pageerror", (err) => consoleErrors.push(`pageerror: ${err.message}`));

  let shot = 0;
  const snap = async (name: string) => {
    shot += 1;
    await page.screenshot({
      path: `${SCREENSHOT_DIR}/${scheme}-${String(shot).padStart(2, "0")}-${name}.png`,
    });
  };
  const nav = page.getByRole("complementary", { name: "Global navigation" });
  const main = page.getByRole("main");

  await test.step("server creates the built-in Horsie bot at startup", async () => {
    const res = await page.request.get(`${process.env.HORSIE_E2E_BASE_URL}/api/v1/bots`, {
      headers: { Authorization: `Bearer ${process.env.HORSIE_E2E_TOKEN}` },
    });
    expect(res.ok()).toBe(true);
    const { bots } = (await res.json()) as { bots: Array<{ spaceId: string }> };
    expect(bots.some((b) => b.spaceId === "__horsie_root__")).toBe(true);
  });

  await test.step("auth login", async () => {
    await page.goto(process.env.HORSIE_E2E_BASE_URL!);
    await expect(page.getByRole("heading", { name: "Sign in to Horsie" })).toBeVisible();
    await snap("login");
    await page.getByLabel("Server Token").fill("wrong-token");
    await page.getByRole("button", { name: "Continue" }).click();
    await expect(page.getByText(/wasn.t accepted/)).toBeVisible();
    // The wrong-token 401 is the one expected browser-level error.
    consoleErrors.length = 0;
    await page.getByLabel("Server Token").fill(process.env.HORSIE_E2E_TOKEN!);
    await page.getByRole("button", { name: "Continue" }).click();
    await expect(nav).toBeVisible();
    await expect(page.locator("html")).toHaveAttribute("data-theme", scheme);
  });

  await test.step("root Horsie chat and 3-column shell", async () => {
    await expect(main.getByRole("textbox", { name: "Message composer" })).toBeVisible();
    await nav.getByRole("button", { name: /^API\b/ }).click();
    await expect(page.getByRole("complementary", { name: "API navigation" })).toBeVisible();
    // One title bar per view (views.spec.ts checks every view).
    await expect(page.getByTestId("view-header")).toHaveCount(1);
    await expect(
      page.getByTestId("view-header").getByRole("heading", { name: "API Maintainer", level: 1 }),
    ).toBeVisible();
    await snap("shell");
  });

  await test.step("create a space and a session", async () => {
    await nav.getByRole("button", { name: "New space" }).click();
    const dialog = page.getByRole("dialog");
    await dialog.getByLabel("Space Name").fill(`E2E ${suffix}`);
    await dialog.getByRole("button", { name: "Create Space" }).click();
    await expect(dialog).toBeHidden();
    await expect(nav.getByRole("button", { name: `E2E ${suffix}` })).toBeVisible();
    const rail = page.getByRole("complementary", { name: `E2E ${suffix} navigation` });
    await expect(rail).toBeVisible();
    await rail.getByRole("button", { name: "New session" }).click();
    await expect(rail.getByRole("button", { name: "New Session", exact: true })).toBeVisible();
    await expect(
      page.getByTestId("view-header").getByRole("heading", { name: "New Session", level: 1 }),
    ).toBeVisible();
  });

  await test.step("send a chat message to the demo provider", async () => {
    const composer = main.getByRole("textbox", { name: "Message composer" });
    await composer.fill("hello from the e2e smoke test");
    await composer.press("Enter");
    await expect(main.getByRole("article").getByText("hello from the e2e smoke test")).toBeVisible();
    await expect(composer).toHaveValue("");
    await expect(main.getByText(/running on the local/)).toBeVisible({ timeout: 30_000 });
    // Wait for the turn to finish streaming.
    await expect(main.getByText(/in the sidebar!/)).toBeVisible({ timeout: 30_000 });
    await expect(main.getByText("Running", { exact: true })).toHaveCount(0);
    await snap("chat");
  });

  await test.step("create and move a Kanban issue", async () => {
    await nav.getByRole("button", { name: /^API\b/ }).click();
    const rail = page.getByRole("complementary", { name: "API navigation" });
    await rail.getByRole("button", { name: /^Issues/ }).click();
    const title = `E2E issue ${suffix}`;
    const quickAdd = main.getByRole("textbox", { name: "Quick add issue to Todo" });
    await quickAdd.fill(title);
    await quickAdd.press("Enter");
    const todo = main.getByRole("region", { name: "Todo column" });
    const card = todo.getByRole("button", { name: new RegExp(title) });
    await expect(card).toBeVisible();
    await card.getByRole("button", { name: /to In Progress$/ }).click();
    const inProgress = main.getByRole("region", { name: "In Progress column" });
    await expect(inProgress.getByRole("button", { name: new RegExp(title) })).toBeVisible();
    await expect(todo.getByRole("button", { name: new RegExp(title) })).toHaveCount(0);
    // All four columns fit at 1440 px with both rails open.
    await expect(main.getByRole("region", { name: "Done column" })).toBeInViewport({ ratio: 1 });
    await snap("kanban");
  });

  await test.step("send a Comms message", async () => {
    await nav.getByRole("button", { name: /^Comms/ }).click();
    const box = main.getByRole("textbox", { name: /Message @Horsie/ });
    const body = `Status update from e2e ${suffix}`;
    await box.fill(`@API ${body}`);
    await box.press("Enter");
    // Exact match: while sending, the (disabled) composer still holds "@API <body>".
    await expect(main.getByText(body, { exact: true })).toBeVisible();
    await expect(box).toHaveValue("");
    await snap("comms");
  });

  await test.step("resolve an Inbox item and open its Page", async () => {
    const inboxNav = nav.getByRole("button", { name: /^Inbox/ });
    await inboxNav.click();
    await expect(inboxNav).toHaveAttribute("aria-current", "page");
    await expect(nav.getByRole("button", { name: /^Comms/ })).not.toHaveAttribute("aria-current");
    // Each project resolves its own seeded item (scripts/seed-demo-space.py), leaving the
    // page-linked "Approve v2.4 release plan" for the Open Page check.
    const resolvedTitle =
      scheme === "light" ? "Review push deep-link PR" : "Confirm dark-mode color tokens";
    const item = main.getByRole("article").filter({
      has: page.getByRole("heading", { name: resolvedTitle }),
    });
    await item.getByRole("button", { name: "Done", exact: true }).click();
    await expect(main.getByRole("heading", { name: resolvedTitle })).toHaveCount(0);
    await snap("inbox");

    await main.getByRole("button", { name: "Open Page" }).first().click();
    await expect(main.getByText("v2.4 Release Readiness").first()).toBeVisible();
    await expect(inboxNav).not.toHaveAttribute("aria-current");
    await snap("page");
  });

  await test.step("Settings", async () => {
    await nav.getByRole("button", { name: /^Settings/ }).click();
    await expect(page.getByRole("heading", { name: "General", level: 2 })).toBeVisible();
    await expect(page.getByRole("radiogroup", { name: "Theme preference" })).toBeVisible();
    await snap("settings");
    await page.keyboard.press("Escape");
    await expect(nav).toBeVisible();
  });

  await test.step("Quick Switcher", async () => {
    await page.keyboard.press("ControlOrMeta+k");
    const dialog = page.getByRole("dialog", { name: "Quick Switcher" });
    await expect(dialog).toBeVisible();
    await dialog.getByRole("combobox", { name: "Quick switcher search" }).fill("Mobile");
    await snap("switcher");
    await page.keyboard.press("Enter");
    await expect(dialog).toBeHidden();
    await expect(page.getByRole("complementary", { name: "Mobile navigation" })).toBeVisible();
  });

  await test.step("narrow viewport", async () => {
    await page.setViewportSize({ width: 390, height: 844 });
    await expect(main).toBeVisible();
    const overflow = await page.evaluate(
      () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
    );
    expect(overflow, "no horizontal page overflow on a phone-sized viewport").toBeLessThanOrEqual(0);
    await snap("mobile");
  });

  expect(consoleErrors, "browser console errors").toEqual([]);
});
