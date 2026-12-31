import { fireEvent, render, screen, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { HorsieApiClient, HorsieEventStream } from "../api";
import { AppShell, AuthGate } from "../components";
import { AppStoreProvider, RouterProvider, ThemeProvider, useAppStore } from "../state";

function makeMockFetch(authenticated: boolean) {
  return vi.fn<typeof fetch>(async (input) => {
    const url = String(input);
    const json = (data: unknown, status = 200) =>
      new Response(JSON.stringify(data), {
        status,
        headers: { "Content-Type": "application/json" },
      });

    if (url.endsWith("/api/v1/auth/status")) {
      return json({ authRequired: true, authenticated });
    }
    if (url.endsWith("/api/v1/auth/session")) {
      return json({ ok: true });
    }
    if (url.endsWith("/api/v1/spaces")) {
      return json({
        spaces: [
          {
            id: "__horsie_root__",
            name: "Horsie",
            createdAt: "2026-01-01T00:00:00Z",
            computerControlEnabled: false,
            computerControlAllowedApps: [],
            workspaceDir: "/tmp/root",
            isRoot: true,
          },
          {
            id: "sp-dev",
            name: "HorsieDev",
            createdAt: "2026-01-01T00:00:00Z",
            computerControlEnabled: false,
            computerControlAllowedApps: [],
            workspaceDir: "/tmp/dev",
            isRoot: false,
          },
        ],
      });
    }
    if (url.endsWith("/api/v1/bots")) {
      return json({
        bots: [
          {
            id: "bot-dev",
            spaceId: "sp-dev",
            sessionId: "sess-bot-dev",
            name: "Dev Maintainer",
            icon: "🧭",
            thinkingLevel: "Medium",
            botDir: "/tmp/bot",
            autoCompactThreshold: 0,
            paused: false,
            workingHours: { enabled: false, startAt: "09:00", endAt: "18:00", days: [] },
            createdAt: "2026-01-01T00:00:00Z",
            updatedAt: "2026-01-01T00:00:00Z",
            isRunning: true,
          },
        ],
      });
    }
    if (url.endsWith("/api/v1/sessions")) {
      return json({ sessions: [] });
    }
    if (url.includes("/api/v1/user-inbox")) {
      return json({
        openCount: 3,
        items: [
          {
            id: "inb-1",
            spaceId: "sp-dev",
            title: "Approve release",
            summary: "Ready",
            kind: "Approval",
            urgency: "Urgent",
            status: "Open",
            createdAt: "2026-01-01T00:00:00Z",
            updatedAt: "2026-01-01T00:00:00Z",
          },
        ],
      });
    }
    if (url.includes("/api/v1/spaces/sp-dev/view")) {
      return json({
        spaces: [
          {
            id: "__horsie_root__",
            name: "Horsie",
            createdAt: "2026-01-01T00:00:00Z",
            computerControlEnabled: false,
            computerControlAllowedApps: [],
            workspaceDir: "/tmp/root",
            isRoot: true,
          },
          {
            id: "sp-dev",
            name: "HorsieDev",
            createdAt: "2026-01-01T00:00:00Z",
            computerControlEnabled: false,
            computerControlAllowedApps: [],
            workspaceDir: "/tmp/dev",
            isRoot: false,
          },
        ],
        activeSpaceId: "sp-dev",
        sessions: [
          {
            id: "sess-bot-dev",
            spaceId: "sp-dev",
            title: "Maintainer",
            createdAt: "2026-01-01T00:00:00Z",
            updatedAt: "2026-01-01T00:00:00Z",
            providerId: "native",
            modelId: "test",
            target: { type: "Native", value: { providerId: "native", modelId: "test" } },
            messageCount: 1,
            isRunning: false,
          },
          {
            id: "sess-1",
            spaceId: "sp-dev",
            title: "Build Web UX",
            createdAt: "2026-01-01T00:00:00Z",
            updatedAt: "2026-01-01T00:00:00Z",
            providerId: "native",
            modelId: "test",
            target: { type: "Native", value: { providerId: "native", modelId: "test" } },
            messageCount: 4,
            isRunning: false,
          },
        ],
        bots: [
          {
            bot: {
              id: "bot-dev",
              spaceId: "sp-dev",
              sessionId: "sess-bot-dev",
              name: "Dev Maintainer",
              icon: "🧭",
              thinkingLevel: "Medium",
              botDir: "/tmp/bot",
              autoCompactThreshold: 0,
              paused: false,
              workingHours: { enabled: false, startAt: "09:00", endAt: "18:00", days: [] },
              createdAt: "2026-01-01T00:00:00Z",
              updatedAt: "2026-01-01T00:00:00Z",
            },
            unreadInboxCount: 2,
            isRunning: true,
          },
        ],
        openIssueCount: 7,
        settings: {},
        providers: [],
        spaceIssueNumbers: [],
        spaceMemoryDir: "/tmp/dev/memory",
        spacePluginsDir: "/tmp/dev/plugins",
      });
    }
    return json({ code: "not_found", message: `unhandled ${url}` }, 404);
  });
}

function Harness({ authenticated }: { authenticated: boolean }) {
  const client = new HorsieApiClient({ fetchImpl: makeMockFetch(authenticated) });
  const stream = new HorsieEventStream();
  return (
    <ThemeProvider>
      <RouterProvider initialRoute={{ kind: "horsie" }}>
        <AppStoreProvider client={client} stream={stream}>
          <Inner />
        </AppStoreProvider>
      </RouterProvider>
    </ThemeProvider>
  );
}

function Inner() {
  const { authPhase } = useAppStore();
  if (authPhase === "checking") return <div>Checking</div>;
  if (authPhase === "unauthenticated") return <AuthGate />;
  return <AppShell />;
}

describe("AppShell & AuthGate", () => {
  beforeEach(() => {
    window.localStorage.clear();
    window.history.replaceState(null, "", "/hq");
  });

  it("shows AuthGate when unauthenticated and signs in", async () => {
    render(<Harness authenticated={false} />);
    expect(await screen.findByText("Sign in to Horsie")).toBeInTheDocument();

    const input = screen.getByLabelText(/server token/i);
    fireEvent.change(input, { target: { value: "ti_secret_token" } });
    fireEvent.click(screen.getByRole("button", { name: /continue/i }));

    expect(await screen.findByText("HorsieDev")).toBeInTheDocument();
  });

  it("renders 3-column shell, inbox badge, space rail, and supports Cmd+B collapse", async () => {
    render(<Harness authenticated={true} />);

    // Column 1: HQ + Inbox badge + Spaces
    expect(await screen.findByTestId("inbox-badge")).toHaveTextContent("3");
    const spaceBtn = await screen.findByRole("button", { name: /HorsieDev/i });
    fireEvent.click(spaceBtn);

    // Column 2: Space Elements (Maintainer, Issues with open count, Sessions)
    const spaceRail = await screen.findByRole("complementary", { name: /HorsieDev navigation/i });
    expect(await within(spaceRail).findByText("Dev Maintainer")).toBeInTheDocument();
    expect(await within(spaceRail).findByText("Build Web UX")).toBeInTheDocument();
    expect(within(spaceRail).getByText("7")).toBeInTheDocument();

    // Collapse sidebar with Cmd+B -> re-expand button appears in detail header
    fireEvent.keyDown(window, { key: "b", metaKey: true });
    expect(screen.getByRole("button", { name: /expand sidebar/i })).toBeInTheDocument();
    expect(window.localStorage.getItem("horsie_sidebar_collapsed")).toBe("true");

    // Re-expand via header button
    fireEvent.click(screen.getByRole("button", { name: /expand sidebar/i }));
    expect(screen.queryByRole("button", { name: /expand sidebar/i })).not.toBeInTheDocument();
  });

  it("has no Sign Out in the sidebar and one title bar holding the view's title", async () => {
    render(<Harness authenticated={true} />);
    const nav = await screen.findByRole("complementary", { name: "Global navigation" });
    await screen.findByText("HorsieDev");
    // Auth is on, but Sign Out lives in Settings → General only.
    expect(within(nav).queryByRole("button", { name: /sign out/i })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /sign out/i })).not.toBeInTheDocument();

    const header = screen.getByTestId("view-header");
    expect(within(header).getByRole("heading", { level: 1, name: "Horsie" })).toBeInTheDocument();
    expect(within(header).getByRole("button", { name: "Open navigation" })).toBeInTheDocument();
    expect(screen.getAllByRole("heading", { level: 1 })).toHaveLength(1);
  });

  it("opens Quick Switcher on Cmd+K", async () => {
    render(<Harness authenticated={true} />);
    await screen.findByText("HorsieDev");

    fireEvent.keyDown(window, { key: "k", metaKey: true });
    expect(screen.getByRole("dialog", { name: /quick switcher/i })).toBeInTheDocument();
  });

  it("shows an error with Retry when the built-in Horsie bot can't be loaded", async () => {
    // The mock lists no root bot and 404s the root space view.
    render(<Harness authenticated={true} />);
    expect(await screen.findByText(/Couldn't load Horsie/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Retry" })).toBeInTheDocument();
  });

  it("on macOS leaves Ctrl+B / Ctrl+K to a focused text field", async () => {
    const platform = vi.spyOn(window.navigator, "platform", "get").mockReturnValue("MacIntel");
    render(<Harness authenticated={true} />);
    await screen.findByText("HorsieDev");
    const field = document.createElement("textarea");
    document.body.appendChild(field);
    try {
      for (const key of ["b", "k"]) {
        const ev = new KeyboardEvent("keydown", { key, ctrlKey: true, bubbles: true, cancelable: true });
        field.dispatchEvent(ev);
        expect(ev.defaultPrevented).toBe(false);
      }
      expect(screen.queryByRole("button", { name: /expand sidebar/i })).not.toBeInTheDocument();
      expect(screen.queryByRole("dialog", { name: /quick switcher/i })).not.toBeInTheDocument();

      // Cmd+K is not an editing key, so it still opens the switcher from a field.
      fireEvent.keyDown(field, { key: "k", metaKey: true });
      expect(screen.getByRole("dialog", { name: /quick switcher/i })).toBeInTheDocument();
    } finally {
      field.remove();
      platform.mockRestore();
    }
  });
});
