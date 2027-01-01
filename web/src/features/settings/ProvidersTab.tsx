import { useCallback, useEffect, useRef, useState } from "react";
import { KeyRound, Loader2, Plus, RefreshCw, Search, ShieldCheck, Trash2, X } from "lucide-react";
import {
  addProviderModel,
  createCustomProvider,
  deleteCustomProvider,
  discoverProviderModels,
  listProviderConfigs,
  removeProviderModel,
  testProviderAuth,
  updateProviderConfig,
  type AnthropicAuthStyle,
  type AnthropicThinkingMode,
  type CustomProviderKind,
  type ProviderConfig,
  type ProviderKind,
  type UpdateProviderConfigRequest,
} from "../../api/settings";
import { ConfirmDialog } from "../../components";
import { useAppStore } from "../../state";
import { useReportDirty } from "./dirtyState";
import {
  BTN_DANGER,
  BTN_PRIMARY,
  BTN_SECONDARY,
  FieldLabel,
  InlineBanner,
  INPUT_CLASS,
  SaveBar,
  SettingsCard,
  SettingsPageHeader,
  StatusBadge,
  ToggleSwitch,
} from "./shared";

interface ProviderDraft {
  name: string;
  baseUrl: string;
  apiKey: string;
  projectId: string;
  location: string;
  includeThoughts: boolean;
  authStyle: AnthropicAuthStyle;
  thinkingMode: AnthropicThinkingMode;
  promptCaching: boolean;
}

const KIND_LABELS: Record<ProviderKind, string> = {
  Vertex: "Google Vertex AI",
  OpenAi: "OpenAI-compatible",
  Anthropic: "Anthropic",
  CustomOpenAi: "OpenAI-compatible",
  CustomAnthropic: "Anthropic-compatible",
};

const isCustomKind = (kind: ProviderKind) => kind === "CustomOpenAi" || kind === "CustomAnthropic";

export function createProviderDraft(p: ProviderConfig): ProviderDraft {
  return {
    name: p.name,
    baseUrl: p.baseUrl,
    apiKey: "",
    projectId: p.projectId ?? "",
    location: p.location ?? "",
    includeThoughts: p.includeThoughts ?? false,
    authStyle: p.authStyle ?? "ApiKey",
    thinkingMode: p.thinkingMode ?? "Off",
    promptCaching: p.promptCaching ?? false,
  };
}

/**
 * Applies a provider refresh (e.g. after adding/removing a model) without losing edits: fields
 * still equal to the previous server value take the new one; typed values, including an unsaved
 * API key, are kept.
 */
export function rebaseProviderDraft(
  draft: ProviderDraft,
  prev: ProviderConfig,
  next: ProviderConfig,
): ProviderDraft {
  const base = createProviderDraft(prev);
  const fresh = createProviderDraft(next);
  return {
    name: draft.name === base.name ? fresh.name : draft.name,
    baseUrl: draft.baseUrl === base.baseUrl ? fresh.baseUrl : draft.baseUrl,
    apiKey: draft.apiKey,
    projectId: draft.projectId === base.projectId ? fresh.projectId : draft.projectId,
    location: draft.location === base.location ? fresh.location : draft.location,
    includeThoughts:
      draft.includeThoughts === base.includeThoughts ? fresh.includeThoughts : draft.includeThoughts,
    authStyle: draft.authStyle === base.authStyle ? fresh.authStyle : draft.authStyle,
    thinkingMode: draft.thinkingMode === base.thinkingMode ? fresh.thinkingMode : draft.thinkingMode,
    promptCaching:
      draft.promptCaching === base.promptCaching ? fresh.promptCaching : draft.promptCaching,
  };
}

/** `scheme://host[:port]`, lowercased (what the server compares when a base URL changes). */
export function originOf(url: string): string {
  const u = url.trim().toLowerCase();
  const sep = u.indexOf("://");
  const scheme = sep >= 0 ? u.slice(0, sep) : "";
  const rest = sep >= 0 ? u.slice(sep + 3) : u;
  return `${scheme}://${rest.split(/[/?#]/)[0]}`;
}

/** True when a save moved the provider to another host and the server dropped its key. */
export function keyDroppedByHostChange(
  prev: ProviderConfig,
  next: ProviderConfig,
  req: UpdateProviderConfigRequest,
): boolean {
  return (
    prev.apiKeySet &&
    !next.apiKeySet &&
    req.apiKey === undefined &&
    req.baseUrl !== undefined &&
    originOf(prev.baseUrl) !== originOf(req.baseUrl)
  );
}

