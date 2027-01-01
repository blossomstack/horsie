import type { AgentTarget, ThinkingLevel } from "../../api";
import type {
  ExternalAgentConfig,
  ExternalAgentsConfig,
  FullSettings,
  ProviderConfig,
  RuntimeProbeInfo,
  StatsSummary,
  UpdateSettingsRequest,
} from "../../api/settings";
import type { SettingsTabId } from "../../state";

// ---- Settings navigation ----

export interface SettingsTabMeta {
  id: SettingsTabId;
  label: string;
  description: string;
}

export type SettingsNavGroupId = "general" | "workspace" | "insights" | "advanced";

export interface SettingsNavGroupMeta {
  id: SettingsNavGroupId;
  label: string;
  tabs: SettingsTabId[];
}

export const SETTINGS_TAB_META: SettingsTabMeta[] = [
  { id: "general", label: "General", description: "Theme, defaults, and Horsie autonomy" },
  { id: "spaces", label: "Spaces", description: "Workspaces, tags, defaults, permissions" },
  { id: "bots", label: "Bots", description: "Maintainers, instructions, memory, schedules" },
  { id: "providers", label: "Native Providers", description: "API keys and models" },
  {
    id: "external-agents",
    label: "External Agents",
    description: "Claude Code, Pi Agent, Antigravity",
  },
  { id: "advanced", label: "Advanced", description: "Classifier, utility model, limits" },
  { id: "stats", label: "Stats", description: "Usage, cost, and token breakdowns" },
];

export const SETTINGS_NAV_GROUPS: SettingsNavGroupMeta[] = [
  { id: "general", label: "GENERAL", tabs: ["general"] },
  { id: "workspace", label: "WORKSPACE", tabs: ["spaces", "bots"] },
  { id: "insights", label: "INSIGHTS", tabs: ["stats"] },
  { id: "advanced", label: "ADVANCED", tabs: ["providers", "external-agents", "advanced"] },
];

/** Space-scoped settings (`/spaces/:id/settings`) open on the Spaces tab by default. */
export function resolveSettingsTab(tab: SettingsTabId | undefined, spaceId?: string): SettingsTabId {
  if (tab) return tab;
  return spaceId ? "spaces" : "general";
}

// ---- External agents ----

export type ExternalRuntimeKey = "claudeCode" | "pi" | "agy";

export interface ExternalRuntimeMeta {
  key: ExternalRuntimeKey;
  /** `runtime_id` reported by `/external-agents/probe`. */
  probeId: string;
  label: string;
  defaultBinary: string;
  hasAuth: boolean;
}

export const EXTERNAL_RUNTIMES: ExternalRuntimeMeta[] = [
  {
    key: "claudeCode",
    probeId: "claude_code",
    label: "Claude Code",
    defaultBinary: "claude",
    hasAuth: true,
  },
  { key: "pi", probeId: "pi", label: "Pi Agent", defaultBinary: "pi", hasAuth: false },
  { key: "agy", probeId: "agy", label: "Antigravity", defaultBinary: "agy", hasAuth: true },
];

export function emptyExternalAgent(binaryPath: string): ExternalAgentConfig {
  return { enabled: false, binaryPath, models: [], extraArgs: [] };
}

/** Normalizes the optional `agy` block so the editor always has all three runtimes. */
export function normalizeExternalAgents(config?: ExternalAgentsConfig): ExternalAgentsConfig {
  return {
    claudeCode: config?.claudeCode ?? emptyExternalAgent("claude"),
    pi: config?.pi ?? emptyExternalAgent("pi"),
    agy: config?.agy ?? emptyExternalAgent("agy"),
  };
}

/** Probe ids differ slightly across server versions (`claude_code` vs `claude-code`). */
export function probeIdMatches(meta: ExternalRuntimeMeta, runtimeId: string): boolean {
  const norm = (v: string) => v.toLowerCase().replace(/[-_\s]/g, "");
  return norm(runtimeId) === norm(meta.probeId) || norm(runtimeId) === norm(meta.key);
}

