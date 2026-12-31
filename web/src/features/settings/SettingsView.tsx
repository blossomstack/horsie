import { useCallback, useEffect, useState } from "react";
import { ArrowLeft, Loader2, Settings } from "lucide-react";
import type { ProviderInfo } from "../../api";
import { getSettings, listProviders, type FullSettings } from "../../api/settings";
import { useAppStore, useRouter, type SettingsTabId } from "../../state";
import { AdvancedTab } from "./AdvancedTab";
import { BotsTab } from "./BotsTab";
import { ExternalAgentsTab } from "./ExternalAgentsTab";
import { AppearanceCard, BrowserSessionCard, GeneralTab } from "./GeneralTab";
import { ProvidersTab } from "./ProvidersTab";
import { resolveSettingsTab, SETTINGS_TAB_META } from "./settingsLogic";
import { confirmDiscard, SettingsDirtyProvider, useAnySettingsDirty } from "./dirtyState";
import { BTN_SECONDARY, InlineBanner } from "./shared";
import { SpacesTab } from "./SpacesTab";
import { StatsTab } from "./StatsTab";

/**
 * Full-width two-column Settings view. `Esc` or `← Back` returns to the view that was open
 * before Settings.
 */
export function SettingsView(props: { spaceId?: string; tab?: SettingsTabId }) {
  return (
    <SettingsDirtyProvider>
      <SettingsViewInner {...props} />
    </SettingsDirtyProvider>
  );
}

function SettingsViewInner({ spaceId, tab }: { spaceId?: string; tab?: SettingsTabId }) {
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

  return (
    <div className="flex h-full w-full overflow-hidden bg-[var(--bg-canvas)] text-[var(--text-primary)]">
      <aside className="hidden w-[14.5rem] shrink-0 flex-col border-r border-[var(--border-subtle)] bg-[var(--bg-rail-global)] md:flex">
        <div className="px-3 pb-2 pt-3">
          <button type="button" onClick={exitSettings} className={`${BTN_SECONDARY} w-full justify-start`}>
            <ArrowLeft className="h-3.5 w-3.5" />
            Back
            <kbd className="ml-auto rounded bg-[var(--bg-kbd)] px-1.5 py-0.5 text-[0.625rem] text-[var(--text-muted)]">
              ESC
            </kbd>
          </button>
        </div>
        <div className="flex items-center gap-2 px-4 pb-2 pt-2">
          <Settings className="h-4 w-4 text-[var(--accent)]" />
          <span className="text-[0.8125rem] font-semibold">Settings</span>
        </div>
        <nav aria-label="Settings sections" className="flex flex-col gap-0.5 px-2 pb-3">
          {SETTINGS_TAB_META.map((t) => {
            const active = t.id === activeTab;
            return (
              <button
                key={t.id}
                type="button"
                aria-current={active ? "page" : undefined}
                onClick={() => selectTab(t.id)}
                className={`flex flex-col items-start rounded-lg px-2.5 py-1.5 text-left transition-colors cursor-pointer ${
                  active
                    ? "bg-[var(--bg-active)] text-[var(--text-primary)]"
                    : "text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                }`}
              >
                <span className="text-[0.8125rem] font-medium">{t.label}</span>
                <span className="text-[0.6875rem] text-[var(--text-muted)]">{t.description}</span>
              </button>
            );
          })}
        </nav>
      </aside>

      <main className="flex min-w-0 flex-1 flex-col">
        {/* Mobile header: back + section picker */}
        <div className="flex items-center gap-2 border-b border-[var(--border-subtle)] px-3 py-2 md:hidden">
          <button type="button" onClick={exitSettings} className={BTN_SECONDARY} aria-label="Back">
            <ArrowLeft className="h-3.5 w-3.5" />
          </button>
          <select
            aria-label="Settings section"
            value={activeTab}
            onChange={(e) => selectTab(e.target.value as SettingsTabId)}
            className="flex-1 rounded-lg border border-[var(--border-strong)] bg-[var(--bg-input)] px-2.5 py-1.5 text-[0.8125rem]"
          >
            {SETTINGS_TAB_META.map((t) => (
              <option key={t.id} value={t.id}>
                {t.label}
              </option>
            ))}
          </select>
        </div>

        <div className="min-h-0 flex-1 overflow-y-auto">
          <div className="mx-auto flex max-w-[60rem] flex-col gap-5 px-5 py-6 md:px-8">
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
                {activeTab === "spaces" && (
                  <SpacesTab settings={settings} providers={providers} initialSpaceId={spaceId} />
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
              </>
            )}
          </div>
        </div>
      </main>
    </div>
  );
}