export const KEY_REQUIRED_FOR_NEW_HOST = "API key required for the new host";

/** Minimal PATCH body for a provider draft; the API key is only sent when typed. */
export function buildProviderUpdate(
  p: ProviderConfig,
  d: ProviderDraft,
): UpdateProviderConfigRequest | null {
  const req: UpdateProviderConfigRequest = {};
  if (isCustomKind(p.kind) && d.name.trim() && d.name.trim() !== p.name) req.name = d.name.trim();
  if (p.kind === "CustomAnthropic") {
    if (d.authStyle !== (p.authStyle ?? "ApiKey")) req.authStyle = d.authStyle;
    if (d.thinkingMode !== (p.thinkingMode ?? "Off")) req.thinkingMode = d.thinkingMode;
    if (d.promptCaching !== (p.promptCaching ?? false)) req.promptCaching = d.promptCaching;
  }
  if (d.baseUrl.trim() !== p.baseUrl) req.baseUrl = d.baseUrl.trim();
  if (d.apiKey.trim()) req.apiKey = d.apiKey.trim();
  if (p.kind === "Vertex") {
    if (d.projectId.trim() !== (p.projectId ?? "")) req.projectId = d.projectId.trim();
    if (d.location.trim() !== (p.location ?? "")) req.location = d.location.trim();
  }
  if (d.includeThoughts !== (p.includeThoughts ?? false)) req.includeThoughts = d.includeThoughts;
  return Object.keys(req).length > 0 ? req : null;
}

export function ProvidersTab({ onProvidersChanged }: { onProvidersChanged?: () => void }) {
  const { api } = useAppStore();
  const [providers, setProviders] = useState<ProviderConfig[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [creating, setCreating] = useState<CustomProviderKind | null>(null);

  const load = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const res = await listProviderConfigs(api);
      setProviders(res.providers);
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to load providers");
    } finally {
      setLoading(false);
    }
  }, [api]);

  useEffect(() => {
    void load();
  }, [load]);

  const replace = (next: ProviderConfig) => {
    setProviders((prev) => prev.map((p) => (p.id === next.id ? next : p)));
    onProvidersChanged?.();
  };

  const onCreate = async (kind: CustomProviderKind) => {
    setCreating(kind);
    setError(null);
    try {
      const created = await createCustomProvider(api, undefined, kind);
      setProviders((prev) => [...prev, created]);
      onProvidersChanged?.();
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to add provider");
    } finally {
      setCreating(null);
    }
  };

  return (
    <div className="flex flex-col gap-5">
      <SettingsPageHeader
        title="Native Providers"
        description="API keys, endpoints, and curated models for Horsie's built-in runtime. Keys are write-only."
        actions={
          <>
            <button type="button" className={BTN_SECONDARY} onClick={() => void load()} disabled={loading}>
              <RefreshCw className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
              Refresh
            </button>
            <button
              type="button"
              className={BTN_PRIMARY}
              onClick={() => void onCreate("OpenAi")}
              disabled={creating !== null}
              title="Add an OpenAI-compatible endpoint (Ollama, OpenRouter, vLLM…)"
            >
              <Plus className="h-3.5 w-3.5" />
              OpenAI-compatible
            </button>
            <button
              type="button"
              className={BTN_PRIMARY}
              onClick={() => void onCreate("Anthropic")}
              disabled={creating !== null}
              title="Add an Anthropic Messages API endpoint (Kimi, GLM, DeepSeek, LiteLLM…)"
            >
              <Plus className="h-3.5 w-3.5" />
              Anthropic-compatible
            </button>
          </>
        }
      />
      {error && <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />}
      {loading && providers.length === 0 && (
        <div className="flex items-center gap-2 text-[0.78125rem] text-[var(--text-muted)]">
          <Loader2 className="h-3.5 w-3.5 animate-spin" /> Loading providers…
        </div>
      )}
      {providers.map((p) => (
        <ProviderCard
          key={p.id}
          provider={p}
          onUpdated={replace}
          onDeleted={() => {
            setProviders((prev) => prev.filter((x) => x.id !== p.id));
            onProvidersChanged?.();
          }}
        />
      ))}
    </div>
  );
}