export type RuntimeProbeStatusKind =
  | "loading"
  | "unknown"
  | "detected"
  | "detectedWithWarning"
  | "notFound"
  | "timedOut"
  | "error";

export interface RuntimeProbeStatus {
  kind: RuntimeProbeStatusKind;
  label: string;
  badgeTone: "success" | "warning" | "danger" | "neutral";
  /** Tone for the `probe.error` banner; `null` when there is no message to show. */
  bannerTone: "warning" | "error" | null;
}

/**
 * Maps a runtime probe result to its badge/banner presentation. Covers every shape the
 * server returns: available (optionally with a non-fatal error, e.g. Pi model listing
 * failed), binary not found (no resolved path), version check failed (resolved path),
 * and probe timeout. `probe` is undefined before the first probe or when the probe request failed;
 * `probing` covers both the first load and re-probes.
 */
export function runtimeProbeStatus(
  probe: RuntimeProbeInfo | undefined,
  probing: boolean,
): RuntimeProbeStatus {
  if (probing) {
    return { kind: "loading", label: "Detecting…", badgeTone: "neutral", bannerTone: null };
  }
  if (!probe) {
    return { kind: "unknown", label: "Unknown", badgeTone: "neutral", bannerTone: null };
  }
  if (probe.available) {
    return probe.error
      ? { kind: "detectedWithWarning", label: "Detected", badgeTone: "success", bannerTone: "warning" }
      : { kind: "detected", label: "Detected", badgeTone: "success", bannerTone: null };
  }
  // Timeouts come from the core probe wrapper ("Runtime probe timed out after Ns.", no resolved
  // path) or from a slow `--version` on a resolved binary; both are transient, so warn.
  if (probe.error && /timed out/i.test(probe.error)) {
    return { kind: "timedOut", label: "Timed out", badgeTone: "warning", bannerTone: "warning" };
  }
  if (probe.resolvedBinaryPath) {
    return { kind: "error", label: "Error", badgeTone: "danger", bannerTone: "error" };
  }
  return { kind: "notFound", label: "Not found", badgeTone: "warning", bannerTone: probe.error ? "warning" : null };
}

/** Merges discovered models into the curated list without duplicates, preserving order. */
export function mergeModels(curated: string[], discovered: string[]): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const m of [...curated, ...discovered]) {
    const t = m.trim();
    if (t && !seen.has(t)) {
      seen.add(t);
      out.push(t);
    }
  }
  return out;
}

// ---- Advanced ----

export interface AdvancedDraft {
  classifierProviderId: string;
  classifierModelId: string;
  classifierTimeoutSecs: string;
  titleProviderId: string;
  titleModelId: string;
  archiveRetentionDays: string;
  maxSubagentsPerSession: string;
  fleetMaintainerInstructionsMd: string;
}

export function createAdvancedDraft(settings: FullSettings): AdvancedDraft {
  return {
    classifierProviderId: settings.classifier.providerId ?? "",
    classifierModelId: settings.classifier.modelId ?? "",
    classifierTimeoutSecs: String(settings.classifier.timeoutSecs),
    titleProviderId: settings.titleModel?.providerId ?? "",
    titleModelId: settings.titleModel?.modelId ?? "",
    archiveRetentionDays: String(settings.archiveRetentionDays),
    maxSubagentsPerSession: String(settings.maxSubagentsPerSession),
    fleetMaintainerInstructionsMd: settings.fleetMaintainerInstructionsMd ?? "",
  };
}

function parseNonNegativeInt(raw: string, field: string): number {
  const trimmed = raw.trim();
  if (!/^\d+$/.test(trimmed)) {
    throw new Error(`${field} must be a whole number ≥ 0`);
  }
  return Number(trimmed);
}

/**
 * Builds a minimal PATCH body from the Advanced draft; throws a user-facing error on invalid
 * numeric input. Returns `null` when nothing changed.
 */
