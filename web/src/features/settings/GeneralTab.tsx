import { useEffect, useState } from "react";
import { LogOut, Monitor, Moon, Sparkles, Sun } from "lucide-react";
import type { AgentTarget, PermissionMode, ProviderInfo, ThinkingLevel } from "../../api";
import {
  updateSettings,
  type FullSettings,
  type UpdateSettingsRequest,
} from "../../api/settings";
import {
  FONT_SIZE_OPTIONS,
  useAppStore,
  useFontSize,
  useTheme,
  type ThemePreference,
} from "../../state";
import { useReportDirty } from "./dirtyState";
import {
  BTN_SECONDARY,
  FieldLabel,
  InlineBanner,
  radioGroupKeyDown,
  SaveBar,
  SELECT_CLASS,
  SettingsCard,
  SettingsPageHeader,
  TargetSelector,
  THINKING_LEVELS,
  ToggleSwitch,
} from "./shared";

const THEME_OPTIONS: Array<{ value: ThemePreference; label: string; icon: typeof Sun }> = [
  { value: "light", label: "Light", icon: Sun },
  { value: "dark", label: "Dark", icon: Moon },
  { value: "system", label: "System", icon: Monitor },
];

const PERMISSION_MODES: Array<{ value: PermissionMode; label: string; description: string }> = [
  { value: "Ask", label: "Ask", description: "Prompt before running sensitive tools" },
  { value: "Auto", label: "Auto (Classifier)", description: "Auto-approve safe tool calls via classifier" },
  { value: "Plan", label: "Plan", description: "Read-only planning mode" },
  { value: "FullAuto", label: "Full Auto", description: "Approve all tool calls automatically" },
];

/**
 * Shell status from `/health` (Windows): an error when shell tools can't run (no trusted Git
 * Bash), a warning when the Git Bash in use is a per-user install that weakens the security gate.
 */
