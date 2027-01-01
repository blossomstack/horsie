import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  HorsieApiClient,
  HorsieEventStream,
  type Bot,
  type Session,
  type Space,
} from "../api";
import type { FullSettings, ProviderConfig } from "../api/settings";
import { AppShell, ConfirmDialog } from "../components";
import { ViewHeaderContext, useViewHeaderSlots } from "../components/ViewHeader";
import { SessionHeader } from "../features/chat/SessionHeader";
import { IssueDetailDrawer } from "../features/kanban/IssueDetailDrawer";
import {
  BotGeneralSubTab,
  BotMemorySubTab,
  BotSchedulesSubTab,
  createBotGeneralDraft,
} from "../features/settings/botSubTabs";
import { RuntimeAuthPanel } from "../features/settings/ExternalAgentsTab";
import { ProvidersTab } from "../features/settings/ProvidersTab";
import { SpacesTab } from "../features/settings/SpacesTab";
import { AppStoreProvider, RouterProvider, ThemeProvider, type AppRoute } from "../state";
import type { ReactNode } from "react";

const ROOT_SPACE: Space = {
  id: "__horsie_root__",
  name: "Horsie",
  createdAt: "2026-01-01T00:00:00Z",
  computerControlEnabled: false,
  computerControlAllowedApps: [],
  workspaceDir: "/tmp/root",
  isRoot: true,
};

const DEV_SPACE: Space = {
  id: "sp-dev",
  name: "HorsieDev",
  createdAt: "2026-01-01T00:00:00Z",
  computerControlEnabled: false,
  computerControlAllowedApps: [],
  workspaceDir: "/tmp/dev",
  isRoot: false,
};

const DEV_BOT: Bot = {
  id: "bot-dev",
  spaceId: "sp-dev",
  sessionId: "sess-bot-dev",
  name: "Dev Maintainer",
  icon: "🧭",
  hasAvatar: true,
  thinkingLevel: "Medium",
  botDir: "/tmp/bot",
  autoCompactThreshold: 0,
  paused: false,
  workingHours: { enabled: false, startAt: "09:00", endAt: "18:00", days: [] },
  createdAt: "2026-01-01T00:00:00Z",
  updatedAt: "2026-01-01T00:00:00Z",
  isRunning: false,
};

const CODING_SESSION: Session = {
  id: "sess-coding-1",
  spaceId: "sp-dev",
  title: "Fix login race",
  providerId: "anthropic",
  modelId: "claude-sonnet-4-5",
  target: { type: "Native", value: { providerId: "anthropic", modelId: "claude-sonnet-4-5" } },
  messageCount: 3,
  createdAt: "2026-01-01T00:00:00Z",
  updatedAt: "2026-01-01T00:00:00Z",
  isRunning: false,
};

const BASE_SETTINGS: FullSettings = {
  theme: "dark",
  thinkingLevel: "Medium",
  permissionMode: "Ask",
  classifier: { timeoutSecs: 10 },
  defaultTarget: {
    type: "Native",
    value: { providerId: "anthropic", modelId: "claude-sonnet-4-5" },
  },
  archiveRetentionDays: 30,
  maxSubagentsPerSession: 4,
  externalAgents: {
    claudeCode: { enabled: true, binaryPath: "", models: [], extraArgs: [] },
    pi: { enabled: false, binaryPath: "", models: [], extraArgs: [] },
  },
};

const CUSTOM_PROVIDER: ProviderConfig = {
  id: "custom-1",
  name: "My Custom Proxy",
  kind: "CustomOpenAi",
  baseUrl: "https://proxy.example.com/v1",
  apiKeySet: true,
  models: ["gpt-4o-mini", "gpt-4o"],
  active: true,
};