export function buildAdvancedUpdate(
  settings: FullSettings,
  draft: AdvancedDraft,
): UpdateSettingsRequest | null {
  const base = createAdvancedDraft(settings);
  const req: UpdateSettingsRequest = {};
  const opt = (v: string) => (v.trim() ? v.trim() : undefined);

  if (
    draft.classifierProviderId !== base.classifierProviderId ||
    draft.classifierModelId !== base.classifierModelId ||
    draft.classifierTimeoutSecs !== base.classifierTimeoutSecs
  ) {
    const timeout = parseNonNegativeInt(draft.classifierTimeoutSecs, "Classifier timeout");
    if (timeout === 0) throw new Error("Classifier timeout must be at least 1 second");
    req.classifier = {
      providerId: opt(draft.classifierProviderId),
      modelId: opt(draft.classifierModelId),
      timeoutSecs: timeout,
    };
  }
  if (draft.titleProviderId !== base.titleProviderId || draft.titleModelId !== base.titleModelId) {
    req.titleModel = {
      providerId: opt(draft.titleProviderId),
      modelId: opt(draft.titleModelId),
    };
  }
  if (draft.archiveRetentionDays !== base.archiveRetentionDays) {
    const days = parseNonNegativeInt(draft.archiveRetentionDays, "Archive retention");
    if (days === 0) throw new Error("Archive retention must be at least 1 day");
    req.archiveRetentionDays = days;
  }
  if (draft.maxSubagentsPerSession !== base.maxSubagentsPerSession) {
    const n = parseNonNegativeInt(draft.maxSubagentsPerSession, "Max subagents");
    if (n === 0) throw new Error("Max subagents must be at least 1");
    req.maxSubagentsPerSession = n;
  }
  if (draft.fleetMaintainerInstructionsMd !== base.fleetMaintainerInstructionsMd) {
    req.fleetMaintainerInstructionsMd = draft.fleetMaintainerInstructionsMd;
  }
  return Object.keys(req).length > 0 ? req : null;
}

// ---- Stats formatting ----

