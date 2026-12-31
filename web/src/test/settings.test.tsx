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
  it("returns null when unchanged and a minimal patch otherwise", () => {
    const draft = createAdvancedDraft(SETTINGS);
    expect(buildAdvancedUpdate(SETTINGS, draft)).toBeNull();
    expect(
      buildAdvancedUpdate(SETTINGS, { ...draft, maxSubagentsPerSession: "8", titleModelId: "m" }),
    ).toEqual({ maxSubagentsPerSession: 8, titleModel: { providerId: undefined, modelId: "m" } });
    expect(buildAdvancedUpdate(SETTINGS, { ...draft, classifierTimeoutSecs: "20" })).toEqual({
      classifier: { providerId: "anthropic", modelId: "claude-haiku", timeoutSecs: 20 },
    });
  });

  it("rejects invalid numbers", () => {
    const draft = createAdvancedDraft(SETTINGS);
    expect(() => buildAdvancedUpdate(SETTINGS, { ...draft, archiveRetentionDays: "abc" })).toThrow(
      /whole number/,
    );
    expect(() => buildAdvancedUpdate(SETTINGS, { ...draft, archiveRetentionDays: "0" })).toThrow(
      /at least 1/,
    );
    expect(() => buildAdvancedUpdate(SETTINGS, { ...draft, classifierTimeoutSecs: "0" })).toThrow();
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

function makeFetch(patches: unknown[]) {
  return vi.fn<typeof fetch>(async (input, init) => {
    const url = String(input);
    const json = (data: unknown, status = 200) =>
      new Response(JSON.stringify(data), { status, headers: { "Content-Type": "application/json" } });
    if (url.endsWith("/api/v1/auth/status")) return json({ authRequired: false, authenticated: true });
    if (url.endsWith("/api/v1/spaces")) return json({ spaces: [] });
    if (url.endsWith("/api/v1/bots")) return json({ bots: [] });
    if (url.endsWith("/api/v1/sessions")) return json({ sessions: [] });
    if (url.includes("/api/v1/user-inbox")) return json({ openCount: 0, items: [] });
    if (url.endsWith("/api/v1/providers")) {
      return json({ providers: [{ id: "anthropic", name: "Anthropic", models: [] }] });
    }
    if (url.endsWith("/api/v1/settings")) {
      if (init?.method === "PATCH") {
        const body = JSON.parse(String(init.body));
        patches.push(body);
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

function RoutedSettings() {
  const { route, navigate } = useRouter();
  useEffect(() => {
    currentRoute = route;
  }, [route]);
  if (route.kind !== "settings") {
    return (
      <button type="button" onClick={() => navigate({ kind: "settings", tab: "advanced" })}>
        open settings
      </button>
    );
  }
  return <SettingsView spaceId={route.spaceId} tab={route.tab} />;
}

function renderSettings(patches: unknown[] = []) {
  const client = new HorsieApiClient({ fetchImpl: makeFetch(patches) });
  return render(
    <ThemeProvider>
      <RouterProvider initialRoute={{ kind: "comms" }}>
        <AppStoreProvider client={client} stream={new HorsieEventStream()}>
          <RoutedSettings />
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

  it("switches tabs, saves Advanced settings, and Esc restores the previous view", async () => {
    const patches: unknown[] = [];
    renderSettings(patches);
    fireEvent.click(await screen.findByText("open settings"));

    const maxInput = await screen.findByLabelText("Max Subagents per Session");
    fireEvent.change(maxInput, { target: { value: "6" } });
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    await waitFor(() => expect(patches).toEqual([{ maxSubagentsPerSession: 6 }]));
    expect(await screen.findByText("Advanced settings saved")).toBeInTheDocument();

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
    const patches: unknown[] = [];
    renderSettings(patches);
    fireEvent.click(await screen.findByText("open settings"));
    fireEvent.change(await screen.findByLabelText("Archive Retention (days)"), {
      target: { value: "-1" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    expect(await screen.findByText(/whole number/)).toBeInTheDocument();
    expect(patches).toEqual([]);
  });

  it("Back button restores the previous view", async () => {
    renderSettings();
    fireEvent.click(await screen.findByText("open settings"));
    await screen.findByLabelText("Max Subagents per Session");
    fireEvent.click(screen.getAllByRole("button", { name: /Back/ })[0]);
    await waitFor(() => expect(currentRoute).toEqual({ kind: "comms" }));
  });
});
