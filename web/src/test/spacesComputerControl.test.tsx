import { StrictMode } from "react";
import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { HorsieApiClient, HorsieEventStream } from "../api";
import type { FullSettings } from "../api/settings";
import { SpacesTab } from "../features/settings/SpacesTab";
import { peekComputerControlSupport } from "../features/settings/computerControlSupport";
import { AppStoreProvider, RouterProvider, ThemeProvider } from "../state";

const SETTINGS: FullSettings = {
  theme: "system",
  thinkingLevel: "Medium",
  permissionMode: "Ask",
  classifier: { timeoutSecs: 10 },
  archiveRetentionDays: 30,
  maxSubagentsPerSession: 4,
};

const SWITCH = { name: "Enable Computer Control for coding sessions" };
const SUPPORTED = { capabilities: { computerControl: true } };
const UNSUPPORTED = { capabilities: { computerControl: false } };
/** A health response that fails with a 500. */
const FAIL = Symbol("fail");

/**
 * A fresh client per test (the capability cache is keyed by client, so nothing leaks between
 * tests). `health` lists the successive health responses; the last one repeats.
 */
function makeClient(health: Array<unknown>, ccEnabled: boolean) {
  const json = (data: unknown, status = 200) =>
    new Response(JSON.stringify(data), { status, headers: { "Content-Type": "application/json" } });
  const queue = [...health];
  const fetchImpl = vi.fn<typeof fetch>(async (input) => {
    const url = String(input);
    if (url.endsWith("/api/v1/auth/status")) return json({ authRequired: false, authenticated: true });
    if (url.endsWith("/api/v1/health")) {
      const next = queue.length > 1 ? queue.shift() : queue[0];
      return next === FAIL ? json({ code: "internal", message: "boom" }, 500) : json(next);
    }
    if (url.endsWith("/api/v1/spaces")) {
      return json({
        spaces: [
          {
            id: "sp-a",
            name: "Alpha",
            createdAt: "2026-01-01T00:00:00Z",
            computerControlEnabled: ccEnabled,
            computerControlAllowedApps: [],
            workspaceDir: "/tmp/sp-a",
            isRoot: false,
            tags: [],
          },
        ],
      });
    }
    if (url.endsWith("/api/v1/bots")) return json({ bots: [] });
    if (url.includes("/api/v1/user-inbox")) return json({ openCount: 0, items: [] });
    if (url.includes("/api/v1/sessions")) return json({ sessions: [] });
    return json({ code: "not_found", message: `unhandled ${url}` }, 404);
  });
  const client = new HorsieApiClient({ fetchImpl });
  const healthCalls = () =>
    fetchImpl.mock.calls.filter(([u]) => String(u).endsWith("/api/v1/health")).length;
  return { client, healthCalls };
}

function renderTab(client: HorsieApiClient) {
  return render(
    <StrictMode>
      <ThemeProvider>
        <RouterProvider initialRoute={{ kind: "horsie" }}>
          <AppStoreProvider client={client} stream={new HorsieEventStream()}>
            <SpacesTab settings={SETTINGS} providers={[]} initialSpaceId="sp-a" />
          </AppStoreProvider>
        </RouterProvider>
      </ThemeProvider>
    </StrictMode>,
  );
}

/**
 * Wait until the health probe the mounted tab started has settled and its state update has
 * rendered. Call right after a mount, while the probe is still in flight: this awaits the same
 * promise the hook subscribed to (so the hook's handler runs first) and never starts a fetch.
 */
async function healthSettled(client: HorsieApiClient) {
  const probe = peekComputerControlSupport(client);
  if (!probe) throw new Error("no health probe in flight");
  await act(async () => {
    await probe.promise.catch(() => {});
  });
}

/** The form is synced from the loaded space (the Name field shows its name). */
async function formLoaded() {
  await waitFor(() => expect(screen.getByLabelText("Name")).toHaveValue("Alpha"));
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  window.localStorage.clear();
  window.history.replaceState(null, "", "/hq");
});

describe("SpacesTab Computer Control visibility", () => {
  it("shows the toggle when the server supports it", async () => {
    const { client } = makeClient([SUPPORTED], false);
    renderTab(client);
    await healthSettled(client);
    const toggle = await screen.findByRole("switch", SWITCH);
    await waitFor(() => expect(toggle).toHaveAttribute("aria-checked", "false"));
  });

  it("hides the toggle when unsupported", async () => {
    const { client } = makeClient([UNSUPPORTED], false);
    renderTab(client);
    await healthSettled(client);
    await formLoaded();
    expect(screen.queryByRole("switch", SWITCH)).not.toBeInTheDocument();
  });

  it("keeps the toggle when unsupported but already enabled", async () => {
    const { client } = makeClient([UNSUPPORTED], true);
    renderTab(client);
    await healthSettled(client);
    await formLoaded();
    await waitFor(() =>
      expect(screen.getByRole("switch", SWITCH)).toHaveAttribute("aria-checked", "true"),
    );
  });

  it("fetches health once per client across StrictMode and remounts", async () => {
    const { client, healthCalls } = makeClient([SUPPORTED], false);
    renderTab(client);
    await healthSettled(client);
    await screen.findByRole("switch", SWITCH);
    expect(healthCalls()).toBe(1);

    cleanup();
    renderTab(client);
    await formLoaded();
    expect(screen.getByRole("switch", SWITCH)).toBeInTheDocument();
    expect(healthCalls()).toBe(1);
  });

  it("re-probes on a mount after the cached result goes stale", async () => {
    const { client, healthCalls } = makeClient([UNSUPPORTED, SUPPORTED], false);
    renderTab(client);
    await healthSettled(client);
    await formLoaded();
    expect(screen.queryByRole("switch", SWITCH)).not.toBeInTheDocument();

    cleanup();
    const now = Date.now();
    vi.spyOn(Date, "now").mockReturnValue(now + 61_000);
    renderTab(client);
    await healthSettled(client);
    expect(await screen.findByRole("switch", SWITCH)).toBeInTheDocument();
    expect(healthCalls()).toBe(2);
  });

  it("retries a failed health fetch on window focus", async () => {
    const { client, healthCalls } = makeClient([FAIL, SUPPORTED], false);
    renderTab(client);
    await healthSettled(client);
    await formLoaded();
    expect(screen.queryByRole("switch", SWITCH)).not.toBeInTheDocument();
    expect(healthCalls()).toBe(1);

    act(() => {
      window.dispatchEvent(new Event("focus"));
    });
    expect(await screen.findByRole("switch", SWITCH)).toBeInTheDocument();
    expect(healthCalls()).toBe(2);
  });

  it("retries a failed health fetch on the next mount", async () => {
    const { client, healthCalls } = makeClient([FAIL, SUPPORTED], false);
    renderTab(client);
    await healthSettled(client);
    await formLoaded();
    expect(screen.queryByRole("switch", SWITCH)).not.toBeInTheDocument();

    cleanup();
    renderTab(client);
    await healthSettled(client);
    expect(await screen.findByRole("switch", SWITCH)).toBeInTheDocument();
    expect(healthCalls()).toBe(2);
  });
});