function ShellStatusBanners() {
  const { api } = useAppStore();
  const [status, setStatus] = useState<{ error?: string | null; warning?: string | null }>({});
  useEffect(() => {
    let cancelled = false;
    // Deferred so a client without `getHealth` (test doubles) rejects instead of throwing.
    Promise.resolve()
      .then(() => api.getHealth())
      .then((h) => {
        if (!cancelled) setStatus({ error: h.shellError, warning: h.shellWarning });
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [api]);
  return (
    <>
      {status.error ? <InlineBanner tone="error" message={status.error} /> : null}
      {status.warning ? <InlineBanner tone="warning" message={status.warning} /> : null}
    </>
  );
}

interface GeneralTabProps {
  settings: FullSettings;
  providers: ProviderInfo[];
  onSettingsSaved: (next: FullSettings) => void;
  onOpenSetupWizard?: () => void;
}

export function GeneralTab({
  settings,
  providers,
  onSettingsSaved,
  onOpenSetupWizard,
}: GeneralTabProps) {
  const { api } = useAppStore();

  const [defaultTarget, setDefaultTarget] = useState<AgentTarget | undefined>(
    settings.defaultTarget,
  );
  const [thinkingLevel, setThinkingLevel] = useState<ThinkingLevel>(settings.thinkingLevel);
  const [permissionMode, setPermissionMode] = useState<PermissionMode>(settings.permissionMode);
  const [rootBotAutonomy, setRootBotAutonomy] = useState<"confirm" | "full">(
    settings.rootBotAutonomy === "full" ? "full" : "confirm",
  );
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [savedMsg, setSavedMsg] = useState<string | null>(null);

  // Reset the form when new settings arrive (e.g. after a save). Done during render, not in an
  // effect: an effect also ran after mount and could wipe an edit made right after the first
  // paint (#HorsieDev/212).
  const [formSettings, setFormSettings] = useState(settings);
  if (formSettings !== settings) {
    setFormSettings(settings);
    setDefaultTarget(settings.defaultTarget);
    setThinkingLevel(settings.thinkingLevel);
    setPermissionMode(settings.permissionMode);
    setRootBotAutonomy(settings.rootBotAutonomy === "full" ? "full" : "confirm");
  }

  const dirty =
    JSON.stringify(defaultTarget ?? null) !== JSON.stringify(settings.defaultTarget ?? null) ||
    thinkingLevel !== settings.thinkingLevel ||
    permissionMode !== settings.permissionMode ||
    rootBotAutonomy !== (settings.rootBotAutonomy === "full" ? "full" : "confirm");
  useReportDirty(dirty);

  const handleRevert = () => {
    setDefaultTarget(settings.defaultTarget);
    setThinkingLevel(settings.thinkingLevel);
    setPermissionMode(settings.permissionMode);
    setRootBotAutonomy(settings.rootBotAutonomy === "full" ? "full" : "confirm");
    setError(null);
    setSavedMsg(null);
  };

  const handleSave = async () => {
    if (saving) return;
    if (
      defaultTarget?.type === "Native" &&
      (!defaultTarget.value.providerId.trim() || !defaultTarget.value.modelId.trim())
    ) {
      setError("Please specify a model ID for the selected Native provider.");
      return;
    }
    setSaving(true);
    setError(null);
    setSavedMsg(null);
    try {
      const req: UpdateSettingsRequest = {
        thinkingLevel,
        permissionMode,
        rootBotAutonomy,
        ...(defaultTarget ? { defaultTarget } : { clearDefaultTarget: true }),
      };
      const updated = await updateSettings(api, req);
      onSettingsSaved(updated);
      setSavedMsg("General settings saved.");
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to save settings.");
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="space-y-5">
      <SettingsPageHeader
        title="General"
        description="Appearance, global default agent runtime, tool permissions, and root bot autonomy."
        actions={
          onOpenSetupWizard ? (
            <button type="button" onClick={onOpenSetupWizard} className={BTN_SECONDARY}>
              <Sparkles className="h-3.5 w-3.5 text-[var(--accent)]" />
              Setup Wizard
            </button>
          ) : undefined
        }
      />

      <ShellStatusBanners />
      {error && <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />}
      {savedMsg && (
        <InlineBanner tone="success" message={savedMsg} onDismiss={() => setSavedMsg(null)} />
      )}

      <AppearanceCard />

      <SettingsCard
        title="Global Default Runtime & Model"
        description="Used by new coding sessions and bots that do not specify a space or bot override."
      >
        <div className="space-y-4">
          <TargetSelector
            value={defaultTarget}
            onChange={setDefaultTarget}
            providers={providers}
            externalAgents={settings.externalAgents}
            allowInherit={true}
            inheritLabel="Auto-detect available runtime"
            idPrefix="global-default"
          />

          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <FieldLabel label="Default Thinking Level" htmlFor="global-thinking">
              <select
                id="global-thinking"
                value={thinkingLevel}
                onChange={(e) => setThinkingLevel(e.target.value as ThinkingLevel)}
                className={SELECT_CLASS}
              >
                {THINKING_LEVELS.map((lvl) => (
                  <option key={lvl} value={lvl}>
                    {lvl}
                  </option>
                ))}
              </select>
            </FieldLabel>

            <FieldLabel label="Tool Permission Mode" htmlFor="global-permission-mode">
              <select
                id="global-permission-mode"
                value={permissionMode}
                onChange={(e) => setPermissionMode(e.target.value as PermissionMode)}
                className={SELECT_CLASS}
              >
                {PERMISSION_MODES.map((m) => (
                  <option key={m.value} value={m.value}>
                    {m.label} — {m.description}
                  </option>
                ))}
              </select>
            </FieldLabel>
          </div>
        </div>
      </SettingsCard>

      <SettingsCard
        title="Root Bot Autonomy"
        description="Controls whether the root Horsie bot asks for confirmation before performing administrative fleet actions."
      >
        <div className="flex items-start justify-between gap-4">
          <div className="space-y-1">
            <div className="text-[0.8125rem] font-medium text-[var(--text-primary)]">
              Full autonomy mode (<code className="text-[0.75rem]">root_bot_autonomy</code>)
            </div>
            <p className="text-[0.75rem] text-[var(--text-secondary)]">
              {rootBotAutonomy === "full"
                ? "Full autonomy: Horsie can create spaces, configure bots, and manage fleet settings without asking for confirmation first."
                : "Confirm first (recommended): Horsie will ask for your confirmation before making sensitive fleet or space-level changes."}
            </p>
          </div>
          <ToggleSwitch
            id="root-bot-autonomy-toggle"
            checked={rootBotAutonomy === "full"}
            onChange={(checked) => setRootBotAutonomy(checked ? "full" : "confirm")}
            ariaLabel="Toggle full autonomy for root bot"
          />
        </div>
      </SettingsCard>

      <SaveBar dirty={dirty} saving={saving} onSave={() => void handleSave()} onRevert={handleRevert} />

      <BrowserSessionCard />
    </div>
  );
}

// Theme and text size: browser-only, so SettingsView also shows them while the server settings
// load or after they fail to (e.g. to leave Extra large when Settings is broken).
export function AppearanceCard() {
  const { preference, setPreference } = useTheme();
  const [fontSize, setFontSize] = useFontSize();
  return (
      <SettingsCard
        title="Appearance"
        description="Choose how Horsie looks in this browser."
      >
        <div
          role="radiogroup"
          aria-label="Theme preference"
          onKeyDown={(e) =>
            radioGroupKeyDown(e, THEME_OPTIONS.map((o) => o.value), preference, setPreference)
          }
          className="inline-flex rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-global)] p-1"
        >
          {THEME_OPTIONS.map(({ value, label, icon: Icon }) => {
            const active = preference === value;
            return (
              <button
                key={value}
                type="button"
                role="radio"
                aria-checked={active}
                tabIndex={active ? 0 : -1}
                onClick={() => setPreference(value)}
                className={`inline-flex items-center gap-1.5 rounded-md px-3 py-1.5 text-[0.78125rem] font-medium transition-colors cursor-pointer ${
                  active
                    ? "bg-[var(--bg-surface-elevated)] text-[var(--text-primary)] shadow-xs"
                    : "text-[var(--text-secondary)] hover:text-[var(--text-primary)]"
                }`}
              >
                <Icon className="h-3.5 w-3.5" />
                {label}
              </button>
            );
          })}
        </div>

        <div className="mt-4 space-y-1.5">
          <div
            id="ui-text-size-label"
            className="text-[0.78125rem] font-medium text-[var(--text-primary)]"
          >
            Text size
          </div>
          <div
            role="radiogroup"
            aria-labelledby="ui-text-size-label"
            onKeyDown={(e) =>
              radioGroupKeyDown(e, FONT_SIZE_OPTIONS.map((o) => o.value), fontSize, setFontSize)
            }
            className="inline-flex flex-wrap rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-global)] p-1"
          >
            {FONT_SIZE_OPTIONS.map(({ value, label, rootPx }) => {
              const active = fontSize === value;
              return (
                <button
                  key={value}
                  type="button"
                  role="radio"
                  aria-checked={active}
                  tabIndex={active ? 0 : -1}
                  onClick={() => setFontSize(value)}
                  className={`inline-flex items-baseline gap-1.5 rounded-md px-3 py-1.5 font-medium transition-colors cursor-pointer ${
                    active
                      ? "bg-[var(--bg-surface-elevated)] text-[var(--text-primary)] shadow-xs"
                      : "text-[var(--text-secondary)] hover:text-[var(--text-primary)]"
                  }`}
                >
                  {/* Previews body text at that size, independent of the current setting. */}
                  <span style={{ fontSize: `${rootPx * 0.84375}px` }} aria-hidden="true">
                    Aa
                  </span>
                  <span className="text-[0.78125rem]">{label}</span>
                </button>
              );
            })}
          </div>
          <p className="text-[0.75rem] text-[var(--text-muted)]">
            Scales all text in this browser. Saved in this browser only.
          </p>
        </div>
      </SettingsCard>
  );
}

// Sign Out (when auth is on): its only place in the UI, so SettingsView also shows it when the
// settings themselves fail to load.
export function BrowserSessionCard() {
  const { authRequired, signOut } = useAppStore();
  if (!authRequired) return null;
  return (
    <SettingsCard
      title="Browser Session"
      description="Clear the HttpOnly session cookie and return to the sign-in screen."
    >
      <button type="button" onClick={() => void signOut()} className={BTN_SECONDARY}>
        <LogOut className="h-3.5 w-3.5" />
        Sign Out
      </button>
    </SettingsCard>
  );
}
