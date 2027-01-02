import { useCallback, useEffect, useState, type ComponentType } from "react";
import {
  ArrowLeft,
  BarChart3,
  Bot,
  Folder,
  KeyRound,
  Loader2,
  LockKeyhole,
  Settings,
  SlidersHorizontal,
  SquareTerminal,
} from "lucide-react";
import type { ProviderInfo } from "../../api";
import { getSettings, listProviders, type FullSettings } from "../../api/settings";
import { useAppStore, useRouter, type SettingsTabId } from "../../state";
import { AdvancedTab } from "./AdvancedTab";
import { BotsTab } from "./BotsTab";
import { ExternalAgentsTab } from "./ExternalAgentsTab";
import { AppearanceCard, BrowserSessionCard, GeneralTab } from "./GeneralTab";
import { ProvidersTab } from "./ProvidersTab";
import {
  resolveSettingsTab,
  SETTINGS_NAV_GROUPS,
  SETTINGS_TAB_META,
  type SettingsTabMeta,
} from "./settingsLogic";
import { confirmDiscard, SettingsDirtyProvider, useAnySettingsDirty } from "./dirtyState";
import { BTN_SECONDARY, InlineBanner } from "./shared";
import { SecretsTab } from "./SecretsTab";
import { SpacesTab } from "./SpacesTab";
import { StatsTab } from "./StatsTab";

const TAB_META_BY_ID: Record<SettingsTabId, SettingsTabMeta> = Object.fromEntries(
  SETTINGS_TAB_META.map((t) => [t.id, t]),
) as Record<SettingsTabId, SettingsTabMeta>;

const TAB_ICONS: Record<SettingsTabId, ComponentType<{ className?: string }>> = {
  general: Settings,
  spaces: Folder,
  bots: Bot,
  stats: BarChart3,
  secrets: LockKeyhole,
  providers: KeyRound,
  "external-agents": SquareTerminal,
  advanced: SlidersHorizontal,
};

/**
 * Full-width two-column Settings view. `Esc` or `← Back` returns to the view that was open
 * before Settings.
 */
interface SettingsViewProps {
  spaceId?: string;
  tab?: SettingsTabId;
  /** Secrets tab deep link. */
  secretSpaceId?: string;
  secretName?: string;
}

export function SettingsView(props: SettingsViewProps) {
  return (
    <SettingsDirtyProvider>
      <SettingsViewInner {...props} />
    </SettingsDirtyProvider>
  );
}