function ProviderCard({
  provider,
  onUpdated,
  onDeleted,
}: {
  provider: ProviderConfig;
  onUpdated: (next: ProviderConfig) => void;
  onDeleted: () => void;
}) {
  const { api } = useAppStore();
  const [draft, setDraft] = useState<ProviderDraft>(() => createProviderDraft(provider));
  const [saving, setSaving] = useState(false);
  const [busy, setBusy] = useState<"discover" | "test" | "delete" | "model" | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [newModel, setNewModel] = useState("");
  const [discovered, setDiscovered] = useState<string[]>([]);
  const [pendingAction, setPendingAction] = useState<
    { kind: "delete-provider" } | { kind: "remove-model"; modelId: string } | null
  >(null);
  // Set when a save moved the base URL to another host and the server dropped the saved key.
  const [keyDropped, setKeyDropped] = useState(false);
  const needsKey = keyDropped && !provider.apiKeySet;

  const prevProviderRef = useRef(provider);
  useEffect(() => {
    const prev = prevProviderRef.current;
    prevProviderRef.current = provider;
    if (prev !== provider) setDraft((d) => rebaseProviderDraft(d, prev, provider));
  }, [provider]);

  const update = buildProviderUpdate(provider, draft);
  useReportDirty(update !== null);
  const idp = `provider-${provider.id}`;

  const run = async <T,>(kind: typeof busy, fn: () => Promise<T>): Promise<T | undefined> => {
    setBusy(kind);
    setError(null);
    setNotice(null);
    try {
      return await fn();
    } catch (e) {
      setError(e instanceof Error ? e.message : "Request failed");
      return undefined;
    } finally {
      setBusy(null);
    }
  };

  const onSave = async () => {
    if (!update) return;
    setSaving(true);
    setError(null);
    setNotice(null);
    try {
      const next = await updateProviderConfig(api, provider.id, update);
      prevProviderRef.current = next; // saved: start fresh from the server's values
      setDraft(createProviderDraft(next));
      onUpdated(next);
      if (keyDroppedByHostChange(provider, next, update)) {
        setKeyDropped(true);
        setNotice(null);
        setError(`${KEY_REQUIRED_FOR_NEW_HOST}: the saved key was removed because the base URL moved to another host.`);
      } else {
        if (next.apiKeySet) setKeyDropped(false);
        setNotice("Saved");
      }
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to save provider");
    } finally {
      setSaving(false);
    }
  };

  const addModel = async (modelId: string) => {
    const id = modelId.trim();
    if (!id || provider.models.includes(id)) return;
    const next = await run("model", () => addProviderModel(api, provider.id, id));
    if (next) {
      onUpdated(next);
      setNewModel("");
      setDiscovered((d) => d.filter((m) => m !== id));
    }
  };

  return (
    <SettingsCard
      title={provider.name}
      description={`${KIND_LABELS[provider.kind] ?? provider.kind}${provider.baseUrl ? ` · ${provider.baseUrl}` : ""}`}
      badge={
        <>
          {provider.active ? (
            <StatusBadge tone="success">Active</StatusBadge>
          ) : (
            <StatusBadge tone="neutral">Inactive</StatusBadge>
          )}
          {provider.apiKeySet && (
            <StatusBadge tone="accent">
              <KeyRound className="h-3 w-3" /> Key set
            </StatusBadge>
          )}
          {provider.adcStatus && <StatusBadge tone="neutral">{provider.adcStatus}</StatusBadge>}
        </>
      }
      actions={
        <>
          <button
            type="button"
            className={BTN_SECONDARY}
            // Test checks the saved config, so unsaved edits would test the wrong endpoint.
            disabled={busy !== null || update !== null}
            title={update !== null ? "Save changes before testing" : undefined}
            onClick={() =>
              void run("test", async () => {
                const res = await testProviderAuth(api, provider.id);
                const detail = res.message || "Authentication failed";
                if (res.ok) setNotice(res.message || "Authentication OK");
                else if (keyDropped && /\b(401|403)\b/.test(detail))
                  setError(`Re-enter the API key for the new host. (${detail})`);
                else if (needsKey) setError(`${KEY_REQUIRED_FOR_NEW_HOST}. ${detail}`);
                else setError(detail);
              })
            }
          >
            {busy === "test" ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <ShieldCheck className="h-3.5 w-3.5" />}
            Test
          </button>
          {isCustomKind(provider.kind) && (
            <button
              type="button"
              className={BTN_DANGER}
              disabled={busy !== null}
              onClick={() => setPendingAction({ kind: "delete-provider" })}
            >
              <Trash2 className="h-3.5 w-3.5" />
              Delete
            </button>
          )}
        </>
      }
    >
      <div className="flex flex-col gap-3">
        {error && <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />}
        {notice && <InlineBanner tone="success" message={notice} onDismiss={() => setNotice(null)} />}

        <div className="grid gap-3 sm:grid-cols-2">
          {isCustomKind(provider.kind) && (
            <FieldLabel label="Name" htmlFor={`${idp}-name`}>
              <input
                id={`${idp}-name`}
                className={INPUT_CLASS}
                value={draft.name}
                onChange={(e) => setDraft({ ...draft, name: e.target.value })}
              />
            </FieldLabel>
          )}
          {provider.kind !== "Vertex" && (
            <FieldLabel label="Base URL" htmlFor={`${idp}-url`}>
              <input
                id={`${idp}-url`}
                className={INPUT_CLASS}
                value={draft.baseUrl}
                placeholder={
                  provider.kind === "CustomAnthropic"
                    ? "https://api.example.com/anthropic (without /v1)"
                    : "https://api.example.com/v1"
                }
                onChange={(e) => setDraft({ ...draft, baseUrl: e.target.value })}
              />
            </FieldLabel>
          )}
          {provider.kind !== "Vertex" && (
            <FieldLabel
              label="API Key"
              hint={
                needsKey
                  ? KEY_REQUIRED_FOR_NEW_HOST
                  : provider.apiKeySet
                    ? "Leave blank to keep the current key"
                    : undefined
              }
              htmlFor={`${idp}-key`}
            >
              <input
                id={`${idp}-key`}
                type="password"
                autoComplete="off"
                className={INPUT_CLASS}
                value={draft.apiKey}
                placeholder={provider.apiKeySet ? "••••••••" : "Paste API key"}
                onChange={(e) => setDraft({ ...draft, apiKey: e.target.value })}
              />
            </FieldLabel>
          )}
          {provider.kind === "Vertex" && (
            <>
              <FieldLabel label="GCP Project ID" htmlFor={`${idp}-project`}>
                <input
                  id={`${idp}-project`}
                  className={INPUT_CLASS}
                  value={draft.projectId}
                  onChange={(e) => setDraft({ ...draft, projectId: e.target.value })}
                />
              </FieldLabel>
              <FieldLabel label="Location" htmlFor={`${idp}-location`}>
                <input
                  id={`${idp}-location`}
                  className={INPUT_CLASS}
                  value={draft.location}
                  placeholder="us-central1"
                  onChange={(e) => setDraft({ ...draft, location: e.target.value })}
                />
              </FieldLabel>
            </>
          )}
        </div>

        {provider.kind === "CustomAnthropic" && (
          <div className="grid gap-3 sm:grid-cols-2">
            <FieldLabel label="Auth header" hint="How the API key is sent" htmlFor={`${idp}-auth`}>
              <select
                id={`${idp}-auth`}
                className={INPUT_CLASS}
                value={draft.authStyle}
                onChange={(e) => setDraft({ ...draft, authStyle: e.target.value as AnthropicAuthStyle })}
              >
                <option value="ApiKey">x-api-key (Anthropic default)</option>
                <option value="Bearer">Authorization: Bearer</option>
              </select>
            </FieldLabel>
            <FieldLabel
              label="Extended thinking"
              hint="Only turn on what the service supports"
              htmlFor={`${idp}-thinking`}
            >
              <select
                id={`${idp}-thinking`}
                className={INPUT_CLASS}
                value={draft.thinkingMode}
                onChange={(e) =>
                  setDraft({ ...draft, thinkingMode: e.target.value as AnthropicThinkingMode })
                }
              >
                <option value="Off">Off</option>
                <option value="Budget">Budget (thinking.budget_tokens)</option>
                <option value="Adaptive">Adaptive (current Claude models)</option>
              </select>
            </FieldLabel>
            <label className="flex items-center gap-2.5 text-[0.78125rem] text-[var(--text-secondary)]">
              <ToggleSwitch
                ariaLabel={`Prompt caching for ${provider.name}`}
                checked={draft.promptCaching}
                onChange={(v) => setDraft({ ...draft, promptCaching: v })}
              />
              Prompt caching (send cache_control breakpoints)
            </label>
          </div>
        )}

        {(provider.kind === "Vertex" || provider.includeThoughts !== undefined) && (
          <label className="flex items-center gap-2.5 text-[0.78125rem] text-[var(--text-secondary)]">
            <ToggleSwitch
              ariaLabel={`Include thoughts for ${provider.name}`}
              checked={draft.includeThoughts}
              onChange={(v) => setDraft({ ...draft, includeThoughts: v })}
            />
            Include model thoughts in transcripts
          </label>
        )}

        <SaveBar
          dirty={update !== null}
          saving={saving}
          onSave={() => void onSave()}
          onRevert={() => setDraft(createProviderDraft(provider))}
        />

        <div className="border-t border-[var(--border-subtle)] pt-3">
          <div className="mb-2 flex items-center justify-between gap-2">
            <h4 className="text-[0.78125rem] font-semibold text-[var(--text-primary)]">
              Models ({provider.models.length})
            </h4>
            <button
              type="button"
              className={BTN_SECONDARY}
              disabled={busy !== null}
              onClick={() =>
                void run("discover", async () => {
                  const res = await discoverProviderModels(api, provider.id, {
                    baseUrl: draft.baseUrl.trim() || undefined,
                    apiKey: draft.apiKey.trim() || undefined,
                    authStyle: provider.kind === "CustomAnthropic" ? draft.authStyle : undefined,
                  });
                  const fresh = res.models.filter((m) => !provider.models.includes(m));
                  setDiscovered(fresh);
                  setNotice(
                    fresh.length > 0
                      ? `Discovered ${fresh.length} new model${fresh.length === 1 ? "" : "s"}`
                      : "No new models found",
                  );
                })
              }
            >
              {busy === "discover" ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Search className="h-3.5 w-3.5" />}
              Discover
            </button>
          </div>
          <div className="flex flex-wrap gap-1.5">
            {provider.models.map((m) => (
              <span
                key={m}
                className="inline-flex items-center gap-1 rounded-md bg-[var(--bg-kbd)] px-2 py-0.5 text-[0.75rem] text-[var(--text-primary)]"
              >
                {m}
                <button
                  type="button"
                  aria-label={`Remove model ${m}`}
                  disabled={busy !== null}
                  onClick={() => setPendingAction({ kind: "remove-model", modelId: m })}
                  className="text-[var(--text-muted)] hover:text-[var(--status-danger-text)] cursor-pointer"
                >
                  <X className="h-3 w-3" />
                </button>
              </span>
            ))}
            {provider.models.length === 0 && (
              <span className="text-[0.75rem] text-[var(--text-muted)]">No models curated yet.</span>
            )}
          </div>
          {discovered.length > 0 && (
            <div className="mt-2 flex flex-wrap gap-1.5">
              {discovered.map((m) => (
                <button
                  key={m}
                  type="button"
                  disabled={busy !== null}
                  onClick={() => void addModel(m)}
                  className="inline-flex items-center gap-1 rounded-md border border-dashed border-[var(--border-strong)] px-2 py-0.5 text-[0.75rem] text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] cursor-pointer"
                >
                  <Plus className="h-3 w-3" /> {m}
                </button>
              ))}
            </div>
          )}
          <form
            className="mt-2 flex gap-2"
            onSubmit={(e) => {
              e.preventDefault();
              void addModel(newModel);
            }}
          >
            <input
              aria-label={`Add model to ${provider.name}`}
              className={INPUT_CLASS}
              value={newModel}
              placeholder="model-id"
              onChange={(e) => setNewModel(e.target.value)}
            />
            <button type="submit" className={BTN_SECONDARY} disabled={!newModel.trim() || busy !== null}>
              <Plus className="h-3.5 w-3.5" /> Add
            </button>
          </form>
        </div>
      </div>
      <ConfirmDialog
        open={pendingAction !== null}
        title={pendingAction?.kind === "remove-model" ? "Remove model?" : "Delete provider?"}
        description={
          pendingAction?.kind === "remove-model" ? (
            <>
              Remove{" "}
              <strong className="text-[var(--text-primary)]">{pendingAction.modelId}</strong> from{" "}
              <strong className="text-[var(--text-primary)]">{provider.name}</strong>? You can add
              it back later.
            </>
          ) : (
            <>
              This will permanently delete provider{" "}
              <strong className="text-[var(--text-primary)]">{provider.name}</strong> and its
              configuration. This cannot be undone.
            </>
          )
        }
        confirmLabel={pendingAction?.kind === "remove-model" ? "Remove" : "Delete"}
        confirmingLabel={pendingAction?.kind === "remove-model" ? "Removing…" : "Deleting…"}
        onConfirm={async () => {
          if (!pendingAction) return;
          if (pendingAction.kind === "delete-provider") {
            setBusy("delete");
            try {
              await deleteCustomProvider(api, provider.id);
              setPendingAction(null);
              onDeleted();
            } finally {
              setBusy(null);
            }
          } else {
            const { modelId } = pendingAction;
            setBusy("model");
            try {
              const next = await removeProviderModel(api, provider.id, modelId);
              onUpdated(next);
              setPendingAction(null);
            } finally {
              setBusy(null);
            }
          }
        }}
        onCancel={() => setPendingAction(null)}
      />
    </SettingsCard>
  );
}
