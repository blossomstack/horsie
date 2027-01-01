import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { useEffect, useRef } from "react";
import { afterEach, beforeEach, describe, expect, it, vi, type MockInstance } from "vitest";
import { HorsieApiClient, HorsieEventStream, type Bot } from "../api";
import type { FullSettings, ProviderConfig } from "../api/settings";
import {
  createBotGeneralDraft,
  isBotGeneralDraftDirty,
  rebaseBotGeneralDraft,
} from "../features/settings/botSubTabs";
import { RuntimeAuthPanel } from "../features/settings/ExternalAgentsTab";
import { createProviderDraft, rebaseProviderDraft } from "../features/settings/ProvidersTab";
import { SettingsView } from "../features/settings/SettingsView";
import { SpacesTab } from "../features/settings/SpacesTab";
import { QuickSwitcher } from "../features/switcher/QuickSwitcher";
import {
  AppStoreProvider,
  RouterProvider,
  ThemeProvider,
  useAppStore,
  useRouter,
  type AppRoute,
} from "../state";

const SETTINGS: FullSettings = {
  theme: "system",
  thinkingLevel: "Medium",
  permissionMode: "Ask",
  classifier: { timeoutSecs: 10 },
  archiveRetentionDays: 30,
  maxSubagentsPerSession: 4,
};

function space(id: string, name: string, isRoot = false) {
  return {
    id,
    name,
    createdAt: "2026-01-01T00:00:00Z",
    computerControlEnabled: false,
    computerControlAllowedApps: [],
    workspaceDir: `/tmp/${id}`,
    isRoot,
    tags: [],
  };
}

interface Calls {
  sessions: number;
  spaces: number;
  createdIssues: Array<{ url: string; body: { title: string } }>;
  deletes: string[];
}

/** Returns fresh objects on every call, like the real server. */
function makeFetch(calls: Calls) {
  return vi.fn<typeof fetch>(async (input, init) => {
    const url = String(input);
    const method = init?.method ?? "GET";
    const json = (data: unknown, status = 200) =>
      new Response(JSON.stringify(data), { status, headers: { "Content-Type": "application/json" } });
    if (url.endsWith("/api/v1/auth/status")) return json({ authRequired: false, authenticated: true });
    if (url.endsWith("/api/v1/spaces")) {
      calls.spaces++;
      return json({
        spaces: [space("__root__", "Horsie", true), space("sp-a", "Alpha"), space("sp-b", "Beta")],
      });
    }
    if (url.endsWith("/api/v1/health")) return json({ status: "ok", capabilities: { computerControl: true } });
    if (url.endsWith("/api/v1/bots")) return json({ bots: [] });
    if (url.includes("/api/v1/user-inbox")) return json({ openCount: 0, items: [] });
    if (url.includes("/api/v1/sessions")) {
      calls.sessions++;
      return json({ sessions: [] });
    }
    if (url.includes("/board")) return json({ spaceId: "x", issues: [] });
    if (url.includes("/pages")) return json({ pages: [] });
    if (url.endsWith("/api/v1/settings")) return json(SETTINGS);
    if (url.endsWith("/api/v1/providers")) return json({ providers: [] });
    if (url.includes("/api/v1/secrets/policies")) return json({ policies: [] });
    if (url.includes("/external-agents/claude-code/auth")) {
      if (method === "DELETE") {
        calls.deletes.push(url);
        return json({ tokenConfigured: false });
      }
      return json({ tokenConfigured: true });
    }
    if (/\/api\/v1\/spaces\/[^/]+\/issues$/.test(url) && method === "POST") {
      const body = JSON.parse(String(init?.body));
      calls.createdIssues.push({ url, body });
      return json({
        id: "iss-new",
        spaceId: "sp-a",
        number: 1,
        title: body.title,
        description: "",
        status: "Todo",
        position: 0,
        imagePaths: [],
        createdAt: "2026-01-01T00:00:00Z",
        updatedAt: "2026-01-01T00:00:00Z",
      });
    }
    return json({ code: "not_found", message: `unhandled ${url}` }, 404);
  });
}