function SettingsViewInner({ spaceId, tab, secretSpaceId, secretName }: SettingsViewProps) {
  const { api, quickSwitcherOpen, setupWizardOpen, setSetupWizardOpen } = useAppStore();
  const { navigate, exitSettings: rawExitSettings } = useRouter();
  const anyDirty = useAnySettingsDirty();
  // Leaving Settings (Esc / Back) or switching tabs unmounts the forms, so confirm first.
  const exitSettings = useCallback(() => {
    if (confirmDiscard(anyDirty)) rawExitSettings();
  }, [anyDirty, rawExitSettings]);
  const activeTab = resolveSettingsTab(tab, spaceId);

  const [settings, setSettings] = useState<FullSettings | null>(null);
  const [providers, setProviders] = useState<ProviderInfo[]>([]);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(async () => {
    setError(null);
    try {
      const [s, p] = await Promise.all([
        getSettings(api),
        listProviders(api).catch(() => ({ providers: [] as ProviderInfo[] })),
      ]);
      setSettings(s);
      setProviders(p.providers);
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to load settings");
    }
  }, [api]);

  useEffect(() => {
    void load();
  }, [load]);

  const refreshProviders = useCallback(() => {
    listProviders(api)
      .then((p) => setProviders(p.providers))
      .catch(() => {});
  }, [api]);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || e.defaultPrevented) return;
      if (quickSwitcherOpen || setupWizardOpen) return;
      // Let open dialogs / native confirm flows consume Escape first.
      if (document.querySelector('[role="dialog"][aria-modal="true"]')) return;
      e.preventDefault();
      // First Esc inside a field just leaves the field, so unsaved edits aren't lost.
      const target = e.target as HTMLElement | null;
      if (target && (target.matches?.("input, textarea, select") || target.isContentEditable)) {
        target.blur();
        return;
      }
      exitSettings();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [exitSettings, quickSwitcherOpen, setupWizardOpen]);

  const selectTab = (next: SettingsTabId) => {
    if (next === activeTab || !confirmDiscard(anyDirty)) return;
    navigate({ kind: "settings", spaceId, tab: next }, { replace: true });
  };

  const isSpacesMasterDetail = Boolean(settings && !error && activeTab === "spaces");
  const isWideTab = activeTab === "bots" || activeTab === "stats";

  return (
    <div className="flex h-full w-full overflow-hidden bg-[var(--bg-canvas)] text-[var(--text-primary)]">
      <aside className="hidden w-[13.5rem] shrink-0 flex-col border-r border-[var(--border-subtle)] bg-[var(--bg-rail-global)] md:flex">
        <div className="flex flex-col gap-2 border-b border-[var(--border-subtle)] px-3 py-2.5">
          <button type="button" onClick={exitSettings} className={`${BTN_SECONDARY} w-full justify-start`}>
            <ArrowLeft className="h-3.5 w-3.5" />
            Back
            <kbd className="ml-auto rounded bg-[var(--bg-kbd)] px-1.5 py-0.5 text-[0.625rem] text-[var(--text-muted)]">
              ESC
            </kbd>
          </button>
          <div className="flex items-center gap-2 px-1.5 pt-0.5">
            <Settings className="h-3.5 w-3.5 text-[var(--text-muted)]" />
            <span className="text-[0.84375rem] font-semibold text-[var(--text-primary)]">Settings</span>
          </div>
        </div>
        <nav
          aria-label="Settings sections"
          className="flex min-h-0 flex-1 flex-col gap-4 overflow-y-auto px-2.5 py-3"
        >
          {SETTINGS_NAV_GROUPS.map((group) => (
            <div key={group.id} className="flex flex-col gap-0.5">
              <div className="px-2.5 pb-1 text-[0.65625rem] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
                {group.label}
              </div>
              {group.tabs.map((tabId) => {
                const t = TAB_META_BY_ID[tabId];
                const Icon = TAB_ICONS[tabId];
                const active = t.id === activeTab;
                return (
                  <button
                    key={t.id}
                    type="button"
                    aria-current={active ? "page" : undefined}
                    onClick={() => selectTab(t.id)}
                    className={`flex w-full cursor-pointer items-center gap-2 rounded-md border px-2.5 py-1.5 text-left text-[0.8125rem] transition-colors ${
                      active
                        ? "border-[var(--accent)]/30 bg-[var(--accent-soft)] font-medium text-[var(--text-primary)]"
                        : "border-transparent text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                    }`}
                  >
                    <Icon
                      className={`h-3.5 w-3.5 shrink-0 ${
                        active ? "text-[var(--accent-text)]" : "text-[var(--text-muted)]"
                      }`}
                    />
                    <span className="min-w-0 flex-1 truncate">{t.label}</span>
                  </button>
                );
              })}
            </div>
          ))}
        </nav>
      </aside>

      <main className="flex min-w-0 flex-1 flex-col overflow-hidden">
        {/* Mobile header: back + section picker */}
        <div className="flex shrink-0 items-center gap-2 border-b border-[var(--border-subtle)] px-3 py-2 md:hidden">
          <button type="button" onClick={exitSettings} className={BTN_SECONDARY} aria-label="Back">
            <ArrowLeft className="h-3.5 w-3.5" />
          </button>
          <select
            aria-label="Settings section"
            value={activeTab}
            onChange={(e) => selectTab(e.target.value as SettingsTabId)}
            className="flex-1 rounded-lg border border-[var(--border-strong)] bg-[var(--bg-input)] px-2.5 py-1.5 text-[0.8125rem]"
          >
            {SETTINGS_NAV_GROUPS.map((group) => (
              <optgroup key={group.id} label={group.label}>
                {group.tabs.map((tabId) => {
                  const t = TAB_META_BY_ID[tabId];
                  return (
                    <option key={t.id} value={t.id}>
                      {t.label}
                    </option>
                  );
                })}
              </optgroup>
            ))}
          </select>
        </div>

        {isSpacesMasterDetail && settings ? (
          <div className="flex min-h-0 flex-1 overflow-hidden">
            <SpacesTab settings={settings} providers={providers} initialSpaceId={spaceId} />
          </div>
        ) : (
          <div className="min-h-0 flex-1 overflow-y-auto">
            <div
              data-testid="settings-content-container"
              className={`flex w-full flex-col gap-5 px-5 py-6 md:px-8 ${
                isWideTab ? "max-w-[60rem]" : "max-w-[47.5rem]"
              }`}
            >
              {error && (
                <InlineBanner tone="error" message={error} onDismiss={() => void load()} />
              )}
              {/* Browser-only General cards don't need the server settings. */}
              {!settings && activeTab === "general" && <AppearanceCard />}
              {error && !settings && activeTab === "general" && <BrowserSessionCard />}
              {!settings && !error && (
                <div className="flex items-center gap-2 text-[0.8125rem] text-[var(--text-muted)]">
                  <Loader2 className="h-4 w-4 animate-spin" /> Loading settings…
                </div>
              )}
              {settings && (
                <>
                  {activeTab === "general" && (
                    <GeneralTab
                      settings={settings}
                      providers={providers}
                      onSettingsSaved={setSettings}
                      onOpenSetupWizard={() => setSetupWizardOpen(true)}
                    />
                  )}
                  {activeTab === "bots" && (
                    <BotsTab settings={settings} providers={providers} initialSpaceId={spaceId} />
                  )}
                  {activeTab === "providers" && <ProvidersTab onProvidersChanged={refreshProviders} />}
                  {activeTab === "external-agents" && (
                    <ExternalAgentsTab settings={settings} onSettingsSaved={setSettings} />
                  )}
                  {activeTab === "advanced" && (
                    <AdvancedTab settings={settings} providers={providers} onSettingsSaved={setSettings} />
                  )}
                  {activeTab === "stats" && <StatsTab />}
                  {activeTab === "secrets" && (
                    <SecretsTab initialSpaceId={secretSpaceId ?? spaceId} initialName={secretName} />
                  )}
                </>
              )}
            </div>
          </div>
        )}
      </main>
    </div>
  );
}