function json(data: unknown, status = 200) {
  return new Response(JSON.stringify(data), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

function deferred<T = void>() {
  let resolve!: (value: T) => void;
  let reject!: (err: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

interface MockCalls {
  requests: Array<{ method: string; url: string; body?: string }>;
}

function makeHarness(
  customHandler?: (
    method: string,
    url: string,
    body: string | undefined,
  ) => Promise<Response | undefined> | Response | undefined,
) {
  const calls: MockCalls = { requests: [] };
  const fetchImpl = vi.fn<typeof fetch>(async (input, init) => {
    const url = String(input);
    const method = (init?.method ?? "GET").toUpperCase();
    const body = typeof init?.body === "string" ? init.body : undefined;
    calls.requests.push({ method, url, body });

    if (customHandler) {
      const handled = await customHandler(method, url, body);
      if (handled) return handled;
    }

    if (url.endsWith("/api/v1/auth/status")) {
      return json({ authRequired: false, authenticated: true });
    }
    if (url.endsWith("/api/v1/spaces") && method === "GET") {
      return json({ spaces: [ROOT_SPACE, DEV_SPACE] });
    }
    if (url.endsWith("/api/v1/bots") && method === "GET") {
      return json({ bots: [DEV_BOT] });
    }
    if (url.endsWith("/api/v1/sessions") && method === "GET") {
      return json({ sessions: [CODING_SESSION] });
    }
    if (url.includes("/api/v1/user-inbox")) {
      return json({ items: [], openCount: 0, totalCount: 0 });
    }
    if (url.endsWith("/api/v1/providers") && method === "GET") {
      return json({ providers: [] });
    }
    if (url.endsWith("/api/v1/provider-configs") && method === "GET") {
      return json({ providers: [CUSTOM_PROVIDER] });
    }
    if (url.includes("/api/v1/spaces/sp-dev/view")) {
      return json({
        activeSpaceId: "sp-dev",
        spaces: [ROOT_SPACE, DEV_SPACE],
        sessions: [CODING_SESSION],
        bots: [{ bot: DEV_BOT, unreadInboxCount: 0, openIssueCount: 0 }],
        openIssueCount: 0,
        spaceMemoryDir: "/tmp/dev/memory",
      });
    }
    if (
      (url.includes("/api/v1/spaces/sp-dev/issues") || url.includes("/api/v1/spaces/sp-dev/board")) &&
      method === "GET"
    ) {
      return json({ issues: [], labels: [] });
    }
    if (url.includes("/api/v1/spaces/sp-dev/labels") && method === "GET") {
      return json({ labels: [] });
    }
    if (url.includes("/api/v1/external-agents/probe")) {
      return json({ runtimes: [] });
    }
    if (url.endsWith("/api/v1/settings")) {
      return json(BASE_SETTINGS);
    }
    if (url.endsWith("/api/v1/external-agents/claude-code/auth") && method === "GET") {
      return json({ tokenConfigured: true, savedAt: "2026-01-01T00:00:00Z" });
    }
    if (url.endsWith("/api/v1/external-agents/agy/auth") && method === "GET") {
      return json({ signedIn: true });
    }
    if (url.includes("/api/v1/health")) {
      return json({ ok: true, computerControlSupported: false });
    }
    return json({ ok: true });
  });

  const api = new HorsieApiClient({ fetchImpl, baseUrl: "" });
  const events = new HorsieEventStream({ url: "/api/v1/events" });

  function renderApp(ui: ReactNode, initialRoute: AppRoute = { kind: "issues", spaceId: "sp-dev" }) {
    return render(
      <ThemeProvider>
        <RouterProvider initialRoute={initialRoute}>
          <AppStoreProvider client={api} stream={events}>
            {ui}
          </AppStoreProvider>
        </RouterProvider>
      </ThemeProvider>,
    );
  }

  return { calls, api, events, renderApp };
}

beforeEach(() => {
  window.localStorage.clear();
});

describe("ConfirmDialog", () => {
  it("cancels on Cancel button, Close button, backdrop click, and Escape; manages focus", () => {
    const onConfirm = vi.fn();
    const onCancel = vi.fn();

    function Wrapper({ open }: { open: boolean }) {
      return (
        <div>
          <button type="button">Trigger</button>
          <ConfirmDialog
            open={open}
            title="Delete item?"
            description="This cannot be undone."
            onConfirm={onConfirm}
            onCancel={onCancel}
          />
        </div>
      );
    }

    const { rerender } = render(<Wrapper open={false} />);
    const trigger = screen.getByRole("button", { name: "Trigger" });
    trigger.focus();
    expect(document.activeElement).toBe(trigger);

    rerender(<Wrapper open={true} />);
    const dialog = screen.getByRole("dialog", { name: "Delete item?" });
    expect(dialog).toHaveAttribute("aria-modal", "true");
    // Safe Cancel button receives initial focus
    const cancelBtn = within(dialog).getByRole("button", { name: "Cancel" });
    expect(document.activeElement).toBe(cancelBtn);

    fireEvent.click(cancelBtn);
    expect(onCancel).toHaveBeenCalledTimes(1);

    fireEvent.click(within(dialog).getByRole("button", { name: "Close" }));
    expect(onCancel).toHaveBeenCalledTimes(2);

    // Backdrop click cancels
    fireEvent.click(dialog);
    expect(onCancel).toHaveBeenCalledTimes(3);

    // Escape cancels
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onCancel).toHaveBeenCalledTimes(4);
    expect(onConfirm).not.toHaveBeenCalled();

    // Closing restores focus to trigger
    rerender(<Wrapper open={false} />);
    expect(document.activeElement).toBe(trigger);
  });

  it("prevents double-submit while async confirm is in flight and displays errors", async () => {
    const gate = deferred<void>();
    const onConfirm = vi.fn(() => gate.promise);
    const onCancel = vi.fn();

    render(
      <ConfirmDialog
        open={true}
        title="Delete item?"
        description="Permanent."
        onConfirm={onConfirm}
        onCancel={onCancel}
      />,
    );

    const dialog = screen.getByRole("dialog", { name: "Delete item?" });
    const confirmBtn = within(dialog).getByRole("button", { name: "Delete" });

    // Rapid double click
    fireEvent.click(confirmBtn);
    fireEvent.click(confirmBtn);
    expect(onConfirm).toHaveBeenCalledTimes(1);

    // Controls disabled and Escape/backdrop ignored while in flight
    expect(within(dialog).getByRole("button", { name: "Deleting…" })).toBeDisabled();
    expect(within(dialog).getByRole("button", { name: "Cancel" })).toBeDisabled();
    fireEvent.keyDown(window, { key: "Escape" });
    fireEvent.click(dialog);
    expect(onCancel).not.toHaveBeenCalled();

    // Reject shows error inside dialog and re-enables buttons
    await act(async () => {
      gate.reject(new Error("Server refused delete"));
    });
    expect(within(dialog).getByRole("alert")).toHaveTextContent("Server refused delete");
    expect(within(dialog).getByRole("button", { name: "Delete" })).not.toBeDisabled();
    expect(within(dialog).getByRole("button", { name: "Cancel" })).not.toBeDisabled();
  });
});

describe("Session delete confirmation", () => {
  it("requires confirmation in AppShell Space rail before calling DELETE /api/v1/sessions/:id", async () => {
    const gate = deferred<Response>();
    const { calls, renderApp } = makeHarness((method, url) => {
      if (method === "DELETE" && url.endsWith("/api/v1/sessions/sess-coding-1")) {
        return gate.promise;
      }
      return undefined;
    });

    renderApp(<AppShell />, { kind: "issues", spaceId: "sp-dev" });

    const deleteBtn = await screen.findByRole("button", { name: "Delete Fix login race" });
    fireEvent.click(deleteBtn);

    const dialog = screen.getByRole("dialog", { name: "Delete session?" });
    expect(dialog).toHaveTextContent("Fix login race");
    expect(calls.requests.filter((r) => r.method === "DELETE")).toEqual([]);

    // Cancel via Escape
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(calls.requests.filter((r) => r.method === "DELETE")).toEqual([]);

    // Re-open and cancel via Cancel button
    fireEvent.click(deleteBtn);
    const dialog2 = screen.getByRole("dialog", { name: "Delete session?" });
    fireEvent.click(within(dialog2).getByRole("button", { name: "Cancel" }));
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(calls.requests.filter((r) => r.method === "DELETE")).toEqual([]);

    // Re-open and double-click Confirm -> only one DELETE call
    fireEvent.click(deleteBtn);
    const dialog3 = screen.getByRole("dialog", { name: "Delete session?" });
    const confirmBtn = within(dialog3).getByRole("button", { name: "Delete" });
    fireEvent.click(confirmBtn);
    fireEvent.click(confirmBtn);

    await waitFor(() =>
      expect(calls.requests.filter((r) => r.method === "DELETE")).toHaveLength(1),
    );
    expect(calls.requests.find((r) => r.method === "DELETE")?.url).toContain(
      "/api/v1/sessions/sess-coding-1",
    );

    await act(async () => {
      gate.resolve(json({ ok: true }));
    });
    await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
  });

  it("uses ConfirmDialog in SessionHeader and cancels on Escape", async () => {
    const onDelete = vi.fn(async () => {});

    function HeaderHost() {
      const { slots, setTitleSlot, setActionsSlot } = useViewHeaderSlots();
      return (
        <ViewHeaderContext.Provider value={slots}>
          <div ref={setTitleSlot} />
          <div ref={setActionsSlot} />
          <SessionHeader
            mode="session"
            session={CODING_SESSION}
            title="Fix login race"
            usage={null}
            providers={[]}
            externalRuntimes={[]}
            isRunning={false}
            permissionMode="Ask"
            thinkingLevel="Medium"
            subagentCount={0}
            runningSubagentCount={0}
            inspectorOpen={false}
            onToggleInspector={() => {}}
            onRenameTitle={async () => {}}
            onChangeTarget={async () => {}}
            onChangeThinking={async () => {}}
            onChangePermissionMode={async () => {}}
            onCompact={async () => {}}
            onFork={async () => {}}
            onArchive={async () => {}}
            onDelete={onDelete}
          />
        </ViewHeaderContext.Provider>
      );
    }

    render(<HeaderHost />);
    fireEvent.click(screen.getByRole("button", { name: "Session actions" }));
    fireEvent.click(screen.getByRole("button", { name: /Delete session/i }));

    const dialog = screen.getByRole("dialog", { name: "Delete session?" });
    expect(dialog).toHaveTextContent("Fix login race");

    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(onDelete).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "Session actions" }));
    fireEvent.click(screen.getByRole("button", { name: /Delete session/i }));
    const dialog2 = screen.getByRole("dialog", { name: "Delete session?" });
    fireEvent.click(within(dialog2).getByRole("button", { name: "Delete" }));
    await waitFor(() => expect(onDelete).toHaveBeenCalledTimes(1));
  });
});

