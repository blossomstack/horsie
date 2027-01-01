import { fireEvent, render, screen, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { HorsieApiClient, HorsieEventStream } from "../api";
import { AppShell, AuthGate } from "../components";
import {
  AppStoreProvider,
  GLOBAL_RAIL_STORAGE_KEY,
  LEGACY_SIDEBAR_STORAGE_KEY,
  nextRailCollapse,
  RouterProvider,
  SPACE_RAIL_STORAGE_KEY,
  ThemeProvider,
  useAppStore,
} from "../state";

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

    // Cmd+B on a space route collapses the global rail first; the space rail stays open.
    fireEvent.keyDown(window, { key: "b", metaKey: true });
    expect(screen.queryByRole("complementary", { name: "Global navigation" })).not.toBeInTheDocument();
    expect(screen.getByRole("complementary", { name: /HorsieDev navigation/i })).toBeInTheDocument();
    expect(window.localStorage.getItem(GLOBAL_RAIL_STORAGE_KEY)).toBe("true");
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
      expect(screen.queryByRole("button", { name: /expand global sidebar/i })).not.toBeInTheDocument();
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

describe("independent Global / Space sidebars", () => {
  const GLOBAL = { name: "Global navigation" };
  const SPACE = { name: "HorsieDev navigation" };
  const cmdB = () => fireEvent.keyDown(window, { key: "b", metaKey: true });
  const header = () => screen.getByTestId("view-header");
  const spaceHeaderBtn = (name: string) =>
    within(screen.getByRole("complementary", SPACE)).queryByRole("button", { name });
  const headerBtn = (name: string) => within(header()).queryByRole("button", { name });

  /** Asserts which rails are rendered and where every restore button sits. */
  function expectRails(globalOpen: boolean, spaceOpen: boolean | null) {
    const g = screen.queryByRole("complementary", GLOBAL);
    const s = screen.queryByRole("complementary", SPACE);
    if (globalOpen) expect(g).toBeInTheDocument();
    else expect(g).not.toBeInTheDocument();
    if (spaceOpen) expect(s).toBeInTheDocument();
    else expect(s).not.toBeInTheDocument();

    const onSpaceRoute = spaceOpen !== null;
    // Global restore: in the space rail header when it's open, otherwise in the view header.
    if (spaceOpen) {
      expect(Boolean(spaceHeaderBtn("Expand global sidebar"))).toBe(!globalOpen);
      expect(headerBtn("Expand global sidebar")).toBeNull();
    } else {
      expect(Boolean(headerBtn("Expand global sidebar"))).toBe(!globalOpen);
    }
    expect(Boolean(headerBtn("Expand space sidebar"))).toBe(onSpaceRoute && !spaceOpen);
  }

  async function openSpace() {
    fireEvent.click(await screen.findByRole("button", { name: /HorsieDev/i }));
    await screen.findByRole("complementary", SPACE);
  }

  beforeEach(() => {
    window.localStorage.clear();
    window.history.replaceState(null, "", "/hq");
  });

  it("collapses only the global rail and restores it from the space rail header", async () => {
    render(<Harness authenticated={true} />);
    await openSpace();
    expectRails(true, true);

    fireEvent.click(screen.getByRole("button", { name: "Collapse global sidebar" }));
    expectRails(false, true);
    expect(window.localStorage.getItem(GLOBAL_RAIL_STORAGE_KEY)).toBe("true");
    expect(window.localStorage.getItem(SPACE_RAIL_STORAGE_KEY)).toBe("false");

    fireEvent.click(spaceHeaderBtn("Expand global sidebar")!);
    expectRails(true, true);
    expect(window.localStorage.getItem(GLOBAL_RAIL_STORAGE_KEY)).toBe("false");
  });

  it("collapses only the space rail and restores it from the view header", async () => {
    render(<Harness authenticated={true} />);
    await openSpace();

    fireEvent.click(screen.getByRole("button", { name: "Collapse space sidebar" }));
    expectRails(true, false);
    expect(window.localStorage.getItem(SPACE_RAIL_STORAGE_KEY)).toBe("true");
    expect(window.localStorage.getItem(GLOBAL_RAIL_STORAGE_KEY)).toBe("false");

    fireEvent.click(headerBtn("Expand space sidebar")!);
    expectRails(true, true);
  });

  it("collapses both in either order and restores each independently", async () => {
    render(<Harness authenticated={true} />);
    await openSpace();

    // Space first, then global.
    fireEvent.click(screen.getByRole("button", { name: "Collapse space sidebar" }));
    fireEvent.click(screen.getByRole("button", { name: "Collapse global sidebar" }));
    expectRails(false, false);

    // Restore global alone: space stays collapsed.
    fireEvent.click(headerBtn("Expand global sidebar")!);
    expectRails(true, false);

    fireEvent.click(headerBtn("Expand space sidebar")!);
    expectRails(true, true);

    // Global first, then space.
    fireEvent.click(screen.getByRole("button", { name: "Collapse global sidebar" }));
    expectRails(false, true);
    fireEvent.click(screen.getByRole("button", { name: "Collapse space sidebar" }));
    expectRails(false, false);

    // Restore space alone: global stays collapsed, its restore moves to the space rail.
    fireEvent.click(headerBtn("Expand space sidebar")!);
    expectRails(false, true);
    fireEvent.click(spaceHeaderBtn("Expand global sidebar")!);
    expectRails(true, true);
  });

  it("on HQ routes only the global rail collapses; the view header restores it", async () => {
    window.localStorage.setItem(SPACE_RAIL_STORAGE_KEY, "true");
    render(<Harness authenticated={true} />);
    await screen.findByText("HorsieDev");
    expectRails(true, null);

    fireEvent.click(screen.getByRole("button", { name: "Collapse global sidebar" }));
    expectRails(false, null);
    fireEvent.click(headerBtn("Expand global sidebar")!);
    expectRails(true, null);
  });

  it("⌘B toggles the global rail on HQ routes", async () => {
    render(<Harness authenticated={true} />);
    await screen.findByText("HorsieDev");

    cmdB();
    expectRails(false, null);
    expect(window.localStorage.getItem(GLOBAL_RAIL_STORAGE_KEY)).toBe("true");
    cmdB();
    expectRails(true, null);
    expect(window.localStorage.getItem(GLOBAL_RAIL_STORAGE_KEY)).toBe("false");
  });

  it("⌘B steps the rails one by one on space routes", async () => {
    render(<Harness authenticated={true} />);
    await openSpace();

    cmdB();
    expectRails(false, true);
    cmdB();
    expectRails(false, false);
    cmdB();
    expectRails(true, true);

    // From a click-made state (space only collapsed), ⌘B collapses the rest.
    fireEvent.click(screen.getByRole("button", { name: "Collapse space sidebar" }));
    cmdB();
    expectRails(false, false);
  });

  it("restores persisted state on load", async () => {
    window.localStorage.setItem(GLOBAL_RAIL_STORAGE_KEY, "false");
    window.localStorage.setItem(SPACE_RAIL_STORAGE_KEY, "true");
    render(<Harness authenticated={true} />);
    await screen.findByText("HorsieDev");
    fireEvent.click(screen.getByRole("button", { name: /HorsieDev/i }));
    await screen.findByRole("button", { name: "Expand space sidebar" });
    expectRails(true, false);
  });

  it("migrates the legacy collapsed flag to both rails collapsed", async () => {
    window.localStorage.setItem(LEGACY_SIDEBAR_STORAGE_KEY, "true");
    render(<Harness authenticated={true} />);
    await screen.findByRole("button", { name: "Expand global sidebar" });
    expectRails(false, null);
    expect(window.localStorage.getItem(LEGACY_SIDEBAR_STORAGE_KEY)).toBeNull();
    expect(window.localStorage.getItem(GLOBAL_RAIL_STORAGE_KEY)).toBe("true");
    expect(window.localStorage.getItem(SPACE_RAIL_STORAGE_KEY)).toBe("true");
  });

  it("migrates the legacy expanded flag to both rails open", async () => {
    window.localStorage.setItem(LEGACY_SIDEBAR_STORAGE_KEY, "false");
    render(<Harness authenticated={true} />);
    await screen.findByRole("complementary", GLOBAL);
    expect(window.localStorage.getItem(LEGACY_SIDEBAR_STORAGE_KEY)).toBeNull();
    expect(window.localStorage.getItem(GLOBAL_RAIL_STORAGE_KEY)).toBe("false");
    expect(window.localStorage.getItem(SPACE_RAIL_STORAGE_KEY)).toBe("false");
  });

  it("nextRailCollapse covers every state", () => {
    const s = (global: boolean, space: boolean) => ({ global, space });
    // HQ: toggle global only, leave space untouched.
    expect(nextRailCollapse(s(false, true), false)).toEqual(s(true, true));
    expect(nextRailCollapse(s(true, false), false)).toEqual(s(false, false));
    // Space route cycle.
    expect(nextRailCollapse(s(false, false), true)).toEqual(s(true, false));
    expect(nextRailCollapse(s(true, false), true)).toEqual(s(true, true));
    expect(nextRailCollapse(s(true, true), true)).toEqual(s(false, false));
    expect(nextRailCollapse(s(false, true), true)).toEqual(s(true, true));
  });
});
