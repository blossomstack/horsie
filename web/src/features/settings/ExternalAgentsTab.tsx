import { useCallback, useEffect, useState } from "react";
import { ExternalLink, Loader2, LogIn, LogOut, RefreshCw, X } from "lucide-react";
import type { ThinkingLevel } from "../../api";
import {
  cancelAgySignIn,
  cancelClaudeCodeSignIn,
  getAgyAuth,
  getClaudeCodeAuth,
  probeExternalAgents,
  signOutAgy,
  signOutClaudeCode,
  startAgySignIn,
  startClaudeCodeSignIn,
  submitAgySignInCode,
  submitClaudeCodeSignInCode,
  updateSettings,
  type ExternalAgentConfig,
  type ExternalAgentsConfig,
  type FullSettings,
  type RuntimeProbeInfo,
  type StartSignInResponse,
} from "../../api/settings";
import { ConfirmDialog } from "../../components";
import { useAppStore } from "../../state";
import { useReportDirty } from "./dirtyState";
import {
  EXTERNAL_RUNTIMES,
  mergeModels,
  normalizeExternalAgents,
  probeIdMatches,
  runtimeProbeStatus,
  type ExternalRuntimeMeta,
} from "./settingsLogic";
import {
  BTN_PRIMARY,
  BTN_SECONDARY,
  FieldLabel,
  InlineBanner,
  INPUT_CLASS,
  SaveBar,
  SELECT_CLASS,
  SettingsCard,
  SettingsPageHeader,
  StatusBadge,
  TagListEditor,
  THINKING_LEVELS,
  ToggleSwitch,
} from "./shared";

export function ExternalAgentsTab({
  settings,
  onSettingsSaved,
}: {
  settings: FullSettings;
  onSettingsSaved: (next: FullSettings) => void;
}) {
  const { api } = useAppStore();
  const [draft, setDraft] = useState<ExternalAgentsConfig>(() =>
    normalizeExternalAgents(settings.externalAgents),
  );
  const [probe, setProbe] = useState<RuntimeProbeInfo[] | null>(null);
  const [probing, setProbing] = useState(false);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);

  useEffect(() => {
    setDraft(normalizeExternalAgents(settings.externalAgents));
  }, [settings.externalAgents]);

  const runProbe = useCallback(async () => {
    setProbing(true);
    try {
      const res = await probeExternalAgents(api);
      setProbe(res.runtimes);
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to detect external agents");
    } finally {
      setProbing(false);
    }
  }, [api]);

  useEffect(() => {
    void runProbe();
  }, [runProbe]);

  const baseline = normalizeExternalAgents(settings.externalAgents);
  const dirty = JSON.stringify(draft) !== JSON.stringify(baseline);
  useReportDirty(dirty);

  const onSave = async () => {
    setSaving(true);
    setError(null);
    setNotice(null);
    try {
      const next = await updateSettings(api, { externalAgents: draft });
      onSettingsSaved(next);
      setNotice("External agent settings saved");
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to save");
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="flex flex-col gap-5">
      <SettingsPageHeader
        title="External Agents"
        description="Delegate turns to local agent CLIs. Horsie detects installed binaries and their models."
        actions={
          <button type="button" className={BTN_SECONDARY} onClick={() => void runProbe()} disabled={probing}>
            <RefreshCw className={`h-3.5 w-3.5 ${probing ? "animate-spin" : ""}`} />
            Detect
          </button>
        }
      />
      {error && <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />}
      {notice && <InlineBanner tone="success" message={notice} onDismiss={() => setNotice(null)} />}

      {EXTERNAL_RUNTIMES.map((meta) => (
        <RuntimeCard
          key={meta.key}
          meta={meta}
          config={draft[meta.key] as ExternalAgentConfig}
          probe={probe?.find((r) => probeIdMatches(meta, r.runtimeId))}
          probing={probing}
          onChange={(next) => setDraft((d) => ({ ...d, [meta.key]: next }))}
        />
      ))}

      <SaveBar
        dirty={dirty}
        saving={saving}
        onSave={() => void onSave()}
        onRevert={() => setDraft(baseline)}
      />
    </div>
  );
}

