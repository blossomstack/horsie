import { useEffect, useState } from "react";
import { Bot, Check, ChevronLeft, ChevronRight, Cpu, KeyRound, Sparkles, Terminal } from "lucide-react";
import {
  getAgyAuth,
  getClaudeCodeAuth,
  getSettings,
  listProviderConfigs,
  probeExternalAgents,
  updateProviderConfig,
  updateSettings,
  type RuntimeProbeInfo,
} from "../../api/settings";
import { HorsieLogo } from "../../components/HorsieLogo";
import { useAppStore } from "../../state";
import { RuntimeAuthPanel } from "../settings/ExternalAgentsTab";
import {
  decideStartupOnboarding,
  describeTarget,
  EXTERNAL_RUNTIMES,
  hasNonDemoDefaultTarget,
  hasRealProvider,
  NATIVE_DEFAULT_MODELS,
  normalizeExternalAgents,
  probeIdMatches,
  readOnboardingCompleted,
  WIZARD_STEPS,
  wizardChoiceToTarget,
  writeOnboardingCompleted,
  type WizardRuntimeChoice,
  type WizardStep,
} from "../settings/settingsLogic";
import { BTN_PRIMARY, BTN_SECONDARY, FieldLabel, InlineBanner, INPUT_CLASS, SELECT_CLASS } from "../settings/shared";

const STEP_TITLES: Record<WizardStep, string> = {
  welcome: "Welcome",
  runtime: "Runtime & Model",
  ready: "Ready",
};

const CHOICES: Array<{
  id: WizardRuntimeChoice;
  label: string;
  description: string;
  icon: typeof Bot;
}> = [
  { id: "ClaudeCode", label: "Claude Code", description: "Use your local Claude Code CLI", icon: Terminal },
  { id: "Pi", label: "Pi Agent", description: "Use the Pi coding agent CLI", icon: Bot },
  { id: "Agy", label: "Antigravity", description: "Use the Antigravity (agy) CLI", icon: Sparkles },
  { id: "Native", label: "Native Providers", description: "Bring your own API key", icon: Cpu },
];

const NATIVE_PROVIDERS = [
  { id: "anthropic", label: "Anthropic" },
  { id: "openai", label: "OpenAI / Local" },
  { id: "vertex", label: "Vertex" },
];

/**
 * Runs the desktop startup rule once per authenticated load: auto-opens the wizard only on a
 * fresh, unconfigured install; silently marks onboarding done for configured users.
 */
export function useStartupOnboarding() {
  const { api, authPhase, setSetupWizardOpen } = useAppStore();
  useEffect(() => {
    if (authPhase !== "authenticated" || readOnboardingCompleted()) return;
    let cancelled = false;
    void (async () => {
      const [providers, settings, cc, agy, probe] = await Promise.all([
        listProviderConfigs(api).then((r) => r.providers).catch(() => null),
        getSettings(api).catch(() => null),
        getClaudeCodeAuth(api).then((s) => s.tokenConfigured).catch(() => undefined),
        getAgyAuth(api).then((s) => s.signedIn).catch(() => undefined),
        probeExternalAgents(api).then((r) => r.runtimes).catch(() => [] as RuntimeProbeInfo[]),
      ]);
      if (cancelled || providers === null || settings === null) return;
      const decision = decideStartupOnboarding({
        onboardingCompleted: false,
        hasRealProvider: hasRealProvider(providers),
        hasNonDemoDefault: hasNonDemoDefaultTarget(settings.defaultTarget),
        claudeCodeSignedIn: cc,
        agySignedIn: agy,
        piAvailable: probe.some((r) => r.runtimeId === "pi" && r.available),
      });
      if (decision === "mark-completed") writeOnboardingCompleted();
      else if (decision === "open") setSetupWizardOpen(true);
    })();
    return () => {
      cancelled = true;
    };
  }, [api, authPhase, setSetupWizardOpen]);
}

