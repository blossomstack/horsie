import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { useEffect } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { HorsieApiClient, HorsieEventStream } from "../api";
import type { FullSettings, ProviderConfig } from "../api/settings";
import { sortBots } from "../features/settings/BotsTab";
import { buildMemoryTree } from "../features/settings/botSubTabs";
import { buildProviderUpdate, createProviderDraft } from "../features/settings/ProvidersTab";
import {
  buildAdvancedUpdate,
  createAdvancedDraft,
  decideStartupOnboarding,
  formatTokens,
  formatUsd,
  hasNonDemoDefaultTarget,
  hasRealProvider,
  mergeModels,
  normalizeExternalAgents,
  parseArchiveRetentionDays,
  parseMaxSubagentsPerSession,
  resolveSettingsTab,
  toUsageBars,
  wizardChoiceToTarget,
} from "../features/settings/settingsLogic";
import { SettingsView } from "../features/settings/SettingsView";
import {
  AppStoreProvider,
  formatRoute,
  parseRoute,
  RouterProvider,
  ThemeProvider,
  useRouter,
  type AppRoute,
} from "../state";

const SETTINGS: FullSettings = {
  theme: "system",
  thinkingLevel: "Medium",
  permissionMode: "Ask",
  classifier: { providerId: "anthropic", modelId: "claude-haiku", timeoutSecs: 10 },
  archiveRetentionDays: 30,
  maxSubagentsPerSession: 4,
  externalAgents: {
    claudeCode: { enabled: true, binaryPath: "claude", models: ["opus"], extraArgs: [] },
    pi: { enabled: false, binaryPath: "pi", models: [], extraArgs: [] },
  },
};

describe("settings routes", () => {
  it("parses and formats settings tabs", () => {
    expect(parseRoute("/settings/providers")).toEqual({ kind: "settings", tab: "providers" });
    expect(parseRoute("/settings/bogus")).toEqual({ kind: "settings" });
    expect(parseRoute("/spaces/sp-1/settings/bots")).toEqual({
      kind: "settings",
      spaceId: "sp-1",
      tab: "bots",
    });
    expect(formatRoute({ kind: "settings", tab: "external-agents" })).toBe(
      "/settings/external-agents",
    );
    expect(formatRoute({ kind: "settings", spaceId: "sp 1", tab: "spaces" })).toBe(
      "/spaces/sp%201/settings/spaces",
    );
  });

  it("defaults space-scoped settings to the Spaces tab", () => {
    expect(resolveSettingsTab(undefined)).toBe("general");
    expect(resolveSettingsTab(undefined, "sp-1")).toBe("spaces");
    expect(resolveSettingsTab("stats", "sp-1")).toBe("stats");
  });
});

describe("advanced settings draft", () => {
  it("returns null when unchanged and a minimal patch otherwise (preserving timeoutSecs)", () => {
    const draft = createAdvancedDraft(SETTINGS);
    expect(buildAdvancedUpdate(SETTINGS, draft)).toBeNull();
    expect(buildAdvancedUpdate(SETTINGS, { ...draft, titleModelId: "m" })).toEqual({
      titleModel: { providerId: undefined, modelId: "m" },
    });
    expect(buildAdvancedUpdate(SETTINGS, { ...draft, classifierModelId: "claude-sonnet" })).toEqual({
      classifier: { providerId: "anthropic", modelId: "claude-sonnet", timeoutSecs: 10 },
    });
  });

  it("validates archive retention (>= 1) and max subagents (>= 0, where 0 disables)", () => {
    expect(parseArchiveRetentionDays("30")).toBe(30);
    expect(() => parseArchiveRetentionDays("abc")).toThrow(/whole number/);
    expect(() => parseArchiveRetentionDays("0")).toThrow(/at least 1/);
    expect(parseMaxSubagentsPerSession("0")).toBe(0);
    expect(parseMaxSubagentsPerSession("8")).toBe(8);
    expect(() => parseMaxSubagentsPerSession("-1")).toThrow(/whole number/);
  });
});

