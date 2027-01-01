/**
 * Records the ~30 s Web UI walkthrough used for release demos: Spaces → Comms → an
 * interactive Page → Kanban, on the seeded demo data (offline Demo provider, no real keys).
 * Run with `npm run demo:record`; see e2e/demo/README.md for converting the video to MP4.
 */
import { expect, test, type Locator, type Page } from "@playwright/test";
import { writeFileSync } from "node:fs";

const BASE = () => process.env.HORSIE_E2E_BASE_URL!;

/** A visible pointer: Playwright's video doesn't draw the mouse. */
function installCursor(page: Page) {
  return page.addInitScript(() => {
    const add = () => {
      if (document.getElementById("demo-cursor")) return;
      const dot = document.createElement("div");
      dot.id = "demo-cursor";
      dot.innerHTML =
        '<svg width="28" height="28" viewBox="0 0 24 24"><path d="M4 2l16 10.5-7 1.5 4 7.5-3 1.5-4-7.5L4 20z" fill="#111" stroke="#fff" stroke-width="1.5" stroke-linejoin="round"/></svg>';
      Object.assign(dot.style, {
        position: "fixed",
        left: "0",
        top: "0",
        zIndex: "2147483647",
        pointerEvents: "none",
        transform: "translate(-200px, -200px)",
        filter: "drop-shadow(0 1px 2px rgba(0,0,0,.35))",
      });
      document.body.appendChild(dot);
      const move = (e: MouseEvent) => {
        dot.style.transform = `translate(${e.clientX - 4}px, ${e.clientY - 2}px)`;
      };
      window.addEventListener("mousemove", move, true);
      window.addEventListener("dragover", move, true);
    };
    if (document.body) add();
    else document.addEventListener("DOMContentLoaded", add);
  });
}

let mouse = { x: 960, y: 540 };

/** Glides the pointer to the centre of `target` with an ease-in-out curve. */
async function glide(page: Page, target: Locator, ms = 600) {
  await target.scrollIntoViewIfNeeded();
  const box = await target.boundingBox();
  expect(box, "glide target is rendered").not.toBeNull();
  const to = { x: box!.x + box!.width / 2, y: box!.y + box!.height / 2 };
  const from = mouse;
  const start = Date.now();
  for (;;) {
    const t = Math.min(1, (Date.now() - start) / ms);
    const e = t < 0.5 ? 2 * t * t : 1 - (-2 * t + 2) ** 2 / 2;
    await page.mouse.move(from.x + (to.x - from.x) * e, from.y + (to.y - from.y) * e);
    if (t === 1) break;
    await page.waitForTimeout(8);
  }
  mouse = to;
}

async function glideClick(page: Page, target: Locator, pause = 250) {
  await glide(page, target);
  await page.waitForTimeout(pause);
  await page.mouse.click(mouse.x, mouse.y);
}

async function smoothScroll(page: Page, dy: number, ms = 800) {
  const steps = Math.round(ms / 16);
  for (let i = 0; i < steps; i++) {
    await page.mouse.wheel(0, dy / steps);
    await page.waitForTimeout(16);
  }
}