export function SetupWizard() {
  const { api, setupWizardOpen, setSetupWizardOpen } = useAppStore();
  const [step, setStep] = useState<WizardStep>("welcome");
  const [choice, setChoice] = useState<WizardRuntimeChoice>("ClaudeCode");
  const [model, setModel] = useState("");
  const [nativeProvider, setNativeProvider] = useState("anthropic");
  const [apiKey, setApiKey] = useState("");
  const [projectId, setProjectId] = useState("");
  const [probe, setProbe] = useState<RuntimeProbeInfo[] | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!setupWizardOpen) return;
    setStep("welcome");
    setError(null);
    probeExternalAgents(api)
      .then((r) => setProbe(r.runtimes))
      .catch(() => setProbe([]));
  }, [setupWizardOpen, api]);

  if (!setupWizardOpen) return null;

  const close = () => {
    writeOnboardingCompleted();
    setSetupWizardOpen(false);
  };

  const runtimeMeta = EXTERNAL_RUNTIMES.find((r) => r.key === (choice === "ClaudeCode" ? "claudeCode" : choice === "Pi" ? "pi" : "agy"));
  const probeInfo =
    choice !== "Native" && runtimeMeta ? probe?.find((r) => probeIdMatches(runtimeMeta, r.runtimeId)) : undefined;
  const target = wizardChoiceToTarget(choice, model, nativeProvider);
  const stepIndex = WIZARD_STEPS.indexOf(step);

  const finish = async () => {
    setSaving(true);
    setError(null);
    try {
      if (choice === "Native") {
        if (apiKey.trim() || projectId.trim()) {
          await updateProviderConfig(api, nativeProvider, {
            apiKey: apiKey.trim() || undefined,
            projectId: nativeProvider === "vertex" ? projectId.trim() || undefined : undefined,
          });
        }
        await updateSettings(api, { defaultTarget: target });
      } else {
        const current = await getSettings(api);
        const ext = normalizeExternalAgents(current.externalAgents);
        const key = runtimeMeta!.key;
        ext[key] = { ...ext[key]!, enabled: true };
        await updateSettings(api, { defaultTarget: target, externalAgents: ext });
      }
      close();
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to save setup");
    } finally {
      setSaving(false);
    }
  };

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label="Initial setup"
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 px-4 backdrop-blur-[2px]"
    >
      <div
        className="flex max-h-[90vh] w-full max-w-[38.75rem] flex-col overflow-hidden rounded-2xl border border-[var(--border-subtle)] bg-[var(--bg-surface-elevated)]"
        style={{ boxShadow: "var(--shadow-lg)" }}
      >
        <ol className="flex items-center gap-2 border-b border-[var(--border-subtle)] px-5 py-3 text-[0.75rem]">
          {WIZARD_STEPS.map((s, i) => (
            <li key={s} className="flex items-center gap-2">
              <span
                aria-current={s === step ? "step" : undefined}
                className={`inline-flex h-5 w-5 items-center justify-center rounded-full text-[0.6875rem] font-semibold ${
                  i < stepIndex
                    ? "bg-[var(--accent)] text-white"
                    : i === stepIndex
                      ? "border border-[var(--accent)] text-[var(--accent-text)]"
                      : "border border-[var(--border-strong)] text-[var(--text-muted)]"
                }`}
              >
                {i < stepIndex ? <Check className="h-3 w-3" /> : i + 1}
              </span>
              <span className={i === stepIndex ? "font-medium text-[var(--text-primary)]" : "text-[var(--text-muted)]"}>
                {STEP_TITLES[s]}
              </span>
              {i < WIZARD_STEPS.length - 1 && <span className="mx-1 h-px w-6 bg-[var(--border-strong)]" />}
            </li>
          ))}
        </ol>

        <div className="min-h-0 flex-1 overflow-y-auto px-6 py-5">
          {error && (
            <div className="mb-3">
              <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />
            </div>
          )}

          {step === "welcome" && (
            <div className="flex flex-col items-center gap-3 py-6 text-center">
              <HorsieLogo size={48} />
              <h2 className="text-[1.25rem] font-semibold tracking-tight">Welcome to Horsie</h2>
              <p className="max-w-[27.5rem] text-[0.8125rem] text-[var(--text-secondary)]">
                Horsie runs coding agents across your spaces, with maintainer bots that triage
                issues, schedule work, and keep you in the loop. Pick a runtime to get started —
                you can change it any time in Settings.
              </p>
            </div>
          )}

          {step === "runtime" && (
            <div className="flex flex-col gap-4">
              <div role="radiogroup" aria-label="Runtime" className="grid gap-2 sm:grid-cols-2">
                {CHOICES.map((c) => {
                  const active = c.id === choice;
                  const meta =
                    c.id === "Native"
                      ? undefined
                      : EXTERNAL_RUNTIMES.find((r) => r.label === c.label);
                  const p = meta ? probe?.find((r) => probeIdMatches(meta, r.runtimeId)) : undefined;
                  const Icon = c.icon;
                  return (
                    <button
                      key={c.id}
                      type="button"
                      role="radio"
                      aria-checked={active}
                      onClick={() => {
                        setChoice(c.id);
                        setModel("");
                      }}
                      className={`flex items-start gap-3 rounded-xl border px-3 py-2.5 text-left transition-colors cursor-pointer ${
                        active
                          ? "border-[var(--accent)] bg-[var(--accent-soft)]"
                          : "border-[var(--border-subtle)] hover:bg-[var(--bg-hover)]"
                      }`}
                    >
                      <Icon className="mt-0.5 h-4 w-4 shrink-0 text-[var(--accent)]" />
                      <span className="min-w-0">
                        <span className="block text-[0.8125rem] font-medium text-[var(--text-primary)]">
                          {c.label}
                        </span>
                        <span className="block text-[0.71875rem] text-[var(--text-muted)]">
                          {c.description}
                          {meta && probe !== null && (p?.available ? " · detected" : " · not found")}
                        </span>
                      </span>
                    </button>
                  );
                })}
              </div>

              {choice === "Native" ? (
                <div className="grid gap-3 sm:grid-cols-2">
                  <FieldLabel label="Provider" htmlFor="wizard-provider">
                    <select
                      id="wizard-provider"
                      className={SELECT_CLASS}
                      value={nativeProvider}
                      onChange={(e) => setNativeProvider(e.target.value)}
                    >
                      {NATIVE_PROVIDERS.map((p) => (
                        <option key={p.id} value={p.id}>
                          {p.label}
                        </option>
                      ))}
                    </select>
                  </FieldLabel>
                  <FieldLabel label="Model" htmlFor="wizard-model">
                    <input
                      id="wizard-model"
                      className={INPUT_CLASS}
                      value={model}
                      placeholder={NATIVE_DEFAULT_MODELS[nativeProvider]}
                      onChange={(e) => setModel(e.target.value)}
                    />
                  </FieldLabel>
                  {nativeProvider === "vertex" ? (
                    <FieldLabel label="GCP Project ID" htmlFor="wizard-project">
                      <input
                        id="wizard-project"
                        className={INPUT_CLASS}
                        value={projectId}
                        onChange={(e) => setProjectId(e.target.value)}
                      />
                    </FieldLabel>
                  ) : (
                    <FieldLabel label="API Key" htmlFor="wizard-key">
                      <div className="relative">
                        <KeyRound className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--text-muted)]" />
                        <input
                          id="wizard-key"
                          type="password"
                          autoComplete="off"
                          className={`${INPUT_CLASS} pl-8`}
                          value={apiKey}
                          onChange={(e) => setApiKey(e.target.value)}
                        />
                      </div>
                    </FieldLabel>
                  )}
                </div>
              ) : (
                <div className="flex flex-col gap-3">
                  <FieldLabel label="Model (optional)" htmlFor="wizard-model">
                    <input
                      id="wizard-model"
                      className={INPUT_CLASS}
                      list="wizard-models"
                      value={model}
                      placeholder={probeInfo?.defaultModel ?? "Runtime default"}
                      onChange={(e) => setModel(e.target.value)}
                    />
                    <datalist id="wizard-models">
                      {(probeInfo?.discoveredModels ?? []).map((m) => (
                        <option key={m} value={m} />
                      ))}
                    </datalist>
                  </FieldLabel>
                  {probe !== null && !probeInfo?.available && (
                    <InlineBanner
                      tone="warning"
                      message={`${runtimeMeta?.label} wasn't detected on the server's PATH. You can set its binary path later in Settings → External Agents.`}
                    />
                  )}
                  {(choice === "ClaudeCode" || choice === "Agy") && (
                    <RuntimeAuthPanel
                      runtime={choice === "Agy" ? "agy" : "claudeCode"}
                      label={runtimeMeta?.label ?? choice}
                    />
                  )}
                </div>
              )}
            </div>
          )}

          {step === "ready" && (
            <div className="flex flex-col items-center gap-3 py-6 text-center">
              <span className="inline-flex h-10 w-10 items-center justify-center rounded-full bg-[var(--accent-soft)]">
                <Check className="h-5 w-5 text-[var(--accent)]" />
              </span>
              <h2 className="text-[1.125rem] font-semibold">You're all set</h2>
              <p className="text-[0.8125rem] text-[var(--text-secondary)]">
                Default runtime: <span className="font-medium text-[var(--text-primary)]">{describeTarget(target)}</span>
              </p>
              <p className="max-w-[26.25rem] text-[0.75rem] text-[var(--text-muted)]">
                Press ⌘K / Ctrl+K anywhere to jump between spaces, sessions, and issues.
              </p>
            </div>
          )}
        </div>

        <div className="flex items-center justify-between gap-2 border-t border-[var(--border-subtle)] px-5 py-3">
          <button type="button" className={BTN_SECONDARY} onClick={close} disabled={saving}>
            Skip setup
          </button>
          <div className="flex gap-2">
            {step !== "welcome" && (
              <button
                type="button"
                className={BTN_SECONDARY}
                disabled={saving}
                onClick={() => setStep(WIZARD_STEPS[Math.max(0, stepIndex - 1)])}
              >
                <ChevronLeft className="h-3.5 w-3.5" /> Back
              </button>
            )}
            {step !== "ready" ? (
              <button
                type="button"
                className={BTN_PRIMARY}
                onClick={() => setStep(WIZARD_STEPS[Math.min(WIZARD_STEPS.length - 1, stepIndex + 1)])}
              >
                {step === "welcome" ? "Get started" : "Continue"} <ChevronRight className="h-3.5 w-3.5" />
              </button>
            ) : (
              <button type="button" className={BTN_PRIMARY} disabled={saving} onClick={() => void finish()}>
                {saving ? "Saving…" : "Start using Horsie"}
              </button>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