describe("external agents & providers state", () => {
  it("normalizes a missing agy block", () => {
    const n = normalizeExternalAgents(SETTINGS.externalAgents);
    expect(n.agy).toEqual({ enabled: false, binaryPath: "agy", models: [], extraArgs: [] });
    expect(n.claudeCode.models).toEqual(["opus"]);
  });

  it("merges discovered models without duplicates", () => {
    expect(mergeModels(["a", "b"], ["b", " c ", ""])).toEqual(["a", "b", "c"]);
  });

  const provider: ProviderConfig = {
    id: "openai",
    name: "OpenAI",
    kind: "OpenAi",
    baseUrl: "https://api.openai.com/v1",
    apiKeySet: true,
    models: [],
    active: true,
  };

  it("only sends the API key when typed", () => {
    const d = createProviderDraft(provider);
    expect(buildProviderUpdate(provider, d)).toBeNull();
    expect(buildProviderUpdate(provider, { ...d, apiKey: " sk-1 " })).toEqual({ apiKey: "sk-1" });
    expect(buildProviderUpdate(provider, { ...d, name: "Renamed" })).toBeNull();
  });
});

describe("setup wizard rules", () => {
  const base = {
    onboardingCompleted: false,
    hasRealProvider: false,
    hasNonDemoDefault: false,
    claudeCodeSignedIn: false,
    agySignedIn: false,
    piAvailable: false,
  };

  it("opens only on a fresh, unconfigured install", () => {
    expect(decideStartupOnboarding(base)).toBe("open");
    expect(decideStartupOnboarding({ ...base, onboardingCompleted: true })).toBe("nothing");
    expect(decideStartupOnboarding({ ...base, hasRealProvider: true })).toBe("mark-completed");
    expect(decideStartupOnboarding({ ...base, piAvailable: true })).toBe("mark-completed");
    expect(decideStartupOnboarding({ ...base, claudeCodeSignedIn: undefined })).toBe("nothing");
  });

  it("classifies providers and default targets", () => {
    expect(hasNonDemoDefaultTarget(undefined)).toBe(false);
    expect(
      hasNonDemoDefaultTarget({ type: "Native", value: { providerId: "demo", modelId: "x" } }),
    ).toBe(false);
    expect(hasNonDemoDefaultTarget({ type: "Pi", value: {} })).toBe(true);
    const p = { id: "anthropic", name: "A", kind: "Anthropic" as const, baseUrl: "", models: [] };
    expect(hasRealProvider([{ ...p, apiKeySet: false, active: false }])).toBe(false);
    expect(hasRealProvider([{ ...p, apiKeySet: true, active: false }])).toBe(true);
  });

  it("maps a wizard choice to an agent target", () => {
    expect(wizardChoiceToTarget("ClaudeCode", "")).toEqual({ type: "ClaudeCode", value: {} });
    expect(wizardChoiceToTarget("Native", "", "openai")).toEqual({
      type: "Native",
      value: { providerId: "openai", modelId: "gpt-4o-mini" },
    });
  });
});

describe("misc settings helpers", () => {
  it("formats stats", () => {
    expect(formatTokens(1_234_567)).toBe("1.2M");
    expect(formatTokens(999)).toBe("999");
    expect(formatUsd(0.004)).toBe("<$0.01");
    expect(formatUsd(12.345)).toBe("$12.35");
    const bars = toUsageBars([{ k: "a", v: 5 }, { k: "b", v: 10 }], (r) => r.k, (r) => r.k, (r) => r.v);
    expect(bars.map((b) => [b.key, b.ratio])).toEqual([
      ["b", 1],
      ["a", 0.5],
    ]);
  });

  it("builds a memory tree with directories first", () => {
    const tree = buildMemoryTree(["index.md", "projects/b.md", "projects/a.md"]);
    expect(tree.map((n) => n.name)).toEqual(["projects", "index.md"]);
    expect(tree[0].children.map((n) => n.path)).toEqual(["projects/a.md", "projects/b.md"]);
  });

  it("sorts the root bot first, then by space name", () => {
    const mk = (id: string, spaceId: string) =>
      ({ id, spaceId, name: id }) as unknown as Parameters<typeof sortBots>[0][number];
    const sorted = sortBots(
      [mk("z", "sp-z"), mk("root", "__root__"), mk("a", "sp-a")],
      { "sp-z": "Zeta", "sp-a": "Alpha", __root__: "Horsie" },
      "__root__",
    );
    expect(sorted.map((b) => b.id)).toEqual(["root", "a", "z"]);
  });
});