function newCalls(): Calls {
  return { sessions: 0, spaces: 0, createdIssues: [], deletes: [] };
}

let currentRoute: AppRoute = { kind: "horsie" };

/** Test controls: a refresh button (simulates SSE-driven store refreshes) and route capture. */
function Controls({ openSwitcher = false }: { openSwitcher?: boolean }) {
  const { refreshAll, authPhase, spaces, setQuickSwitcherOpen } = useAppStore();
  const { route } = useRouter();
  const opened = useRef(false);
  useEffect(() => {
    currentRoute = route;
  }, [route]);
  useEffect(() => {
    if (openSwitcher && !opened.current && authPhase === "authenticated" && spaces.length > 0) {
      opened.current = true;
      setQuickSwitcherOpen(true);
    }
  }, [openSwitcher, authPhase, spaces, setQuickSwitcherOpen]);
  return (
    <button type="button" onClick={() => void refreshAll()}>
      store refresh
    </button>
  );
}

function renderWith(calls: Calls, children: React.ReactNode, initialRoute: AppRoute = { kind: "horsie" }) {
  const client = new HorsieApiClient({ fetchImpl: makeFetch(calls) });
  return render(
    <ThemeProvider>
      <RouterProvider initialRoute={initialRoute}>
        <AppStoreProvider client={client} stream={new HorsieEventStream()}>
          {children}
        </AppStoreProvider>
      </RouterProvider>
    </ThemeProvider>,
  );
}

let confirmSpy: MockInstance<(message?: string) => boolean>;

beforeEach(() => {
  window.localStorage.clear();
  window.history.replaceState(null, "", "/hq");
  currentRoute = { kind: "horsie" };
  confirmSpy = vi.spyOn(window, "confirm").mockReturnValue(true);
});

afterEach(() => {
  confirmSpy.mockRestore();
});

describe("SpacesTab form vs. store refreshes", () => {
  it("keeps unsaved edits when the store replaces the space object with the same id", async () => {
    const calls = newCalls();
    renderWith(
      calls,
      <>
        <Controls />
        <SpacesTab settings={SETTINGS} providers={[]} initialSpaceId="sp-a" />
      </>,
    );
    const nameInput = (await screen.findByLabelText("Name")) as HTMLInputElement;
    await waitFor(() => expect(nameInput.value).toBe("Alpha"));
    fireEvent.change(nameInput, { target: { value: "Alpha renamed" } });
    fireEvent.click(screen.getByRole("switch", { name: "Enable Computer Control for coding sessions" }));

    const before = calls.spaces;
    fireEvent.click(screen.getByText("store refresh"));
    await waitFor(() => expect(calls.spaces).toBeGreaterThan(before));
    // Let the refreshed spaces flow through render + effects.
    await act(async () => {});

    expect((screen.getByLabelText("Name") as HTMLInputElement).value).toBe("Alpha renamed");
    expect(
      screen.getByRole("switch", { name: "Enable Computer Control for coding sessions" }),
    ).toHaveAttribute("aria-checked", "true");
  });

  it("still re-syncs an untouched form and resets when switching spaces", async () => {
    const calls = newCalls();
    renderWith(
      calls,
      <>
        <Controls />
        <SpacesTab settings={SETTINGS} providers={[]} initialSpaceId="sp-a" />
      </>,
    );
    const nameInput = (await screen.findByLabelText("Name")) as HTMLInputElement;
    await waitFor(() => expect(nameInput.value).toBe("Alpha"));
    fireEvent.change(nameInput, { target: { value: "edited" } });

    confirmSpy.mockReturnValueOnce(false);
    fireEvent.click(screen.getByRole("button", { name: /^Beta/ }));
    expect((screen.getByLabelText("Name") as HTMLInputElement).value).toBe("edited");

    fireEvent.click(screen.getByRole("button", { name: /^Beta/ }));
    await waitFor(() => expect((screen.getByLabelText("Name") as HTMLInputElement).value).toBe("Beta"));
  });
});

