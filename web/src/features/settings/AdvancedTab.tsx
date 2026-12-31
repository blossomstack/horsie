import { useEffect, useState } from "react";
import { Lock } from "lucide-react";
import type { ProviderInfo } from "../../api";
import {
  listSecretPolicies,
  updateSettings,
  type FullSettings,
  type SecretPolicy,
} from "../../api/settings";
import { useAppStore } from "../../state";
import { useReportDirty } from "./dirtyState";
import { buildAdvancedUpdate, createAdvancedDraft, type AdvancedDraft } from "./settingsLogic";
import {
  FieldLabel,
  InlineBanner,
  INPUT_CLASS,
  SaveBar,
  SELECT_CLASS,
  SettingsCard,
  SettingsPageHeader,
  StatusBadge,
} from "./shared";

function ProviderModelFields({
  idPrefix,
  providers,
  providerId,
  modelId,
  onChange,
  emptyLabel,
}: {
  idPrefix: string;
  providers: ProviderInfo[];
  providerId: string;
  modelId: string;
  onChange: (providerId: string, modelId: string) => void;
  emptyLabel: string;
}) {
  const models = providers.find((p) => p.id === providerId)?.models ?? [];
  return (
    <div className="grid gap-3 sm:grid-cols-2">
      <FieldLabel label="Provider" htmlFor={`${idPrefix}-provider`}>
        <select
          id={`${idPrefix}-provider`}
          className={SELECT_CLASS}
          value={providerId}
          onChange={(e) => {
            const pid = e.target.value;
            const first = providers.find((p) => p.id === pid)?.models[0]?.id ?? "";
            onChange(pid, pid ? first : "");
          }}
        >
          <option value="">{emptyLabel}</option>
          {providers.map((p) => (
            <option key={p.id} value={p.id}>
              {p.name}
            </option>
          ))}
          {providerId && !providers.some((p) => p.id === providerId) && (
            <option value={providerId}>{providerId}</option>
          )}
        </select>
      </FieldLabel>
      <FieldLabel label="Model" htmlFor={`${idPrefix}-model`}>
        <input
          id={`${idPrefix}-model`}
          className={INPUT_CLASS}
          list={`${idPrefix}-models`}
          disabled={!providerId}
          value={modelId}
          onChange={(e) => onChange(providerId, e.target.value)}
        />
        <datalist id={`${idPrefix}-models`}>
          {models.map((m) => (
            <option key={m.id} value={m.id}>
              {m.name}
            </option>
          ))}
        </datalist>
      </FieldLabel>
    </div>
  );
}