// ---- SettingsView component ----

interface MockSpace {
  id: string;
  name: string;
  isRoot?: boolean;
  workspaceDir: string;
  tags: string[];
  computerControlEnabled: boolean;
  computerControlAllowedApps: string[];
}

const TEST_BOT = {
  id: "bot-1",
  spaceId: "sp-1",
  sessionId: "sess-bot-1",
  name: "Maintainer",
  icon: "🤖",
  thinkingLevel: "Medium" as const,
  botDir: "/tmp/bot-1",
  autoCompactThreshold: 1000,
  paused: false,
  workingHours: { enabled: false, startAt: "09:00", endAt: "18:00", days: [1, 2, 3, 4, 5] },
  createdAt: "2026-01-01T00:00:00Z",
  updatedAt: "2026-01-01T00:00:00Z",
};

interface MockCalls {
  patches: unknown[];
  botPatches: unknown[];
  compacts: Array<{ url: string; body: unknown }>;
}

function makeFetch(calls: MockCalls, initialSpaces: MockSpace[] = []) {
  const spacesList: MockSpace[] = initialSpaces.map((s) => ({ ...s }));
  let currentBot = { ...TEST_BOT };
  return vi.fn<typeof fetch>(async (input, init) => {
    const url = String(input);
    const json = (data: unknown, status = 200) =>
      new Response(JSON.stringify(data), { status, headers: { "Content-Type": "application/json" } });
    if (url.endsWith("/api/v1/auth/status")) return json({ authRequired: false, authenticated: true });
    if (url.endsWith("/api/v1/health")) {
      return json({ status: "ok", version: "0.1.0", computerControlSupported: false });
    }
    if (url.endsWith("/api/v1/spaces")) {
      if (init?.method === "POST") {
        const body = JSON.parse(String(init.body)) as { name: string; tags?: string[] };
        const created: MockSpace = {
          id: `sp-${spacesList.length + 1}`,
          name: body.name,
          isRoot: false,
          workspaceDir: `/tmp/workspaces/${body.name.toLowerCase()}`,
          tags: body.tags ?? [],
          computerControlEnabled: false,
          computerControlAllowedApps: [],
        };
        spacesList.push(created);
        return json(created, 201);
      }
      return json({ spaces: spacesList });
    }
    if (url.endsWith("/api/v1/bots")) return json({ bots: [currentBot] });
    if (url.endsWith(`/api/v1/bots/${TEST_BOT.id}`) && init?.method === "PATCH") {
      const body = JSON.parse(String(init.body));
      calls.botPatches.push(body);
      currentBot = { ...currentBot, ...body };
      return json(currentBot);
    }
    if (url.endsWith(`/api/v1/sessions/${TEST_BOT.sessionId}/compact`) && init?.method === "POST") {
      const body = init.body ? JSON.parse(String(init.body)) : {};
      calls.compacts.push({ url, body });
      return json({ compactedCount: 12 });
    }
    if (url.endsWith("/api/v1/sessions")) return json({ sessions: [] });
    if (url.includes("/api/v1/user-inbox")) return json({ openCount: 0, items: [] });
    if (url.endsWith("/api/v1/providers")) {
      return json({ providers: [{ id: "anthropic", name: "Anthropic", models: [] }] });
    }
    if (url.endsWith("/api/v1/settings")) {
      if (init?.method === "PATCH") {
        const body = JSON.parse(String(init.body));
        calls.patches.push(body);
        return json({ ...SETTINGS, ...body });
      }
      return json(SETTINGS);
    }
    if (url.includes("/api/v1/secrets/policies")) return json({ policies: [] });
    if (url.includes("/api/v1/stats")) {
      return json({
        totalTurns: 42,
        totalInputTokens: 1000,
        totalOutputTokens: 500,
        totalCacheReadTokens: 0,
        totalCacheWriteTokens: 0,
        totalEstimatedCostUsd: 1.5,
        sessionsCreated: 3,
        sessionsCompleted: 2,
        issuesCreated: 4,
        issuesCompleted: 1,
        byModel: [
          {
            providerId: "anthropic",
            modelId: "claude-sonnet",
            turns: 42,
            inputTokens: 1000,
            outputTokens: 500,
            cacheReadTokens: 0,
            cacheWriteTokens: 0,
            estimatedCostUsd: 1.5,
          },
        ],
        bySpace: [],
        bySource: [],
      });
    }
    return json({ code: "not_found", message: `unhandled ${url}` }, 404);
  });
}