test("web UI walkthrough", async ({ page }, testInfo) => {
  const recordingStart = Date.now();
  const main = page.getByRole("main");
  const nav = page.getByRole("complementary", { name: "Global navigation" });

  // Sign in through the API so the token never appears on screen.
  const auth = await page.request.post(`${BASE()}/api/v1/auth/session`, {
    data: { token: process.env.HORSIE_E2E_TOKEN },
  });
  expect(auth.ok()).toBe(true);
  await page.addInitScript(() => localStorage.setItem("horsie_font_size", "large"));
  await installCursor(page);

  const { spaces } = (await (
    await page.request.get(`${BASE()}/api/v1/spaces`)
  ).json()) as { spaces: Array<{ id: string; name: string }> };
  const webApp = spaces.find((s) => s.name === "WebApp")!;
  const api = spaces.find((s) => s.name === "API")!;

  // The projects share one server: put the issue we drag back at the top of Todo.
  const { issues } = (await (
    await page.request.get(`${BASE()}/api/v1/spaces/${api.id}/issues`)
  ).json()) as { issues: Array<{ id: string; title: string }> };
  const dragged = issues.find((i) => i.title === "Webhook retries with exponential backoff")!;
  const reset = await page.request.post(`${BASE()}/api/v1/issues/${dragged.id}/move`, {
    data: { status: "Todo", position: 0 },
  });
  expect(reset.ok()).toBe(true);

  // 1. Spaces: hop from one project space to another and open a coding session.
  await page.goto(`${BASE()}/spaces/${webApp.id}`);
  await expect(main.getByRole("textbox", { name: "Message composer" })).toBeVisible();
  await page.mouse.move(mouse.x, mouse.y);
  const contentStart = (Date.now() - recordingStart) / 1000;
  await page.waitForTimeout(700);

  await glideClick(page, nav.getByRole("button", { name: "API", exact: true }));
  await page.waitForTimeout(500);
  const sessionLink = page
    .getByRole("complementary", { name: "API navigation" })
    .getByRole("button", { name: "Cursor pagination for /v2/orders", exact: true });
  await glideClick(page, sessionLink);
  await expect(main.getByText("p95 latency for page 500")).toBeVisible();
  await page.waitForTimeout(1000);
  await glideClick(page, main.getByRole("button", { name: /cargo test -p api orders/ }));
  await page.waitForTimeout(1500);

  // 2. Comms: the space bots talk to each other (and to you).
  await glideClick(page, nav.getByRole("button", { name: "Comms" }));
  await expect(main.getByText("Cursor pagination is in review")).toBeVisible();
  await glide(page, main.getByText("How close is the VoiceOver fix?"), 1000);
  await page.waitForTimeout(1300);

  // 3. An interactive Page, opened from the For Me inbox.
  await glideClick(page, nav.getByRole("button", { name: /^Inbox/ }));
  await expect(main.getByRole("heading", { name: "Approve v2.4 release plan" })).toBeVisible();
  await page.waitForTimeout(600);
  await glideClick(page, main.getByRole("button", { name: "Open Page" }));
  await expect(main.getByRole("heading", { name: "v2.4 Release Readiness", level: 2 })).toBeVisible();
  await page.waitForTimeout(800);
  await glide(page, main.getByText("Ready to tag"), 500);
  await smoothScroll(page, 420, 800);
  await glideClick(page, main.getByRole("radio", { name: /^Ship today/ }), 200);
  await page.waitForTimeout(400);
  const note = main.getByRole("textbox", { name: "Additional note (optional)" });
  await glideClick(page, note, 150);
  await page.keyboard.type("Ship web + API now; Mobile follows in 2.4.1.", { delay: 25 });
  await page.waitForTimeout(700);

  // 4. Kanban: move an issue along and open it.
  await glideClick(
    page,
    page.getByRole("complementary", { name: "API navigation" }).getByRole("button", { name: /^Issues/ }),
  );
  const todo = main.getByRole("region", { name: "Todo column" });
  const inProgress = main.getByRole("region", { name: "In Progress column" });
  await expect(todo).toBeVisible();
  await page.waitForTimeout(700);
  const card = todo.getByText("Webhook retries with exponential backoff");
  await glide(page, card);
  await page.waitForTimeout(200);
  await page.mouse.down();
  await glide(page, inProgress, 900);
  await page.waitForTimeout(150);
  await page.mouse.up();
  await expect(inProgress.getByText("Webhook retries with exponential backoff")).toBeVisible();
  await page.waitForTimeout(800);
  await glideClick(page, main.getByText("Cursor-based pagination for /v2/orders"));
  await page.waitForTimeout(2200);

  const contentEnd = (Date.now() - recordingStart) / 1000;
  writeFileSync(
    testInfo.outputPath("timing.json"),
    JSON.stringify({ contentStart, contentEnd }),
  );
});
