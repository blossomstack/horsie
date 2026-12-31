import { useCallback, useEffect, useMemo, useState } from "react";
import { Loader2, RefreshCw } from "lucide-react";
import type { Bot, ProviderInfo } from "../../api";
import { listBots } from "../../api/bots";
import type { FullSettings } from "../../api/settings";
import { BotAvatar } from "../../components/BotAvatar";
import { useAppStore } from "../../state";
import {
  BotGeneralSubTab,
  BotInboxSubTab,
  BotInstructionsSubTab,
  BotMemorySubTab,
  BotPluginsMcpSubTab,
  BotSchedulesSubTab,
  createBotGeneralDraft,
  isBotGeneralDraftDirty,
  rebaseBotGeneralDraft,
  type BotGeneralDraft,
} from "./botSubTabs";
import { confirmDiscard, SettingsDirtyProvider, useReportDirty } from "./dirtyState";
import { BTN_SECONDARY, InlineBanner, SettingsPageHeader, StatusBadge } from "./shared";

export const BOT_SUB_TABS = [
  { id: "general", label: "General" },
  { id: "instructions", label: "Instructions" },
  { id: "memory", label: "Memory" },
  { id: "plugins", label: "Plugins & MCP" },
  { id: "inbox", label: "Inbox" },
  { id: "schedules", label: "Schedules" },
] as const;

export type BotSubTabId = (typeof BOT_SUB_TABS)[number]["id"];

/** Root bot first, then space bots ordered by their space name. */
export function sortBots(bots: Bot[], spaceNames: Record<string, string>, rootSpaceId?: string): Bot[] {
  return [...bots].sort((a, b) => {
    const ar = a.spaceId === rootSpaceId ? 0 : 1;
    const br = b.spaceId === rootSpaceId ? 0 : 1;
    if (ar !== br) return ar - br;
    const an = spaceNames[a.spaceId] ?? a.spaceId;
    const bn = spaceNames[b.spaceId] ?? b.spaceId;
    return an.localeCompare(bn) || a.name.localeCompare(b.name);
  });
}