export function formatTokens(n: number): string {
  if (!Number.isFinite(n)) return "0";
  const abs = Math.abs(n);
  if (abs >= 1_000_000_000) return `${(n / 1_000_000_000).toFixed(1)}B`;
  if (abs >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  if (abs >= 1_000) return `${(n / 1_000).toFixed(1)}K`;
  return String(Math.round(n));
}

export function formatUsd(n: number): string {
  if (!Number.isFinite(n) || n === 0) return "$0.00";
  if (Math.abs(n) < 0.01) return "<$0.01";
  return `$${n.toFixed(2)}`;
}

export function formatDurationSecs(secs?: number): string {
  if (secs === undefined || !Number.isFinite(secs)) return "—";
  if (secs < 60) return `${Math.round(secs)}s`;
  if (secs < 3600) return `${Math.round(secs / 60)}m`;
  if (secs < 86400) return `${(secs / 3600).toFixed(1)}h`;
  return `${(secs / 86400).toFixed(1)}d`;
}

export interface UsageBar {
  key: string;
  label: string;
  value: number;
  /** 0..1 share of the largest value, for bar widths. */
  ratio: number;
}

/** Turns breakdown rows into bars sorted descending by `value`, capped at `limit`. */
export function toUsageBars<T>(
  rows: T[],
  getKey: (row: T) => string,
  getLabel: (row: T) => string,
  getValue: (row: T) => number,
  limit = 8,
): UsageBar[] {
  const sorted = [...rows]
    .map((row) => ({ key: getKey(row), label: getLabel(row), value: getValue(row) }))
    .sort((a, b) => b.value - a.value)
    .slice(0, limit);
  const max = sorted.reduce((m, r) => Math.max(m, r.value), 0);
  return sorted.map((r) => ({ ...r, ratio: max > 0 ? r.value / max : 0 }));
}

export function totalTokens(stats: StatsSummary): number {
  return (
    stats.totalInputTokens +
    stats.totalOutputTokens +
    stats.totalCacheReadTokens +
    stats.totalCacheWriteTokens
  );
}

// ---- Setup wizard ----

export const DEMO_PROVIDER_ID = "demo";
export const ONBOARDING_STORAGE_KEY = "horsie.onboardingCompleted";

export function readOnboardingCompleted(): boolean {
  try {
    return window.localStorage.getItem(ONBOARDING_STORAGE_KEY) === "1";
  } catch {
    return false;
  }
}

export function writeOnboardingCompleted(): void {
  try {
    window.localStorage.setItem(ONBOARDING_STORAGE_KEY, "1");
  } catch {
    // Storage may be unavailable (private mode); the wizard simply may reappear.
  }
}

export function hasNonDemoDefaultTarget(target?: AgentTarget): boolean {
  if (!target) return false;
  if (target.type === "Native") return target.value.providerId !== DEMO_PROVIDER_ID;
  return true;
}

export function hasRealProvider(providers: ProviderConfig[]): boolean {
  return providers.some((p) => {
    if (p.id === DEMO_PROVIDER_ID) return false;
    if (p.kind === "Vertex") return p.active || Boolean(p.projectId?.trim());
    return p.active || p.apiKeySet;
  });
}

export type StartupOnboardingDecision = "open" | "mark-completed" | "nothing";

/**
 * Mirrors the desktop rule: only auto-open on a fresh, unconfigured install, and never on a
 * transient probe/auth error (`undefined` sign-in state).
 */
export function decideStartupOnboarding(input: {
  onboardingCompleted: boolean;
  hasRealProvider: boolean;
  hasNonDemoDefault: boolean;
  claudeCodeSignedIn?: boolean;
  agySignedIn?: boolean;
  piAvailable: boolean;
}): StartupOnboardingDecision {
  if (input.onboardingCompleted) return "nothing";
  if (input.hasRealProvider || input.hasNonDemoDefault) return "mark-completed";
  if (input.claudeCodeSignedIn || input.agySignedIn || input.piAvailable) return "mark-completed";
  if (input.claudeCodeSignedIn === undefined || input.agySignedIn === undefined) return "nothing";
  return "open";
}

export type WizardStep = "welcome" | "runtime" | "ready";
export const WIZARD_STEPS: WizardStep[] = ["welcome", "runtime", "ready"];

export type WizardRuntimeChoice = "ClaudeCode" | "Pi" | "Agy" | "Native";

export const NATIVE_DEFAULT_MODELS: Record<string, string> = {
  anthropic: "claude-sonnet-4-20250514",
  openai: "gpt-4o-mini",
  vertex: "gemini-2.5-pro",
};

export function wizardChoiceToTarget(
  choice: WizardRuntimeChoice,
  model: string,
  nativeProviderId = "anthropic",
): AgentTarget {
  const m = model.trim();
  switch (choice) {
    case "ClaudeCode":
      return { type: "ClaudeCode", value: m ? { model: m } : {} };
    case "Pi":
      return { type: "Pi", value: m ? { model: m } : {} };
    case "Agy":
      return { type: "Agy", value: m ? { model: m } : {} };
    case "Native":
      return {
        type: "Native",
        value: {
          providerId: nativeProviderId,
          modelId: m || NATIVE_DEFAULT_MODELS[nativeProviderId] || "",
        },
      };
  }
}

export function describeTarget(target?: AgentTarget, thinking?: ThinkingLevel): string {
  if (!target) return "Not set";
  const suffix = thinking && thinking !== "Off" ? ` · thinking ${thinking}` : "";
  switch (target.type) {
    case "Native":
      return `${target.value.providerId} / ${target.value.modelId}${suffix}`;
    case "ClaudeCode":
      return `Claude Code${target.value.model ? ` / ${target.value.model}` : ""}${suffix}`;
    case "Pi":
      return `Pi Agent${target.value.model ? ` / ${target.value.model}` : ""}${suffix}`;
    case "Agy":
      return `Antigravity${target.value.model ? ` / ${target.value.model}` : ""}${suffix}`;
  }
}