function RuntimeCard({
  meta,
  config,
  probe,
  probing,
  onChange,
}: {
  meta: ExternalRuntimeMeta;
  config: ExternalAgentConfig;
  probe?: RuntimeProbeInfo;
  probing: boolean;
  onChange: (next: ExternalAgentConfig) => void;
}) {
  const idp = `ext-${meta.key}`;
  const discovered = probe?.discoveredModels ?? [];
  const suggestions = mergeModels(config.models, discovered);
  const missingDiscovered = discovered.filter((m) => !config.models.includes(m));
  const status = runtimeProbeStatus(probe, probing);

  return (
    <SettingsCard
      title={meta.label}
      description={
        probe?.resolvedBinaryPath
          ? `${probe.resolvedBinaryPath}${probe.version ? ` · ${probe.version}` : ""}`
          : `Binary: ${config.binaryPath || meta.defaultBinary}`
      }
      badge={<StatusBadge tone={status.badgeTone}>{status.label}</StatusBadge>}
      actions={
        <label className="flex items-center gap-2 text-[0.78125rem] text-[var(--text-secondary)]">
          Enabled
          <ToggleSwitch
            ariaLabel={`Enable ${meta.label}`}
            checked={config.enabled}
            onChange={(v) => onChange({ ...config, enabled: v })}
          />
        </label>
      }
    >
      <div className="flex flex-col gap-3">
        {probe?.error && status.bannerTone && <InlineBanner tone={status.bannerTone} message={probe.error} />}
        <div className="grid gap-3 sm:grid-cols-2">
          <FieldLabel label="Binary Path" htmlFor={`${idp}-bin`}>
            <input
              id={`${idp}-bin`}
              className={INPUT_CLASS}
              value={config.binaryPath}
              placeholder={meta.defaultBinary}
              onChange={(e) => onChange({ ...config, binaryPath: e.target.value })}
            />
          </FieldLabel>
          <FieldLabel label="Default Model" htmlFor={`${idp}-model`}>
            <input
              id={`${idp}-model`}
              className={INPUT_CLASS}
              list={`${idp}-models`}
              value={config.defaultModel ?? ""}
              placeholder={probe?.defaultModel ?? "Runtime default"}
              onChange={(e) =>
                onChange({ ...config, defaultModel: e.target.value.trim() ? e.target.value : undefined })
              }
            />
            <datalist id={`${idp}-models`}>
              {suggestions.map((m) => (
                <option key={m} value={m} />
              ))}
            </datalist>
          </FieldLabel>
          <FieldLabel label="Default Thinking" htmlFor={`${idp}-thinking`}>
            <select
              id={`${idp}-thinking`}
              className={SELECT_CLASS}
              value={config.defaultThinkingLevel ?? ""}
              onChange={(e) =>
                onChange({
                  ...config,
                  defaultThinkingLevel: (e.target.value || undefined) as ThinkingLevel | undefined,
                })
              }
            >
              <option value="">Runtime default</option>
              {THINKING_LEVELS.map((l) => (
                <option key={l} value={l}>
                  {l}
                </option>
              ))}
            </select>
          </FieldLabel>
          {meta.key === "claudeCode" && (
            <FieldLabel
              label="Background Task Timeout (s)"
              hint="How long an idle CLI with background tasks stays alive"
              htmlFor={`${idp}-bg`}
            >
              <input
                id={`${idp}-bg`}
                type="number"
                min={0}
                className={INPUT_CLASS}
                value={config.backgroundTaskTimeoutSecs ?? ""}
                placeholder="7200"
                onChange={(e) =>
                  onChange({
                    ...config,
                    backgroundTaskTimeoutSecs:
                      e.target.value === "" ? undefined : Math.max(0, Number(e.target.value)),
                  })
                }
              />
            </FieldLabel>
          )}
        </div>

        <FieldLabel label="Curated Models" hint="Shown in model pickers for this runtime">
          <TagListEditor
            items={config.models}
            onChange={(models) => onChange({ ...config, models })}
            placeholder="model id"
            emptyText="No curated models — the runtime's defaults are used."
          />
          {missingDiscovered.length > 0 && (
            <button
              type="button"
              className={`${BTN_SECONDARY} mt-2`}
              onClick={() => onChange({ ...config, models: mergeModels(config.models, discovered) })}
            >
              Add {missingDiscovered.length} discovered model{missingDiscovered.length === 1 ? "" : "s"}
            </button>
          )}
        </FieldLabel>

        <FieldLabel label="Extra CLI Arguments">
          <TagListEditor
            items={config.extraArgs}
            onChange={(extraArgs) => onChange({ ...config, extraArgs })}
            placeholder="--flag"
          />
        </FieldLabel>

        {meta.hasAuth && <RuntimeAuthPanel runtime={meta.key === "agy" ? "agy" : "claudeCode"} label={meta.label} />}
      </div>
    </SettingsCard>
  );
}

interface AuthState {
  signedIn: boolean;
  detail?: string;
  activeSignInId?: string;
}