describe("QuickSwitcher review fixes", () => {
  function renderSwitcher(calls: Calls, initialRoute: AppRoute = { kind: "horsie" }) {
    return renderWith(
      calls,
      <>
        <Controls openSwitcher />
        <QuickSwitcher />
      </>,
      initialRoute,
    );
  }

  it("never creates an issue on Enter without the + prefix", async () => {
    const calls = newCalls();
    renderSwitcher(calls);
    const input = await screen.findByLabelText("Quick switcher search");
    fireEvent.change(input, { target: { value: "zzqx no match" } });
    expect(screen.getAllByRole("option")).toHaveLength(1);
    expect(screen.getByRole("option")).toHaveTextContent("Create issue “zzqx no match”");
    fireEvent.keyDown(input, { key: "Enter" });
    await act(async () => {});
    expect(calls.createdIssues).toEqual([]);

    // The implicit row still works on click.
    fireEvent.click(screen.getByRole("option"));
    await waitFor(() => expect(calls.createdIssues).toHaveLength(1));
  });

  it("ignores Enter while an IME composition is active", async () => {
    const calls = newCalls();
    renderSwitcher(calls);
    const input = await screen.findByLabelText("Quick switcher search");
    fireEvent.change(input, { target: { value: "+ 新しい課題" } });
    fireEvent.keyDown(input, { key: "Enter", isComposing: true });
    fireEvent.keyDown(input, { key: "Enter", keyCode: 229 });
    await act(async () => {});
    expect(calls.createdIssues).toEqual([]);
  });

  it("shows the target space and lets Tab change it when there is no space context", async () => {
    const calls = newCalls();
    renderSwitcher(calls, { kind: "inbox" });
    const input = await screen.findByLabelText("Quick switcher search");
    fireEvent.change(input, { target: { value: "+ Ship it" } });
    const row = screen.getAllByRole("option")[0];
    expect(row).toHaveTextContent("in Alpha");
    expect(row).toHaveTextContent("Tab to change");
    fireEvent.keyDown(input, { key: "Tab" });
    expect(screen.getAllByRole("option")[0]).toHaveTextContent("in Beta");
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(calls.createdIssues).toHaveLength(1));
    expect(calls.createdIssues[0].url).toContain("/spaces/sp-b/issues");
  });

  it("defaults the target to the current route's space", async () => {
    const calls = newCalls();
    renderSwitcher(calls, { kind: "issues", spaceId: "sp-b" });
    const input = await screen.findByLabelText("Quick switcher search");
    fireEvent.change(input, { target: { value: "+ Ship it" } });
    expect(screen.getAllByRole("option")[0]).toHaveTextContent("in Beta");
  });

  it("loads once per open and keeps the highlighted row across store refreshes", async () => {
    const calls = newCalls();
    renderSwitcher(calls);
    const input = await screen.findByLabelText("Quick switcher search");
    await waitFor(() => expect(calls.sessions).toBeGreaterThan(0));
    const sessionsAfterOpen = calls.sessions;

    fireEvent.change(input, { target: { value: "settings" } });
    fireEvent.keyDown(input, { key: "ArrowDown" });
    const highlighted = screen.getAllByRole("option")[1].textContent;

    const spacesBefore = calls.spaces;
    fireEvent.click(screen.getByText("store refresh"));
    await waitFor(() => expect(calls.spaces).toBeGreaterThan(spacesBefore));
    await act(async () => {});

    // refreshAll itself lists sessions once; the switcher must not add its own 1+2N reload.
    expect(calls.sessions).toBeLessThanOrEqual(sessionsAfterOpen + 1);
    const selected = screen.getAllByRole("option").find((o) => o.getAttribute("aria-selected") === "true");
    expect(selected?.textContent).toBe(highlighted);
  });
});