describe("SpacesTab delete confirmation", () => {
  it("requires ConfirmDialog before deleting a space", async () => {
    const { calls, renderApp } = makeHarness();
    renderApp(<SpacesTab providers={[]} settings={BASE_SETTINGS} initialSpaceId="sp-dev" />);

    const deleteBtn = await screen.findByRole("button", { name: /Delete Space “HorsieDev”/i });
    fireEvent.click(deleteBtn);

    const dialog = screen.getByRole("dialog", { name: "Delete space?" });
    expect(dialog).toHaveTextContent("HorsieDev");

    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(calls.requests.filter((r) => r.method === "DELETE")).toEqual([]);

    fireEvent.click(deleteBtn);
    const dialog2 = screen.getByRole("dialog", { name: "Delete space?" });
    fireEvent.click(within(dialog2).getByRole("button", { name: "Delete Space" }));

    await waitFor(() =>
      expect(
        calls.requests.filter(
          (r) => r.method === "DELETE" && r.url.endsWith("/api/v1/spaces/sp-dev"),
        ),
      ).toHaveLength(1),
    );
  });
});

describe("ProvidersTab delete & model removal confirmations", () => {
  it("requires ConfirmDialog before removing a model and deleting a custom provider", async () => {
    const { calls, renderApp } = makeHarness((method, url) => {
      if (method === "POST" && url.endsWith("/api/v1/provider-configs/custom-1/models/remove")) {
        return json({ ...CUSTOM_PROVIDER, models: ["gpt-4o"] });
      }
      if (method === "DELETE" && url.endsWith("/api/v1/provider-configs/custom-1")) {
        return json({ ok: true });
      }
      return undefined;
    });

    renderApp(<ProvidersTab onProvidersChanged={() => {}} />);

    // 1. Remove model confirmation
    const removeModelBtn = await screen.findByRole("button", { name: "Remove model gpt-4o-mini" });
    fireEvent.click(removeModelBtn);

    const modelDialog = screen.getByRole("dialog", { name: "Remove model?" });
    expect(modelDialog).toHaveTextContent("gpt-4o-mini");

    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(
      calls.requests.filter((r) => r.url.includes("/models/remove")),
    ).toEqual([]);

    fireEvent.click(removeModelBtn);
    const modelDialog2 = screen.getByRole("dialog", { name: "Remove model?" });
    fireEvent.click(within(modelDialog2).getByRole("button", { name: "Remove" }));

    await waitFor(() =>
      expect(calls.requests.filter((r) => r.url.includes("/models/remove"))).toHaveLength(1),
    );

    // 2. Delete custom provider confirmation
    const deleteProviderBtn = screen.getByRole("button", { name: "Delete" });
    fireEvent.click(deleteProviderBtn);

    const providerDialog = screen.getByRole("dialog", { name: "Delete provider?" });
    expect(providerDialog).toHaveTextContent("My Custom Proxy");

    fireEvent.click(within(providerDialog).getByRole("button", { name: "Cancel" }));
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(calls.requests.filter((r) => r.method === "DELETE")).toEqual([]);

    fireEvent.click(deleteProviderBtn);
    const providerDialog2 = screen.getByRole("dialog", { name: "Delete provider?" });
    fireEvent.click(within(providerDialog2).getByRole("button", { name: "Delete" }));

    await waitFor(() =>
      expect(
        calls.requests.filter(
          (r) => r.method === "DELETE" && r.url.endsWith("/api/v1/provider-configs/custom-1"),
        ),
      ).toHaveLength(1),
    );
  });
});

