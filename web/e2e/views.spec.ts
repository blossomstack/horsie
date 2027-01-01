/**
 * Every view inside the app shell, at desktop and phone widths: one title bar per view (the
 * shell's `view-header`, holding the breadcrumb/title and the view's own actions), plus the UI
 * text size setting at its extremes. Screenshots land in e2e-results/screenshots/views-*.png.
 */
import { expect, test, type Page } from "@playwright/test";

const SCREENSHOT_DIR = "e2e-results/screenshots";
const BASE = () => process.env.HORSIE_E2E_BASE_URL!;
const AUTH = () => ({ Authorization: `Bearer ${process.env.HORSIE_E2E_TOKEN}` });

const VIEWPORTS = [
  { name: "desktop", width: 1440, height: 900 },
  { name: "phone", width: 390, height: 844 },
] as const;

interface ViewCase {
  name: string;
  path: string;
  title: string | RegExp;
  ready: (page: Page) => ReturnType<Page["getByRole"]>;
}

async function getJson<T>(page: Page, path: string): Promise<T> {
  const res = await page.request.get(`${BASE()}${path}`, { headers: AUTH() });
  expect(res.ok(), `GET ${path}`).toBe(true);
  return (await res.json()) as T;
}

/** The element's box lies fully inside the viewport horizontally (tappable on a phone). */
async function expectInsideViewport(page: Page, locator: ReturnType<Page["getByRole"]>, what: string) {
  const box = await locator.boundingBox();
  const width = page.viewportSize()!.width;
  expect(box, `${what} is rendered`).not.toBeNull();
  expect(box!.x, `${what} left edge on screen`).toBeGreaterThanOrEqual(0);
  expect(box!.x + box!.width, `${what} right edge on screen`).toBeLessThanOrEqual(width);
}

/** Opens the composer's model/thinking popover and checks it (and its first option) is on screen. */
async function checkModelPopover(page: Page, snapName: () => Promise<unknown>) {
  const main = page.getByRole("main");
  await main.getByRole("button", { name: "Select model and thinking level" }).click();
  const popover = page.getByTestId("model-popover");
  await expect(popover).toBeVisible();
  await expectInsideViewport(page, popover, "model popover");
  await expectInsideViewport(page, popover.getByRole("button", { name: "Off", exact: true }), "'Off'");
  await snapName();
  await page.keyboard.press("Escape");
  await expect(popover).toBeHidden();
}

async function login(page: Page) {
  await page.goto(BASE() + "/");
  await page.getByLabel("Server Token").fill(process.env.HORSIE_E2E_TOKEN!);
  await page.getByRole("button", { name: "Continue" }).click();
  await expect(page.getByRole("main")).toBeVisible();
}

async function resolveViews(page: Page): Promise<ViewCase[]> {
  const { spaces } = await getJson<{ spaces: Array<{ id: string; name: string }> }>(
    page,
    "/api/v1/spaces",
  );
  const api = spaces.find((s) => s.name === "API");
  expect(api, "demo seed has an API space").toBeTruthy();
  const spaceId = api!.id;
  const { bots } = await getJson<{ bots: Array<{ sessionId: string; name: string }> }>(
    page,
    `/api/v1/bots?space_id=${spaceId}`,
  );
  const botSessions = new Set(bots.map((b) => b.sessionId));
  const { sessions } = await getJson<{ sessions: Array<{ id: string; title?: string }> }>(
    page,
    `/api/v1/sessions?space_id=${spaceId}`,
  );
  const session = sessions.find((s) => !botSessions.has(s.id) && s.title);
  expect(session, "demo seed has a titled coding session").toBeTruthy();
  const { pages } = await getJson<{ pages: Array<{ id: string; title: string }> }>(
    page,
    `/api/v1/spaces/${spaceId}/pages`,
  );
  expect(pages.length, "demo seed has a page").toBeGreaterThan(0);
  const composer = (p: Page) => p.getByRole("main").getByRole("textbox", { name: "Message composer" });

  return [
    { name: "horsie", path: "/hq", title: "Horsie", ready: composer },
    {
      name: "inbox",
      path: "/inbox",
      title: "Inbox",
      ready: (p) => p.getByRole("tablist", { name: "Inbox status filter" }),
    },
    {
      name: "comms",
      path: "/comms",
      title: "Comms",
      ready: (p) => p.getByRole("main").getByRole("textbox", { name: /Message @Horsie/ }),
    },
    { name: "maintainer", path: `/spaces/${spaceId}`, title: bots[0]?.name ?? /Maintainer/, ready: composer },
    {
      name: "session",
      path: `/spaces/${spaceId}/sessions/${session!.id}`,
      title: session!.title!,
      ready: composer,
    },
    {
      name: "issues",
      path: `/spaces/${spaceId}/issues`,
      title: "Issues",
      ready: (p) => p.getByRole("region", { name: "Todo column" }),
    },
    {
      name: "page",
      path: `/spaces/${spaceId}/pages/${pages[0].id}`,
      title: pages[0].title,
      ready: (p) => p.getByRole("button", { name: /Ask Q&A/ }),
    },
  ];
}