export function RuntimeAuthPanel({ runtime, label }: { runtime: "claudeCode" | "agy"; label: string }) {
  const { api } = useAppStore();
  const [auth, setAuth] = useState<AuthState | null>(null);
  const [pending, setPending] = useState<StartSignInResponse | null>(null);
  const [code, setCode] = useState("");
  const [busy, setBusy] = useState(false);
  const [confirmSignOut, setConfirmSignOut] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const ops =
    runtime === "claudeCode"
      ? {
          get: async (): Promise<AuthState> => {
            const s = await getClaudeCodeAuth(api);
            return {
              signedIn: s.tokenConfigured,
              detail: s.savedAt ? `Token saved ${new Date(s.savedAt).toLocaleString()}` : undefined,
              activeSignInId: s.activeSignInId,
            };
          },
          start: () => startClaudeCodeSignIn(api),
          submit: (id: string, c: string) => submitClaudeCodeSignInCode(api, id, c),
          cancel: (id: string) => cancelClaudeCodeSignIn(api, id),
          signOut: () => signOutClaudeCode(api),
        }
      : {
          get: async (): Promise<AuthState> => {
            const s = await getAgyAuth(api);
            return { signedIn: s.signedIn, activeSignInId: s.activeSignInId };
          },
          start: () => startAgySignIn(api),
          submit: (id: string, c: string) => submitAgySignInCode(api, id, c),
          cancel: (id: string) => cancelAgySignIn(api, id),
          signOut: () => signOutAgy(api),
        };

  const refresh = useCallback(async () => {
    try {
      setAuth(await ops.get());
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to load sign-in status");
    }
  }, [api, runtime]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const wrap = async (fn: () => Promise<void>) => {
    setBusy(true);
    setError(null);
    try {
      await fn();
    } catch (e) {
      setError(e instanceof Error ? e.message : "Request failed");
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] p-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2 text-[0.78125rem]">
          <span className="font-medium text-[var(--text-primary)]">Sign-in</span>
          {auth === null ? (
            <StatusBadge tone="neutral">Checking…</StatusBadge>
          ) : auth.signedIn ? (
            <StatusBadge tone="success">Signed in</StatusBadge>
          ) : (
            <StatusBadge tone="warning">Signed out</StatusBadge>
          )}
          {auth?.detail && <span className="text-[0.71875rem] text-[var(--text-muted)]">{auth.detail}</span>}
        </div>
        <div className="flex gap-2">
          {auth?.signedIn ? (
            <button
              type="button"
              className={BTN_SECONDARY}
              disabled={busy}
              onClick={() => setConfirmSignOut(true)}
            >
              <LogOut className="h-3.5 w-3.5" /> Sign out
            </button>
          ) : (
            !pending && (
              <button
                type="button"
                className={BTN_PRIMARY}
                disabled={busy || auth === null}
                onClick={() =>
                  void wrap(async () => {
                    const res = await ops.start();
                    setPending(res);
                    setCode("");
                    window.open(res.url, "_blank", "noopener,noreferrer");
                  })
                }
              >
                {busy ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <LogIn className="h-3.5 w-3.5" />}
                Sign in to {label}
              </button>
            )
          )}
        </div>
      </div>
      {error && (
        <div className="mt-2">
          <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />
        </div>
      )}
      {pending && (
        <form
          className="mt-3 flex flex-col gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            if (!code.trim()) return;
            void wrap(async () => {
              await ops.submit(pending.signInId, code.trim());
              setPending(null);
              setCode("");
              await refresh();
            });
          }}
        >
          <p className="text-[0.75rem] text-[var(--text-secondary)]">
            Finish signing in at{" "}
            <a
              href={pending.url}
              target="_blank"
              rel="noopener noreferrer"
              className="inline-flex items-center gap-0.5 text-[var(--accent-text)] underline"
            >
              the provider page <ExternalLink className="h-3 w-3" />
            </a>
            , then paste the code shown there.
          </p>
          <div className="flex gap-2">
            <input
              aria-label={`${label} sign-in code`}
              className={INPUT_CLASS}
              value={code}
              onChange={(e) => setCode(e.target.value)}
              placeholder="Authorization code"
            />
            <button type="submit" className={BTN_PRIMARY} disabled={busy || !code.trim()}>
              Submit
            </button>
            <button
              type="button"
              className={BTN_SECONDARY}
              disabled={busy}
              aria-label="Cancel sign-in"
              onClick={() =>
                void wrap(async () => {
                  await ops.cancel(pending.signInId).catch(() => undefined);
                  setPending(null);
                })
              }
            >
              <X className="h-3.5 w-3.5" />
            </button>
          </div>
        </form>
      )}

      <ConfirmDialog
        open={confirmSignOut}
        title={`Sign out of ${label}?`}
        description={`Turns using ${label} will fail until you sign in again.`}
        confirmLabel="Sign out"
        confirmingLabel="Signing out…"
        onConfirm={async () => {
          setBusy(true);
          setError(null);
          try {
            await ops.signOut();
            await refresh();
            setConfirmSignOut(false);
          } finally {
            setBusy(false);
          }
        }}
        onCancel={() => setConfirmSignOut(false)}
      />
    </div>
  );
}
