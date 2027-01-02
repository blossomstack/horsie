import { useState } from "react";
import type { ProviderInfo } from "../../api";
import { updateSettings, type FullSettings } from "../../api/settings";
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

  // Reset the draft when new settings arrive (e.g. after a save). Done during render, not in an
  // effect: an effect also ran after mount and could wipe an edit made right after the first
  // paint (#HorsieDev/212).
  const [draftSettings, setDraftSettings] = useState(settings);
  if (draftSettings !== settings) {
    setDraftSettings(settings);
    setDraft(createAdvancedDraft(settings));
  }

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
        title="Classifier & Utility"
        description="Auto-mode safety classifier and background title generation models."
      />
      {error && <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />}
      {notice && <InlineBanner tone="success" message={notice} onDismiss={() => setNotice(null)} />}

      <SettingsCard
        title="Auto Mode Safety Classifier"
        description="Native Auto-mode safety model (unset disables Auto mode)."
      >
        <ProviderModelFields
          idPrefix="classifier"
          providers={providers}
          providerId={draft.classifierProviderId}
          modelId={draft.classifierModelId}
          emptyLabel="None (disables Auto mode)"
          onChange={(p, m) => setDraft({ ...draft, classifierProviderId: p, classifierModelId: m })}
        />
      </SettingsCard>

      <SettingsCard
        title="Title Generation Model"
        description="Falls back to Safety Classifier when unset."
      >
        <ProviderModelFields
          idPrefix="title-model"
          providers={providers}
          providerId={draft.titleProviderId}
          modelId={draft.titleModelId}
          emptyLabel="Fallback to Safety Classifier"
          onChange={(p, m) => setDraft({ ...draft, titleProviderId: p, titleModelId: m })}
        />
      </SettingsCard>

      <SaveBar
        dirty={dirty}
        saving={saving}
        onSave={() => void onSave()}
        onRevert={() => setDraft(baseline)}
      />
    </div>
  );
}