describe("Bot settings delete confirmations", () => {
  it("requires ConfirmDialog before removing a custom bot avatar", async () => {
    const { calls, renderApp } = makeHarness((method, url) => {
      if (method === "DELETE" && url.endsWith("/api/v1/bots/bot-dev/avatar")) {
        return json({ ...DEV_BOT, hasAvatar: false });
      }
      return undefined;
    });

    const onBotUpdated = vi.fn();
    renderApp(
      <BotGeneralSubTab
        bot={DEV_BOT}
        draft={createBotGeneralDraft(DEV_BOT)}
        onDraftChange={() => {}}
        onBotUpdated={onBotUpdated}
        providers={[]}
        settings={BASE_SETTINGS}
      />,
    );

    const removeAvatarBtn = await screen.findByRole("button", { name: "Remove custom avatar" });
    fireEvent.click(removeAvatarBtn);

    expect(screen.getByRole("dialog", { name: "Remove custom avatar?" })).toBeInTheDocument();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(calls.requests.filter((r) => r.method === "DELETE")).toEqual([]);

    fireEvent.click(removeAvatarBtn);
    const dialog2 = screen.getByRole("dialog", { name: "Remove custom avatar?" });
    fireEvent.click(within(dialog2).getByRole("button", { name: "Remove" }));

    await waitFor(() =>
      expect(
        calls.requests.filter(
          (r) => r.method === "DELETE" && r.url.endsWith("/api/v1/bots/bot-dev/avatar"),
        ),
      ).toHaveLength(1),
    );
    expect(onBotUpdated).toHaveBeenCalled();
  });

  it("requires ConfirmDialog before deleting a bot memory file", async () => {
    const { calls, renderApp } = makeHarness((method, url) => {
      if (method === "GET" && url.endsWith("/api/v1/bots/bot-dev/memory")) {
        return json({ botId: "bot-dev", files: ["index.md", "notes.md"] });
      }
      if (method === "GET" && url.includes("/api/v1/bots/bot-dev/memory/file")) {
        return json({ botId: "bot-dev", path: "index.md", content: "# Index" });
      }
      if (method === "DELETE" && url.includes("/api/v1/bots/bot-dev/memory/file")) {
        return json({ ok: true });
      }
      return undefined;
    });

    renderApp(<BotMemorySubTab bot={DEV_BOT} />);

    const deleteFileBtn = await screen.findByRole("button", { name: "Delete" });
    fireEvent.click(deleteFileBtn);

    const dialog = screen.getByRole("dialog", { name: "Delete memory file?" });
    expect(dialog).toHaveTextContent("index.md");

    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(calls.requests.filter((r) => r.method === "DELETE")).toEqual([]);

    fireEvent.click(deleteFileBtn);
    const dialog2 = screen.getByRole("dialog", { name: "Delete memory file?" });
    fireEvent.click(within(dialog2).getByRole("button", { name: "Delete" }));

    await waitFor(() =>
      expect(
        calls.requests.filter(
          (r) => r.method === "DELETE" && r.url.includes("/api/v1/bots/bot-dev/memory/file"),
        ),
      ).toHaveLength(1),
    );
  });

  it("requires ConfirmDialog before cancelling/deleting a bot schedule", async () => {
    const { calls, renderApp } = makeHarness((method, url) => {
      if (method === "GET" && url.includes("/api/v1/bots/bot-dev/schedules")) {
        return json({
          schedules: [
            {
              id: "sched-1",
              sessionId: "sess-bot-dev",
              label: "Morning standup",
              prompt: "Check overnight CI",
              kind: { type: "cron", expr: "0 9 * * 1-5", timezone: "local" },
              severity: "Info",
              enabled: true,
              runCount: 2,
              createdAt: "2026-01-01T00:00:00Z",
              updatedAt: "2026-01-01T00:00:00Z",
            },
          ],
        });
      }
      if (method === "DELETE" && url.endsWith("/api/v1/bots/bot-dev/schedules/sched-1")) {
        return json({ ok: true });
      }
      return undefined;
    });

    renderApp(<BotSchedulesSubTab bot={DEV_BOT} />);

    const cancelSchedBtn = await screen.findByRole("button", { name: "Cancel schedule" });
    fireEvent.click(cancelSchedBtn);

    const dialog = screen.getByRole("dialog", { name: "Cancel schedule?" });
    expect(dialog).toHaveTextContent("Morning standup");

    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(calls.requests.filter((r) => r.method === "DELETE")).toEqual([]);

    fireEvent.click(cancelSchedBtn);
    const dialog2 = screen.getByRole("dialog", { name: "Cancel schedule?" });
    fireEvent.click(within(dialog2).getByRole("button", { name: "Cancel Schedule" }));

    await waitFor(() =>
      expect(
        calls.requests.filter(
          (r) => r.method === "DELETE" && r.url.endsWith("/api/v1/bots/bot-dev/schedules/sched-1"),
        ),
      ).toHaveLength(1),
    );
  });
});