let currentRoute: AppRoute = { kind: "horsie" };

function RoutedSettings({ initialTab = "general" }: { initialTab?: "general" | "advanced" | "bots" }) {
  const { route, navigate } = useRouter();
  useEffect(() => {
    currentRoute = route;
  }, [route]);
  if (route.kind !== "settings") {
    return (
      <button type="button" onClick={() => navigate({ kind: "settings", tab: initialTab })}>
        open settings
      </button>
    );
  }
  return <SettingsView spaceId={route.spaceId} tab={route.tab} />;
}

function renderSettings(
  calls: MockCalls = { patches: [], botPatches: [], compacts: [] },
  initialTab: "general" | "advanced" | "bots" = "general",
  spaces: MockSpace[] = [],
) {
  const client = new HorsieApiClient({ fetchImpl: makeFetch(calls, spaces) });
  return render(
    <ThemeProvider>
      <RouterProvider initialRoute={{ kind: "comms" }}>
        <AppStoreProvider client={client} stream={new HorsieEventStream()}>
          <RoutedSettings initialTab={initialTab} />
        </AppStoreProvider>
      </RouterProvider>
    </ThemeProvider>,
  );
}

describe("SettingsView", () => {
  beforeEach(() => {
    window.localStorage.clear();
    window.history.replaceState(null, "", "/comms");
    currentRoute = { kind: "comms" };
    // jsdom has no window.confirm. None of these flows has unsaved edits when it navigates, so a
    // prompt means a stale dirty flag (#HorsieDev/212): fail loudly instead of a silent no-op.
    vi.spyOn(window, "confirm").mockImplementation(() => {
      throw new Error("unexpected unsaved-changes prompt");
    });
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("switches tabs, saves General settings, and Esc restores the previous view", async () => {
    const calls: MockCalls = { patches: [], botPatches: [], compacts: [] };
    renderSettings(calls, "general");
    fireEvent.click(await screen.findByText("open settings"));

    const maxInput = await screen.findByLabelText("Max subagents per session");
    // General tab matches Desktop: no Default Thinking Level or Tool Permission Mode
    expect(screen.queryByLabelText("Default Thinking Level")).not.toBeInTheDocument();
    expect(screen.queryByLabelText("Tool Permission Mode")).not.toBeInTheDocument();

    fireEvent.change(maxInput, { target: { value: "0" } });
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    await waitFor(() => expect(calls.patches).toEqual([{ maxSubagentsPerSession: 0 }]));
    expect(await screen.findByText("General settings saved.")).toBeInTheDocument();

    const nav = screen.getByRole("navigation", { name: "Settings sections" });
    fireEvent.click(within(nav).getByText("Stats"));
    await waitFor(() => expect(currentRoute).toEqual({ kind: "settings", tab: "stats" }));
    expect(await screen.findByText("$1.50", { selector: "div" })).toBeInTheDocument();
    expect(screen.getByLabelText("Estimated cost by model")).toHaveTextContent("claude-sonnet");

    // Esc inside a field only blurs it; Esc on the page leaves Settings.
    fireEvent.keyDown(window, { key: "Escape" });
    await waitFor(() => expect(currentRoute).toEqual({ kind: "comms" }));
  });

  it("shows validation errors without saving", async () => {
    const calls: MockCalls = { patches: [], botPatches: [], compacts: [] };
    renderSettings(calls, "general");
    fireEvent.click(await screen.findByText("open settings"));
    fireEvent.change(await screen.findByLabelText("Delete archived sessions after (days)"), {
      target: { value: "-1" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    expect(await screen.findByText(/whole number/)).toBeInTheDocument();
    expect(calls.patches).toEqual([]);
  });

  it("aligns Classifier & Utility (Advanced) tab with Desktop", async () => {
    renderSettings(undefined, "advanced");
    fireEvent.click(await screen.findByText("open settings"));
    expect(await screen.findByText("Auto Mode Safety Classifier")).toBeInTheDocument();
    expect(screen.getByText("Title Generation Model")).toBeInTheDocument();
    expect(screen.getByText("None (disables Auto mode)")).toBeInTheDocument();
    expect(screen.queryByLabelText("Timeout (seconds)")).not.toBeInTheDocument();
    expect(screen.queryByLabelText("Fleet maintainer instructions")).not.toBeInTheDocument();
  });

  it("omits Auto-Compact Threshold from Bot General and never sends it on save", async () => {
    const calls: MockCalls = { patches: [], botPatches: [], compacts: [] };
    renderSettings(calls, "bots");
    fireEvent.click(await screen.findByText("open settings"));

    const nameInput = await screen.findByLabelText("Bot Name");
    expect(screen.queryByText(/Auto-Compact Threshold/i)).not.toBeInTheDocument();
    expect(screen.getByText("Auto-compact enabled")).toBeInTheDocument();

    // Save a name change and verify autoCompactThreshold is NOT in the PATCH payload.
    fireEvent.change(nameInput, { target: { value: "Renamed Bot" } });
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    await waitFor(() => expect(calls.botPatches).toHaveLength(1));
    expect(calls.botPatches[0]).not.toHaveProperty("autoCompactThreshold");
    expect(calls.botPatches[0]).toMatchObject({ name: "Renamed Bot" });

    // Compact now button triggers POST /sessions/:sessionId/compact
    fireEvent.click(screen.getByRole("button", { name: /Compact now/i }));
    await waitFor(() => expect(calls.compacts).toHaveLength(1));
    expect(await screen.findByText("Compacted 12 older messages.")).toBeInTheDocument();
  });

  it("marks Working Hours dirty and rejects empty Start/End when enabled", async () => {
    const calls: MockCalls = { patches: [], botPatches: [], compacts: [] };
    renderSettings(calls, "bots");
    fireEvent.click(await screen.findByText("open settings"));

    await screen.findByLabelText("Bot Name");
    // Enable Working Hours and save first so saved values are enabled with 09:00–18:00.
    fireEvent.click(screen.getByRole("switch", { name: /Toggle working hours/i }));
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    await waitFor(() => expect(calls.botPatches).toHaveLength(1));

    // Clearing Start marks the form dirty and fails validation instead of silently saving "09:00".
    const startInput = screen.getByLabelText("Start (local)") as HTMLInputElement;
    fireEvent.change(startInput, { target: { value: "" } });
    expect(startInput.value).toBe("");
    const saveBtn = screen.getByRole("button", { name: "Save Changes" });
    expect(saveBtn).toBeEnabled();
    fireEvent.click(saveBtn);
    expect(
      await screen.findByRole("alert"),
    ).toHaveTextContent(/Enter valid 24h HH:MM times for working hours\./);
    expect(calls.botPatches).toHaveLength(1);

    // Clearing End also fails validation.
    fireEvent.change(startInput, { target: { value: "09:00" } });
    const endInput = screen.getByLabelText("End (local)") as HTMLInputElement;
    fireEvent.change(endInput, { target: { value: "" } });
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    expect(
      await screen.findByRole("alert"),
    ).toHaveTextContent(/Enter valid 24h HH:MM times for working hours\./);
    expect(calls.botPatches).toHaveLength(1);
  });

  it("Back button restores the previous view", async () => {
    renderSettings(undefined, "general");
    fireEvent.click(await screen.findByText("open settings"));
    await screen.findByLabelText("Max subagents per session");
    fireEvent.click(screen.getAllByRole("button", { name: /Back/ })[0]);
    await waitFor(() => expect(currentRoute).toEqual({ kind: "comms" }));
  });

  it("renders grouped Desktop-style sidebar sections and left-aligned content without mx-auto", async () => {
    renderSettings(undefined, "general");
    fireEvent.click(await screen.findByText("open settings"));
    await screen.findByLabelText("Max subagents per session");

    const nav = screen.getByRole("navigation", { name: "Settings sections" });
    expect(within(nav).getByText("GENERAL")).toBeInTheDocument();
    expect(within(nav).getByText("WORKSPACE")).toBeInTheDocument();
    expect(within(nav).getByText("INSIGHTS")).toBeInTheDocument();
    expect(within(nav).getByText("ADVANCED")).toBeInTheDocument();

    const content = screen.getByTestId("settings-content-container");
    expect(content.className).not.toContain("mx-auto");

    fireEvent.click(within(nav).getByRole("button", { name: "Advanced" }));
    await waitFor(() => expect(currentRoute).toEqual({ kind: "settings", tab: "advanced" }));
    expect(screen.getByTestId("settings-content-container").className).not.toContain("mx-auto");
  });

  it("renders Spaces sidebar list, switches spaces with dirty-state guard, and creates a new space", async () => {
    const spaces: MockSpace[] = [
      {
        id: "__root__",
        name: "Horsie",
        isRoot: true,
        workspaceDir: "/tmp/workspaces/root",
        tags: [],
        computerControlEnabled: false,
        computerControlAllowedApps: [],
      },
      {
        id: "sp-alpha",
        name: "Alpha",
        isRoot: false,
        workspaceDir: "/tmp/workspaces/alpha",
        tags: ["rust"],
        computerControlEnabled: false,
        computerControlAllowedApps: [],
      },
      {
        id: "sp-beta",
        name: "Beta",
        isRoot: false,
        workspaceDir: "/tmp/workspaces/beta",
        tags: [],
        computerControlEnabled: false,
        computerControlAllowedApps: [],
      },
    ];
    renderSettings(undefined, "general", spaces);
    fireEvent.click(await screen.findByText("open settings"));
    await screen.findByLabelText("Max subagents per session");

    const nav = screen.getByRole("navigation", { name: "Settings sections" });
    fireEvent.click(within(nav).getByRole("button", { name: "Spaces" }));
    await waitFor(() => expect(currentRoute).toEqual({ kind: "settings", tab: "spaces" }));

    const spacesNav = await screen.findByRole("navigation", { name: "Spaces" });
    const rootBtn = within(spacesNav).getByRole("button", { name: /Horsie/ });
    const alphaBtn = within(spacesNav).getByRole("button", { name: "Alpha" });
    const betaBtn = within(spacesNav).getByRole("button", { name: "Beta" });

    expect(within(rootBtn).getByText("HQ")).toBeInTheDocument();
    expect(alphaBtn).toHaveAttribute("aria-current", "true");
    expect(screen.getByTestId("spaces-content-container").className).not.toContain("mx-auto");

    // Clean switch to Beta works without prompting.
    fireEvent.click(betaBtn);
    await waitFor(() => expect(betaBtn).toHaveAttribute("aria-current", "true"));
    expect((screen.getByLabelText("Name") as HTMLInputElement).value).toBe("Beta");

    // Dirty switch back to Alpha asks before discarding; declining stays on Beta.
    fireEvent.change(screen.getByLabelText("Name"), { target: { value: "Beta Edited" } });
    const confirmMock = vi.spyOn(window, "confirm");
    confirmMock.mockReturnValueOnce(false);
    fireEvent.click(alphaBtn);
    expect(confirmMock).toHaveBeenCalledTimes(1);
    expect(betaBtn).toHaveAttribute("aria-current", "true");

    // Accepting discard switches to Alpha.
    confirmMock.mockReturnValueOnce(true);
    fireEvent.click(alphaBtn);
    await waitFor(() => expect(alphaBtn).toHaveAttribute("aria-current", "true"));
    expect((screen.getByLabelText("Name") as HTMLInputElement).value).toBe("Alpha");

    // + New Space flow from the Spaces sidebar header.
    const sidebarAside = spacesNav.closest("aside")!;
    fireEvent.click(within(sidebarAside).getByRole("button", { name: /New Space/ }));
    fireEvent.change(await screen.findByLabelText("Space Name"), { target: { value: "Gamma" } });
    fireEvent.click(screen.getByRole("button", { name: "Create Space" }));

    const gammaBtn = await within(spacesNav).findByRole("button", { name: "Gamma" });
    await waitFor(() => expect(gammaBtn).toHaveAttribute("aria-current", "true"));
    expect(await screen.findByText('Created space "Gamma".')).toBeInTheDocument();
  });
});
