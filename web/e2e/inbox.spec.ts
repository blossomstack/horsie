/**
 * User Inbox v2 (#HorsieDev/236): FYI "Got it", a multi-question item answered, and a live tool
 * approval answered from the Inbox. Runs once per colour scheme; each project answers its own
 * seeded items (scripts/seed-demo-space.py) and raises its own approval.
 */
import { expect, test, type APIRequestContext, type Page } from "@playwright/test";

const SCREENSHOT_DIR = "e2e-results/screenshots";

test.describe.configure({ mode: "serial" });

const base = () => process.env.HORSIE_E2E_BASE_URL!;
const auth = () => ({ Authorization: `Bearer ${process.env.HORSIE_E2E_TOKEN}` });

async function api<T>(req: APIRequestContext, method: "GET" | "POST" | "PATCH", path: string, data?: unknown) {
  const res = await req.fetch(`${base()}${path}`, { method, headers: auth(), data });
  expect(res.ok(), `${method} ${path} → ${res.status()} ${await res.text()}`).toBe(true);
  return (await res.json()) as T;
}

async function signIn(page: Page, scheme: string) {
  await page.goto(base());
  await page.getByLabel("Server Token").fill(process.env.HORSIE_E2E_TOKEN!);
  await page.getByRole("button", { name: "Continue" }).click();
  const nav = page.getByRole("complementary", { name: "Global navigation" });
  await expect(nav).toBeVisible();
  await expect(page.locator("html")).toHaveAttribute("data-theme", scheme);
  return nav;
}

interface InboxItem {
  id: string;
  title: string;
  status: string;
  dedupKey?: string;
  answers?: Array<{ questionId: string; optionIds: string[]; otherText?: string }>;
}