describe("ExternalAgentsTab sign-out confirmation", () => {
  it("requires ConfirmDialog before signing out of Agy and cancels on Escape", async () => {
    const { calls, renderApp } = makeHarness((method, url) => {
      if (method === "DELETE" && url.endsWith("/api/v1/external-agents/agy/auth")) {
        return json({ signedIn: false });
      }
      return undefined;
    });

    renderApp(<RuntimeAuthPanel runtime="agy" label="Agy" />);
    const signOutBtn = await screen.findByRole("button", { name: /Sign out/i });
    fireEvent.click(signOutBtn);

    expect(screen.getByRole("dialog", { name: "Sign out of Agy?" })).toBeInTheDocument();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(calls.requests.filter((r) => r.method === "DELETE")).toEqual([]);

    fireEvent.click(signOutBtn);
    const dialog2 = screen.getByRole("dialog", { name: "Sign out of Agy?" });
    fireEvent.click(within(dialog2).getByRole("button", { name: "Sign out" }));

    await waitFor(() =>
      expect(
        calls.requests.filter(
          (r) => r.method === "DELETE" && r.url.endsWith("/api/v1/external-agents/agy/auth"),
        ),
      ).toHaveLength(1),
    );
  });
});

describe("IssueDetailDrawer delete confirmation", () => {
  it("requires ConfirmDialog before deleting an issue and Escape closes only the dialog", async () => {
    const onClose = vi.fn();
    const onDeleteIssue = vi.fn(async () => {});

    const issue = {
      id: "iss-1",
      spaceId: "sp-dev",
      number: 42,
      title: "Audit destructive actions",
      description: "Details",
      status: "InProgress" as const,
      position: 0,
      imagePaths: [],
      labels: [],
      createdAt: "2026-01-01T00:00:00Z",
      updatedAt: "2026-01-01T00:00:00Z",
    };

    render(
      <IssueDetailDrawer
        spaceName="HorsieDev"
        detail={{ issue, comments: [], links: [] }}
        spaceLabels={[]}
        loading={false}
        error={null}
        onClose={onClose}
        onUpdateIssue={async () => issue}
        onDeleteIssue={onDeleteIssue}
        onSetLabels={async () => {}}
        onSendToBot={async () => {}}
        onAddComment={async () => ({
          id: "c1",
          issueId: "iss-1",
          authorType: "User",
          authorName: "User",
          body: "",
          createdAt: "2026-01-01T00:00:00Z",
        })}
        onCreateLabel={async () => ({
          id: "l1",
          spaceId: "sp-dev",
          name: "ui",
          color: "#fff",
          description: "",
          createdAt: "2026-01-01T00:00:00Z",
        })}
      />,
    );

    const deleteBtn = screen.getByRole("button", { name: "Delete issue" });
    fireEvent.click(deleteBtn);

    const dialog = screen.getByRole("dialog", { name: "Delete issue?" });
    expect(dialog).toHaveTextContent("#42 Audit destructive actions");

    // Escape closes ConfirmDialog without closing the drawer
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("dialog", { name: "Delete issue?" })).not.toBeInTheDocument();
    expect(onDeleteIssue).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();

    fireEvent.click(deleteBtn);
    const dialog2 = screen.getByRole("dialog", { name: "Delete issue?" });
    fireEvent.click(within(dialog2).getByRole("button", { name: "Delete" }));
    await waitFor(() => expect(onDeleteIssue).toHaveBeenCalledWith("iss-1"));
  });
});
