import { render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { HorsieApiClient, HorsieEventStream } from "../api";
import type { FullSettings } from "../api/settings";
import { SpacesTab } from "../features/settings/SpacesTab";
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

function renderTab(health: unknown, ccEnabled: boolean) {
  const json = (data: unknown, status = 200) =>
    new Response(JSON.stringify(data), { status, headers: { "Content-Type": "application/json" } });
  const fetchImpl = vi.fn<typeof fetch>(async (input) => {
    const url = String(input);
    if (url.endsWith("/api/v1/auth/status")) return json({ authRequired: false, authenticated: true });
    if (url.endsWith("/api/v1/health")) return json(health);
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
  render(
    <ThemeProvider>
      <RouterProvider initialRoute={{ kind: "horsie" }}>
        <AppStoreProvider client={new HorsieApiClient({ fetchImpl })} stream={new HorsieEventStream()}>
          <SpacesTab settings={SETTINGS} providers={[]} initialSpaceId="sp-a" />
        </AppStoreProvider>
      </RouterProvider>
    </ThemeProvider>,
  );
  return fetchImpl;
}

async function healthFetched(fetchImpl: ReturnType<typeof renderTab>) {
  await waitFor(() =>
    expect(fetchImpl.mock.calls.some(([u]) => String(u).endsWith("/api/v1/health"))).toBe(true),
  );
  await new Promise((r) => setTimeout(r, 20));
}

beforeEach(() => {
  window.localStorage.clear();
  window.history.replaceState(null, "", "/hq");
});

describe("SpacesTab Computer Control visibility", () => {
  it("shows the toggle when the server supports it", async () => {
    renderTab({ capabilities: { computerControl: true } }, false);
    expect(await screen.findByRole("switch", SWITCH)).toBeInTheDocument();
  });

  it("hides the toggle when unsupported", async () => {
    const f = renderTab({ capabilities: { computerControl: false } }, false);
    await screen.findByLabelText("Name");
    await healthFetched(f);
    expect(screen.queryByRole("switch", SWITCH)).not.toBeInTheDocument();
  });

  it("keeps the toggle when unsupported but already enabled", async () => {
    const f = renderTab({ capabilities: { computerControl: false } }, true);
    await healthFetched(f);
    expect(await screen.findByRole("switch", SWITCH)).toHaveAttribute("aria-checked", "true");
  });
});