test("inbox v2: FYI, multi-question and approval answered from the inbox", async ({ page }, testInfo) => {
  test.setTimeout(180_000);
  const scheme = testInfo.project.name; // "light" | "dark"
  const light = scheme === "light";
  const consoleErrors: string[] = [];
  page.on("console", (msg) => {
    if (msg.type() === "error") consoleErrors.push(`console: ${msg.text()}`);
  });
  page.on("pageerror", (err) => consoleErrors.push(`pageerror: ${err.message}`));
  const snap = (name: string) =>
    page.screenshot({ path: `${SCREENSHOT_DIR}/${scheme}-inbox-v2-${name}.png`, animations: "disabled" });

  const nav = await signIn(page, scheme);
  const main = page.getByRole("main");
  const inboxNav = nav.getByRole("button", { name: /^Inbox/ });
  await inboxNav.click();
  await expect(inboxNav).toHaveAttribute("aria-current", "page");
  const card = (title: string) =>
    main.getByRole("article").filter({ has: page.getByRole("heading", { name: title }) });

  await test.step("FYI: Got it acknowledges", async () => {
    const title = light ? "Nightly build 412 published" : "Staging database migrated";
    const fyi = card(title);
    await expect(fyi.getByText("FYI", { exact: true })).toBeVisible();
    await snap("open");
    await fyi.getByRole("button", { name: "Got it" }).click();
    await expect(main.getByRole("heading", { name: title })).toHaveCount(0);
  });

  await test.step("multi-question item: defaults, keyboard, Other…, note, Submit", async () => {
    const title = light ? "Search service: 2 decisions" : "Billing export: 2 decisions";
    const item = card(title);
    const submit = item.getByRole("button", { name: "Submit", exact: true });
    // The datastore default is preselected; platforms are still unanswered.
    await expect(item.getByRole("radio", { name: /Postgres/ })).toHaveAttribute("aria-checked", "true");
    await expect(submit).toBeDisabled();
    // Focus the platforms question and pick macOS with "1", then Linux by click.
    await item.getByRole("checkbox", { name: /macOS/ }).focus();
    await page.keyboard.press("1");
    await expect(item.getByRole("checkbox", { name: /macOS/ })).toHaveAttribute("aria-checked", "true");
    await item.getByRole("checkbox", { name: /Linux/ }).click();
    await item.getByRole("button", { name: "Other…" }).click();
    await item.getByLabel(/Other answer for Which platforms/).fill("FreeBSD later");
    await item.getByRole("button", { name: "Add note" }).click();
    await item.getByLabel("Note", { exact: true }).fill("ship it");
    await expect(submit).toBeEnabled();
    await snap("question-filled");
    await submit.click();
    await expect(main.getByRole("heading", { name: title })).toHaveCount(0);

    const { items } = await api<{ items: InboxItem[] }>(page.request, "GET", "/api/v1/user-inbox?status=all&limit=200");
    const saved = items.find((i) => i.title === title)!;
    expect(saved.status).toBe("Done");
    expect(saved.answers).toEqual([
      expect.objectContaining({ questionId: "store", optionIds: ["pg"] }),
      expect.objectContaining({ questionId: "targets", optionIds: ["mac", "linux"], otherText: "FreeBSD later" }),
    ]);

    await main.getByRole("tab", { name: /^Done/ }).click();
    const done = card(title);
    await expect(done).toContainText("macOS, Linux, Other: FreeBSD later");
    await expect(done).toContainText("ship it");
    await snap("answered");
    await main.getByRole("tab", { name: /^Open/ }).click();
  });

  await test.step("approval raised by a session is answered from the inbox", async () => {
    const settings = await api<{ permissionMode: string }>(page.request, "GET", "/api/v1/settings");
    await api(page.request, "PATCH", "/api/v1/settings", { permissionMode: "Ask" });
    try {
      const { spaces } = await api<{ spaces: Array<{ id: string; name: string }> }>(
        page.request,
        "GET",
        "/api/v1/spaces",
      );
      const space = spaces.find((s) => s.name === "API")!;
      const session = await api<{ id: string }>(page.request, "POST", "/api/v1/sessions", {
        spaceId: space.id,
        title: `Inbox approval ${scheme}`,
      });
      // The demo provider answers "check files" with a real `bash` call (`ls -la`), which
      // needs approval in Ask mode.
      await api(page.request, "POST", `/api/v1/sessions/${session.id}/messages`, { text: "check files" });

      const approval = main
        .getByRole("article")
        .filter({ has: page.getByRole("button", { name: /^Allow once/ }) })
        .filter({ hasText: "ls -la" });
      await expect(approval).toBeVisible({ timeout: 30_000 });
      await expect(approval.getByText("Approval", { exact: true })).toBeVisible();
      await snap("approval");
      // One click approves; there is no separate Submit.
      await expect(approval.getByRole("button", { name: "Submit", exact: true })).toHaveCount(0);
      await approval.getByRole("button", { name: /^Allow once/ }).click();
      await expect(approval).toHaveCount(0);

      const { items } = await api<{ items: InboxItem[] }>(
        page.request,
        "GET",
        "/api/v1/user-inbox?status=all&limit=200",
      );
      const answered = items.filter(
        (i) => i.dedupKey?.startsWith("approval:") && i.answers?.some((a) => a.optionIds[0] === "allow_once"),
      );
      expect(answered.length).toBeGreaterThan(0);

      // The waiting turn got the decision: the tool ran and the demo summarized it.
      await expect
        .poll(
          async () => {
            const view = await api<{ messages: unknown[] }>(
              page.request,
              "GET",
              `/api/v1/sessions/${session.id}/view`,
            );
            return JSON.stringify(view.messages).includes("Completed `bash`");
          },
          { timeout: 30_000 },
        )
        .toBe(true);

      // In chat: the inline approval allows with one click...
      await page.goto(`${base()}/spaces/${space.id}/sessions/${session.id}`);
      const composer = main.getByRole("textbox", { name: "Message composer" });
      const card = main.getByRole("region", { name: "Tool approval required" });
      await composer.fill("check files again");
      await composer.press("Enter");
      await expect(card).toBeVisible({ timeout: 30_000 });
      // Digits typed in the composer never answer the approval.
      await composer.focus();
      await page.keyboard.press("1");
      await page.keyboard.press("2");
      await expect(composer).toHaveValue("12");
      await expect(card).toBeVisible();
      await expect(card.getByLabel("Reason for denying")).toHaveCount(0);
      await composer.fill("");
      await snap("chat-approval");
      await card.getByRole("button", { name: /^Allow once/ }).click();
      await expect(card).toHaveCount(0);
      await expect(main.getByText(/Completed\s+bash/).first()).toBeVisible({ timeout: 30_000 });
      await expect(main.getByRole("button", { name: "Stop generation" })).toHaveCount(0, { timeout: 30_000 });

      // ...and Stop while an approval is pending ends the turn and clears the card.
      await composer.fill("check files once more");
      await composer.press("Enter");
      await expect(card).toBeVisible({ timeout: 30_000 });
      await main.getByRole("button", { name: "Stop generation" }).click();
      await expect(card).toHaveCount(0, { timeout: 30_000 });
      await expect(main.getByRole("button", { name: "Stop generation" })).toHaveCount(0, { timeout: 30_000 });
    } finally {
      await api(page.request, "PATCH", "/api/v1/settings", { permissionMode: settings.permissionMode });
    }
  });

  expect(consoleErrors).toEqual([]);
});