describe("confirmations", () => {
  it("asks before signing out of Claude Code", async () => {
    const calls = newCalls();
    renderWith(calls, <RuntimeAuthPanel runtime="claudeCode" label="Claude Code" />);
    const signOut = await screen.findByRole("button", { name: /Sign out/ });

    fireEvent.click(signOut);
    const dialog = screen.getByRole("dialog", { name: /Sign out of Claude Code\?/i });
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(calls.deletes).toEqual([]);

    fireEvent.click(signOut);
    const dialog2 = screen.getByRole("dialog", { name: /Sign out of Claude Code\?/i });
    fireEvent.click(within(dialog2).getByRole("button", { name: "Sign out" }));
    await waitFor(() => expect(calls.deletes).toHaveLength(1));
  });
});

describe("SettingsView unsaved-changes guard", () => {
  function RoutedSettings() {
    const { route, navigate } = useRouter();
    useEffect(() => {
      currentRoute = route;
    }, [route]);
    if (route.kind !== "settings") {
      return (
        <button type="button" onClick={() => navigate({ kind: "settings", tab: "general" })}>
          open settings
        </button>
      );
    }
    return <SettingsView spaceId={route.spaceId} tab={route.tab} />;
  }

  it("asks before Esc/Back discards a toggle change, and leaves freely when clean", async () => {
    const calls = newCalls();
    renderWith(calls, <RoutedSettings />, { kind: "comms" });
    fireEvent.click(await screen.findByText("open settings"));

    // Clean: Esc leaves without asking.
    await screen.findByRole("navigation", { name: "Settings sections" });
    fireEvent.keyDown(window, { key: "Escape" });
    await waitFor(() => expect(currentRoute).toEqual({ kind: "comms" }));
    expect(confirmSpy).not.toHaveBeenCalled();

    fireEvent.click(await screen.findByText("open settings"));
    await screen.findByRole("navigation", { name: "Settings sections" });
    const toggle = await screen.findByRole("switch");
    fireEvent.click(toggle);

    confirmSpy.mockReturnValueOnce(false);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(confirmSpy).toHaveBeenCalledTimes(1);
    expect(currentRoute.kind).toBe("settings");

    // Switching tabs also asks.
    confirmSpy.mockReturnValueOnce(false);
    fireEvent.click(
      within(screen.getByRole("navigation", { name: "Settings sections" })).getByText("Stats"),
    );
    expect(currentRoute).toEqual({ kind: "settings", tab: "general" });

    fireEvent.click(screen.getAllByRole("button", { name: /Back/ })[0]);
    await waitFor(() => expect(currentRoute).toEqual({ kind: "comms" }));
  });
});

describe("draft rebasing", () => {
  const bot = {
    id: "b1",
    spaceId: "s",
    sessionId: "x",
    name: "Bot",
    icon: "🤖",
    thinkingLevel: "Low",
    botDir: "/tmp",
    autoCompactThreshold: 0,
    paused: false,
    workingHours: { enabled: false, startAt: "09:00", endAt: "18:00", days: [] },
    createdAt: "",
    updatedAt: "",
  } as unknown as Bot;

  it("keeps edited bot fields across an avatar/pause update", () => {
    const draft = { ...createBotGeneralDraft(bot), name: "Renamed", thinkingLevel: "High" as const };
    const next = { ...bot, paused: true, icon: "🦄", hasAvatar: true };
    const rebased = rebaseBotGeneralDraft(draft, bot, next);
    expect(rebased.name).toBe("Renamed");
    expect(rebased.thinkingLevel).toBe("High");
    expect(rebased.icon).toBe("🦄"); // untouched field follows the server
    expect(isBotGeneralDraftDirty(rebased, next)).toBe(true);
    expect(isBotGeneralDraftDirty(createBotGeneralDraft(next), next)).toBe(false);
  });

  it("keeps a typed API key when a model is added", () => {
    const p: ProviderConfig = {
      id: "openai",
      name: "OpenAI",
      kind: "OpenAi",
      baseUrl: "https://a",
      apiKeySet: false,
      models: [],
      active: false,
    };
    const draft = { ...createProviderDraft(p), apiKey: "sk-typed" };
    const next = { ...p, models: ["gpt-x"], baseUrl: "https://b" };
    const rebased = rebaseProviderDraft(draft, p, next);
    expect(rebased.apiKey).toBe("sk-typed");
    expect(rebased.baseUrl).toBe("https://b");
  });
});