test("one title bar per view, phone and desktop, and the UI text size", async ({ page }, testInfo) => {
  test.setTimeout(240_000);
  const scheme = testInfo.project.name;
  const consoleErrors: string[] = [];
  page.on("console", (msg) => {
    if (msg.type() === "error") consoleErrors.push(`console: ${msg.text()}`);
  });
  page.on("pageerror", (err) => consoleErrors.push(`pageerror: ${err.message}`));
  const snap = (name: string) =>
    page.screenshot({ path: `${SCREENSHOT_DIR}/views-${scheme}-${name}.png`, animations: "disabled" });

  await login(page);
  const views = await resolveViews(page);

  for (const vp of VIEWPORTS) {
    await page.setViewportSize({ width: vp.width, height: vp.height });
    for (const view of views) {
      await test.step(`${vp.name} ${view.name}`, async () => {
        await page.goto(BASE() + view.path);
        await expect(view.ready(page).first()).toBeVisible();
        const header = page.getByTestId("view-header");
        await expect(header).toHaveCount(1);
        await expect(header.getByRole("heading", { level: 1 })).toHaveCount(1);
        await expect(header.getByRole("heading", { level: 1 })).toContainText(view.title);
        // The view must not stack a second title bar of its own under the shell's.
        await expect(page.getByRole("main").locator("header:not([data-testid=view-header]) h1")).toHaveCount(0);
        if (vp.name === "phone") {
          await expect(header.getByRole("button", { name: "Open navigation" })).toBeVisible();
          const box = await header.boundingBox();
          expect(box!.width, "title bar fits the phone width").toBeLessThanOrEqual(vp.width);
          const overflow = await page.evaluate(
            () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
          );
          expect(overflow, `no horizontal overflow in ${view.name}`).toBeLessThanOrEqual(0);
        }
        // Connection status: visible text once the bar is 48rem wide (1440px with both rails
        // open), screen-reader text otherwise.
        const live = header.getByTestId("live-status");
        await expect(live).toHaveText(/^(Live|Syncing|Offline)$/);
        if (vp.name === "desktop") await expect(live).toBeVisible();
        else await expect(live).toHaveCSS("position", "absolute");
        await snap(`${vp.name}-${view.name}`);
        if (vp.name === "phone" && ["horsie", "maintainer", "session"].includes(view.name)) {
          await checkModelPopover(page, () => snap(`${vp.name}-${view.name}-model`));
        }
        const more = header.getByRole("button", { name: "More actions" });
        if (vp.name === "phone" && (await more.isVisible())) {
          await more.click();
          await expect(page.getByTestId("view-header-overflow")).toBeVisible();
          await snap(`${vp.name}-${view.name}-menu`);
          await page.keyboard.press("Escape");
          await expect(page.getByTestId("view-header-overflow")).toBeHidden();
        }
        if (vp.name === "phone" && view.name === "issues") {
          // `/` focuses the dedicated Kanban filter bar directly on phone.
          await page.locator("body").click({ position: { x: 5, y: vp.height - 5 } });
          await page.keyboard.press("/");
          await expect(page.getByRole("textbox", { name: "Search issues" })).toBeFocused();
          await page.keyboard.press("Escape");
          await page.keyboard.press("Escape");
          // Open the overflow menu (quick-add) and verify on-screen keyboard height shrink keeps it open.
          await more.click();
          await expect(page.getByTestId("view-header-overflow")).toBeVisible();
          const quickAdd = page.getByRole("textbox", { name: "Quick add issue to Todo" });
          await quickAdd.focus();
          await page.setViewportSize({ width: vp.width, height: 480 });
          await page.waitForTimeout(150);
          await expect(page.getByTestId("view-header-overflow")).toBeVisible();
          await expect(quickAdd).toBeFocused();
          // Crossing to a wide bar closes it, so narrowing again doesn't bring back a stale menu.
          await page.setViewportSize({ width: 1440, height: vp.height });
          await expect(header.getByRole("button", { name: "More actions" })).toBeHidden();
          // (The hidden button is out of the accessibility tree, so select it by attribute.)
          await expect(header.locator('[aria-label="More actions"]')).toHaveAttribute("aria-expanded", "false");
          await page.setViewportSize({ width: vp.width, height: vp.height });
          await expect(header.getByRole("button", { name: "More actions" })).toHaveAttribute("aria-expanded", "false");
          await expect(page.getByTestId("view-header-overflow")).toBeHidden();
        }
      });
    }
    await test.step(`${vp.name} settings`, async () => {
      await page.goto(BASE() + "/settings");
      await expect(page.getByRole("radiogroup", { name: "Theme preference" })).toBeVisible();
      await snap(`${vp.name}-settings`);
    });
  }

  await test.step("sidebar has no Sign Out; Settings → General keeps it", async () => {
    await page.setViewportSize({ width: 1440, height: 900 });
    await page.goto(BASE() + "/hq");
    const nav = page.getByRole("complementary", { name: "Global navigation" });
    await expect(nav).toBeVisible();
    await expect(nav.getByRole("button", { name: "Sign Out" })).toHaveCount(0);
    await page.goto(BASE() + "/settings/general");
    await expect(page.getByRole("button", { name: "Sign Out" })).toBeVisible();
  });

  await test.step("collapsed sidebar: expand button lives in the title bar", async () => {
    await page.goto(BASE() + "/hq");
    await page.getByRole("button", { name: "Collapse global sidebar" }).click();
    const header = page.getByTestId("view-header");
    await expect(header.getByRole("button", { name: "Expand global sidebar" })).toBeVisible();
    await snap("desktop-collapsed");
    await header.getByRole("button", { name: "Expand global sidebar" }).click();
    await expect(page.getByRole("complementary", { name: "Global navigation" })).toBeVisible();
  });

  await test.step("settings fail to load: Appearance and Sign Out stay reachable", async () => {
    await page.route("**/api/v1/settings", (route) =>
      route.fulfill({ status: 500, contentType: "application/json", body: '{"code":"internal","message":"boom"}' }),
    );
    await page.goto(BASE() + "/settings/general");
    const control = page.getByRole("radiogroup", { name: "Text size" });
    await expect(control).toBeVisible();
    await expect(page.getByRole("radiogroup", { name: "Theme preference" })).toBeVisible();
    await expect(page.getByRole("button", { name: "Sign Out" })).toBeVisible();
    await control.getByRole("radio", { name: "Large", exact: true }).click();
    await expect(page.locator("html")).toHaveAttribute("data-font-size", "large");
    await snap("settings-load-failed");
    await control.getByRole("radio", { name: "Default" }).click();
    await expect(page.locator("html")).not.toHaveAttribute("data-font-size", /.*/);
    await page.unroute("**/api/v1/settings");
    // The forced 500 is logged by the browser; it is expected here.
    for (let i = consoleErrors.length - 1; i >= 0; i--) {
      if (/status of 500/.test(consoleErrors[i])) consoleErrors.splice(i, 1);
    }
  });

  const rootFontPx = () =>
    page.evaluate(() => parseFloat(getComputedStyle(document.documentElement).fontSize));

  await test.step("text size: extremes scale the whole UI and persist without a flash", async () => {
    const sizes = [
      { label: "Small", px: 14 },
      { label: "Extra large", px: 20 },
    ];
    // Root font-size when React first puts content into #root, i.e. the first painted frame.
    await page.addInitScript(() => {
      const w = window as unknown as { __firstPaintFontPx?: number };
      new MutationObserver((_, obs) => {
        const root = document.getElementById("root");
        if (root && root.childElementCount > 0) {
          w.__firstPaintFontPx = parseFloat(getComputedStyle(document.documentElement).fontSize);
          obs.disconnect();
        }
      }).observe(document, { childList: true, subtree: true });
    });
    for (const size of sizes) {
      await page.goto(BASE() + "/settings/general");
      const control = page.getByRole("radiogroup", { name: "Text size" });
      await control.getByRole("radio", { name: size.label }).click();
      await expect(control.getByRole("radio", { name: size.label })).toHaveAttribute("aria-checked", "true");
      expect(await rootFontPx()).toBe(size.px);
      await snap(`font-${size.label === "Small" ? "small" : "xlarge"}-settings`);

      for (const view of views.filter((v) => ["session", "issues"].includes(v.name))) {
        await page.goto(BASE() + view.path);
        await expect(view.ready(page).first()).toBeVisible();
        expect(await page.evaluate(() => (window as unknown as { __firstPaintFontPx?: number }).__firstPaintFontPx)).toBe(size.px);
        // Composer text follows the setting too (it used to be a fixed px size).
        const composer = page.getByRole("main").getByRole("textbox", { name: "Message composer" });
        if (view.name === "session") {
          const composerPx = await composer.evaluate((el) => parseFloat(getComputedStyle(el).fontSize));
          expect(composerPx).toBeGreaterThan(size.px === 20 ? 15 : 10);
          expect(composerPx).toBeLessThan(size.px === 20 ? 20 : 13);
        }
        await snap(`font-${size.label === "Small" ? "small" : "xlarge"}-${view.name}`);
      }
      await page.setViewportSize({ width: 390, height: 844 });
      await page.goto(BASE() + views.find((v) => v.name === "session")!.path);
      await expect(views[0].ready(page).first()).toBeVisible();
      await snap(`font-${size.label === "Small" ? "small" : "xlarge"}-phone-session`);
      await checkModelPopover(page, () =>
        snap(`font-${size.label === "Small" ? "small" : "xlarge"}-phone-model`),
      );
      await page.setViewportSize({ width: 1440, height: 900 });
    }
    await page.goto(BASE() + "/settings/general");
    await page.getByRole("radiogroup", { name: "Text size" }).getByRole("radio", { name: "Default" }).click();
    expect(await rootFontPx()).toBe(16);
  });

  expect(consoleErrors, "browser console errors").toEqual([]);
});