export function AdvancedTab({
  settings,
  providers,
  onSettingsSaved,
}: {
  settings: FullSettings;
  providers: ProviderInfo[];
  onSettingsSaved: (next: FullSettings) => void;
}) {
  const { api } = useAppStore();
  const [draft, setDraft] = useState<AdvancedDraft>(() => createAdvancedDraft(settings));
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [secrets, setSecrets] = useState<SecretPolicy[] | null>(null);

  // Reset the draft when new settings arrive (e.g. after a save). Done during render, not in an
  // effect: an effect also ran after mount and could wipe an edit made right after the first
  // paint (#HorsieDev/212).
  const [draftSettings, setDraftSettings] = useState(settings);
  if (draftSettings !== settings) {
    setDraftSettings(settings);
    setDraft(createAdvancedDraft(settings));
  }

  useEffect(() => {
    listSecretPolicies(api)
      .then((r) => setSecrets(r.policies))
      .catch(() => setSecrets([]));
  }, [api]);

  const baseline = createAdvancedDraft(settings);
  const dirty = JSON.stringify(draft) !== JSON.stringify(baseline);
  useReportDirty(dirty);

  const onSave = async () => {
    setError(null);
    setNotice(null);
    let req;
    try {
      req = buildAdvancedUpdate(settings, draft);
    } catch (e) {
      setError(e instanceof Error ? e.message : "Invalid input");
      return;
    }
    if (!req) return;
    setSaving(true);
    try {
      const next = await updateSettings(api, req);
      onSettingsSaved(next);
      setNotice("Advanced settings saved");
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to save");
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="flex flex-col gap-5">
      <SettingsPageHeader
        title="Advanced"
        description="Classifier and utility models, retention, concurrency limits, and fleet-wide instructions."
      />
      {error && <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />}
      {notice && <InlineBanner tone="success" message={notice} onDismiss={() => setNotice(null)} />}

      <SettingsCard
        title="Approval Classifier"
        description="Model used by Auto permission mode to decide whether a tool call is safe."
      >
        <div className="flex flex-col gap-3">
          <ProviderModelFields
            idPrefix="classifier"
            providers={providers}
            providerId={draft.classifierProviderId}
            modelId={draft.classifierModelId}
            emptyLabel="Use session model"
            onChange={(p, m) => setDraft({ ...draft, classifierProviderId: p, classifierModelId: m })}
          />
          <FieldLabel label="Timeout (seconds)" htmlFor="classifier-timeout">
            <input
              id="classifier-timeout"
              inputMode="numeric"
              className={`${INPUT_CLASS} max-w-[10rem]`}
              value={draft.classifierTimeoutSecs}
              onChange={(e) => setDraft({ ...draft, classifierTimeoutSecs: e.target.value })}
            />
          </FieldLabel>
        </div>
      </SettingsCard>

      <SettingsCard
        title="Utility Model"
        description="Cheap model for session titles, issue titles, and other background utilities."
      >
        <ProviderModelFields
          idPrefix="title-model"
          providers={providers}
          providerId={draft.titleProviderId}
          modelId={draft.titleModelId}
          emptyLabel="Automatic"
          onChange={(p, m) => setDraft({ ...draft, titleProviderId: p, titleModelId: m })}
        />
      </SettingsCard>

      <SettingsCard title="Limits & Retention">
        <div className="grid gap-3 sm:grid-cols-2">
          <FieldLabel
            label="Archive Retention (days)"
            hint="Archived sessions older than this are deleted"
            htmlFor="archive-retention"
          >
            <input
              id="archive-retention"
              inputMode="numeric"
              className={INPUT_CLASS}
              value={draft.archiveRetentionDays}
              onChange={(e) => setDraft({ ...draft, archiveRetentionDays: e.target.value })}
            />
          </FieldLabel>
          <FieldLabel label="Max Subagents per Session" htmlFor="max-subagents">
            <input
              id="max-subagents"
              inputMode="numeric"
              className={INPUT_CLASS}
              value={draft.maxSubagentsPerSession}
              onChange={(e) => setDraft({ ...draft, maxSubagentsPerSession: e.target.value })}
            />
          </FieldLabel>
        </div>
      </SettingsCard>

      <SettingsCard
        title="Fleet Maintainer Instructions"
        description="Markdown appended to every space maintainer's instructions."
      >
        <textarea
          aria-label="Fleet maintainer instructions"
          className={`${INPUT_CLASS} min-h-[10rem] font-mono text-[0.78125rem]`}
          value={draft.fleetMaintainerInstructionsMd}
          onChange={(e) => setDraft({ ...draft, fleetMaintainerInstructionsMd: e.target.value })}
        />
      </SettingsCard>

      <SaveBar
        dirty={dirty}
        saving={saving}
        onSave={() => void onSave()}
        onRevert={() => setDraft(baseline)}
      />

      <SettingsCard
        title="Secrets"
        description="Credential policies agents may use. Values never leave the secret store; manage them from the desktop app or the horsie_secrets tool."
        badge={<Lock className="h-3.5 w-3.5 text-[var(--text-muted)]" />}
      >
        {secrets === null ? (
          <div className="text-[0.78125rem] text-[var(--text-muted)]">Loading…</div>
        ) : secrets.length === 0 ? (
          <div className="text-[0.78125rem] text-[var(--text-muted)]">No secrets configured.</div>
        ) : (
          <table className="w-full text-left text-[0.78125rem]">
            <thead className="text-[0.71875rem] text-[var(--text-muted)]">
              <tr>
                <th className="py-1 pr-3 font-medium">Alias</th>
                <th className="py-1 pr-3 font-medium">Backend</th>
                <th className="py-1 pr-3 font-medium">Spaces</th>
                <th className="py-1 font-medium">Hosts</th>
              </tr>
            </thead>
            <tbody>
              {secrets.map((s) => (
                <tr key={s.alias} className="border-t border-[var(--border-subtle)]">
                  <td className="py-1.5 pr-3">
                    <div className="font-mono text-[var(--text-primary)]">{s.alias}</div>
                    {s.description && (
                      <div className="text-[0.71875rem] text-[var(--text-muted)]">{s.description}</div>
                    )}
                  </td>
                  <td className="py-1.5 pr-3">
                    <StatusBadge tone="neutral">{s.backend}</StatusBadge>
                  </td>
                  <td className="py-1.5 pr-3 text-[var(--text-secondary)]">
                    {s.allowedSpaces.length === 0 ? "All" : s.allowedSpaces.join(", ")}
                  </td>
                  <td className="py-1.5 text-[var(--text-secondary)]">
                    {s.allowedHosts.length === 0 ? "Any" : s.allowedHosts.join(", ")}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </SettingsCard>
    </div>
  );
}