export function BotsTab({
  settings,
  providers,
  initialSpaceId,
}: {
  settings: FullSettings;
  providers: ProviderInfo[];
  initialSpaceId?: string;
}) {
  const { api, spaces, rootSpace, refreshAll } = useAppStore();
  const [bots, setBots] = useState<Bot[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [selectedBotId, setSelectedBotId] = useState<string | null>(null);
  const [subTab, setSubTab] = useState<BotSubTabId>("general");
  const [draft, setDraft] = useState<BotGeneralDraft | null>(null);
  // Unsaved edits inside the mounted sub-tab (instructions, memory, inbox, …).
  const [panelDirty, setPanelDirty] = useState(false);

  const spaceNames = useMemo(
    () => Object.fromEntries(spaces.map((s) => [s.id, s.name])),
    [spaces],
  );

  const load = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const res = await listBots(api);
      setBots(res.bots);
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to load bots");
    } finally {
      setLoading(false);
    }
  }, [api]);

  useEffect(() => {
    void load();
  }, [load]);

  const sorted = useMemo(
    () => sortBots(bots, spaceNames, rootSpace?.id),
    [bots, spaceNames, rootSpace],
  );

  // Pick an initial bot: the space-scoped one if provided, otherwise the first.
  useEffect(() => {
    if (sorted.length === 0) return;
    if (selectedBotId && sorted.some((b) => b.id === selectedBotId)) return;
    const preferred = initialSpaceId ? sorted.find((b) => b.spaceId === initialSpaceId) : undefined;
    setSelectedBotId((preferred ?? sorted[0]).id);
  }, [sorted, selectedBotId, initialSpaceId]);

  const selected = sorted.find((b) => b.id === selectedBotId);

  useEffect(() => {
    if (selected && draft?.botId !== selected.id) setDraft(createBotGeneralDraft(selected));
  }, [selected, draft]);

  const generalDirty = Boolean(selected && draft && isBotGeneralDraftDirty(draft, selected));
  useReportDirty(generalDirty);

  // Avatar / pause / resume return a fresh bot: update the list but keep fields the user edited.
  const onBotUpdated = (next: Bot) => {
    const prev = bots.find((b) => b.id === next.id);
    setBots((list) => list.map((b) => (b.id === next.id ? next : b)));
    setDraft((d) => (d && prev ? rebaseBotGeneralDraft(d, prev, next) : createBotGeneralDraft(next)));
    void refreshAll().catch(() => {});
  };

  const selectSubTab = (next: BotSubTabId) => {
    if (next === subTab || !confirmDiscard(panelDirty)) return;
    setSubTab(next);
  };

  return (
    <div className="flex flex-col gap-5">
      <SettingsPageHeader
        title="Bots"
        description="Horsie and space maintainers: identity, runtime, instructions, memory, plugins, inbox, and schedules."
        actions={
          <button type="button" className={BTN_SECONDARY} onClick={() => void load()} disabled={loading}>
            <RefreshCw className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
            Refresh
          </button>
        }
      />
      {error && <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />}

      <div className="flex flex-col gap-4 lg:flex-row">
        <nav
          aria-label="Bots"
          className="flex shrink-0 flex-row gap-1 overflow-x-auto lg:w-[13.75rem] lg:flex-col"
        >
          {loading && bots.length === 0 && (
            <div className="flex items-center gap-2 px-2 py-2 text-[0.78125rem] text-[var(--text-muted)]">
              <Loader2 className="h-3.5 w-3.5 animate-spin" /> Loading bots…
            </div>
          )}
          {sorted.map((bot) => {
            const active = bot.id === selectedBotId;
            return (
              <button
                key={bot.id}
                type="button"
                aria-current={active ? "true" : undefined}
                onClick={() => {
                  if (bot.id === selectedBotId) return;
                  if (!confirmDiscard(panelDirty || generalDirty)) return;
                  setSelectedBotId(bot.id);
                  setSubTab("general");
                }}
                className={`flex min-w-[11.25rem] items-center gap-2.5 rounded-lg px-2.5 py-2 text-left transition-colors cursor-pointer lg:min-w-0 ${
                  active
                    ? "bg-[var(--bg-active)] text-[var(--text-primary)]"
                    : "text-[var(--text-secondary)] hover:bg-[var(--bg-hover)]"
                }`}
              >
                <BotAvatar bot={bot} fallbackLabel={bot.name} size={24} />
                <span className="min-w-0 flex-1">
                  <span className="block truncate text-[0.8125rem] font-medium text-[var(--text-primary)]">
                    {bot.name}
                  </span>
                  <span className="block truncate text-[0.71875rem] text-[var(--text-muted)]">
                    {bot.spaceId === rootSpace?.id ? "HQ" : (spaceNames[bot.spaceId] ?? bot.spaceId)}
                  </span>
                </span>
                {bot.paused && <StatusBadge tone="warning">Paused</StatusBadge>}
              </button>
            );
          })}
        </nav>

        {selected && draft && (
          <div className="flex min-w-0 flex-1 flex-col gap-4">
            <div
              role="tablist"
              aria-label={`${selected.name} settings`}
              className="flex gap-1 overflow-x-auto border-b border-[var(--border-subtle)]"
            >
              {BOT_SUB_TABS.map((t) => {
                const active = subTab === t.id;
                return (
                  <button
                    key={t.id}
                    type="button"
                    role="tab"
                    aria-selected={active}
                    onClick={() => selectSubTab(t.id)}
                    className={`-mb-px whitespace-nowrap border-b-2 px-3 py-2 text-[0.78125rem] font-medium transition-colors cursor-pointer ${
                      active
                        ? "border-[var(--accent)] text-[var(--text-primary)]"
                        : "border-transparent text-[var(--text-secondary)] hover:text-[var(--text-primary)]"
                    }`}
                  >
                    {t.label}
                  </button>
                );
              })}
            </div>

            <SettingsDirtyProvider key={`${selected.id}:${subTab}`} onDirtyChange={setPanelDirty}>
            <div role="tabpanel">
              {subTab === "general" && (
                <BotGeneralSubTab
                  bot={selected}
                  draft={draft}
                  onDraftChange={setDraft}
                  onBotUpdated={onBotUpdated}
                  providers={providers}
                  settings={settings}
                />
              )}
              {subTab === "instructions" && <BotInstructionsSubTab bot={selected} />}
              {subTab === "memory" && <BotMemorySubTab bot={selected} />}
              {subTab === "plugins" && <BotPluginsMcpSubTab bot={selected} />}
              {subTab === "inbox" && <BotInboxSubTab bot={selected} />}
              {subTab === "schedules" && <BotSchedulesSubTab bot={selected} />}
            </div>
            </SettingsDirtyProvider>
          </div>
        )}
        {!loading && sorted.length === 0 && !error && (
          <div className="text-[0.78125rem] text-[var(--text-muted)]">No bots yet.</div>
        )}
      </div>
    </div>
  );
}
