import { useEffect, useMemo, useRef, useState } from "react";
import {
  Bell,
  Clock,
  Eye,
  FilePlus,
  FileText,
  Folder,
  FolderOpen,
  Loader2,
  Minimize2,
  Pause,
  Play,
  Plug,
  Plus,
  RefreshCw,
  Trash2,
  Upload,
} from "lucide-react";
import ReactMarkdown from "react-markdown";
import { confirmDiscard, useReportDirty } from "./dirtyState";
import remarkGfm from "remark-gfm";
import type { AgentTarget, Bot, BotWorkingHours, ProviderInfo, ThinkingLevel } from "../../api";
import { compactSession } from "../../api/chat";
import { ConfirmDialog } from "../../components";
import {
  createBotSchedule,
  deleteBotAvatar,
  deleteBotMemoryFile,
  deleteBotSchedule,
  getBotAgentMd,
  getBotInboxSettings,
  getBotMemory,
  getBotMemoryFile,
  installBotPlugin,
  listBotMcp,
  listBotPlugins,
  listBotSchedules,
  pauseBot,
  pauseBotSchedule,
  putBotMemoryFile,
  reloadBotMcp,
  resumeBot,
  resumeBotSchedule,
  setBotPluginEnabled,
  updateBot,
  updateBotAgentMd,
  updateBotInboxSettings,
  uploadBotAvatar,
  type BotInboxSettings,
  type CreateScheduleRequest,
  type InboxSeverity,
  type McpServerSnapshot,
  type PluginInfo,
  type ScheduledTask,
} from "../../api/bots";
import type { FullSettings } from "../../api/settings";
import { BotAvatar } from "../../components/BotAvatar";
import { useAppStore } from "../../state";
import { pxToRem } from "../../utils/rem";
import { SecretIssueNotice } from "./SecretIssueNotice";
import {
  BTN_DANGER,
  BTN_PRIMARY,
  BTN_SECONDARY,
  FieldLabel,
  InlineBanner,
  INPUT_CLASS,
  SaveBar,
  SELECT_CLASS,
  SettingsCard,
  StatusBadge,
  TagListEditor,
  TargetSelector,
  THINKING_LEVELS,
  ToggleSwitch,
} from "./shared";

// ============================================================================
// 1. General Sub-Tab (strictly scoped to `bot.id`)
// ============================================================================

const WORKING_DAYS: ReadonlyArray<{ num: number; label: string }> = [
  { num: 1, label: "Mon" },
  { num: 2, label: "Tue" },
  { num: 3, label: "Wed" },
  { num: 4, label: "Thu" },
  { num: 5, label: "Fri" },
  { num: 6, label: "Sat" },
  { num: 7, label: "Sun" },
];

const TIME_24H_RE = /^([01]\d|2[0-3]):([0-5]\d)$/;

function normalizeWorkingHours(wh?: BotWorkingHours): BotWorkingHours {
  const days = Array.from(
    new Set((wh?.days ?? []).filter((d) => Number.isInteger(d) && d >= 1 && d <= 7)),
  ).sort((a, b) => a - b);
  return {
    enabled: Boolean(wh?.enabled),
    startAt: wh?.startAt !== undefined ? wh.startAt.trim() : "09:00",
    endAt: wh?.endAt !== undefined ? wh.endAt.trim() : "18:00",
    days,
  };
}

function sameWorkingHours(a: BotWorkingHours, b?: BotWorkingHours): boolean {
  const na = normalizeWorkingHours(a);
  const nb = normalizeWorkingHours(b);
  return (
    na.enabled === nb.enabled &&
    na.startAt === nb.startAt &&
    na.endAt === nb.endAt &&
    na.days.length === nb.days.length &&
    na.days.every((d, i) => d === nb.days[i])
  );
}

function validateWorkingHours(wh: BotWorkingHours): string | null {
  if (!wh.enabled) return null;
  const start = wh.startAt.trim();
  const end = wh.endAt.trim();
  if (!TIME_24H_RE.test(start) || !TIME_24H_RE.test(end)) {
    return "Enter valid 24h HH:MM times for working hours.";
  }
  if (start === end) {
    return "Working hours start and end times must be different.";
  }
  if (wh.days.length === 0) {
    return "Select at least one day for working hours.";
  }
  return null;
}

function formatWorkingDaysSummary(days: number[]): string {
  const sorted = [...days].sort((a, b) => a - b);
  if (sorted.length === 7) return "Every day";
  if (sorted.length === 5 && sorted.every((d, i) => d === i + 1)) return "Mon–Fri";
  if (sorted.length === 2 && sorted[0] === 6 && sorted[1] === 7) return "Sat–Sun";
  return sorted
    .map((d) => WORKING_DAYS.find((opt) => opt.num === d)?.label ?? String(d))
    .join(", ");
}

export interface BotGeneralDraft {
  botId: string;
  name: string;
  icon: string;
  target?: AgentTarget;
  thinkingLevel: ThinkingLevel;
  workingHours: BotWorkingHours;
}

export function createBotGeneralDraft(bot: Bot): BotGeneralDraft {
  return {
    botId: bot.id,
    name: bot.name,
    icon: bot.icon,
    target: bot.target,
    thinkingLevel: bot.thinkingLevel,
    workingHours: normalizeWorkingHours(bot.workingHours),
  };
}

function sameTarget(a?: AgentTarget, b?: AgentTarget): boolean {
  return JSON.stringify(a ?? null) === JSON.stringify(b ?? null);
}

export function isBotGeneralDraftDirty(draft: BotGeneralDraft, bot: Bot): boolean {
  if (draft.botId !== bot.id) return false;
  return (
    draft.name.trim() !== bot.name ||
    draft.icon !== bot.icon ||
    !sameTarget(draft.target, bot.target) ||
    draft.thinkingLevel !== bot.thinkingLevel ||
    !sameWorkingHours(draft.workingHours, bot.workingHours)
  );
}

/**
 * Applies a server-side bot update (avatar, pause/resume, refresh) to a draft without losing
 * edits: fields the user hasn't touched (still equal to `prev`) take the new value, edited
 * fields are kept.
 */
export function rebaseBotGeneralDraft(draft: BotGeneralDraft, prev: Bot, next: Bot): BotGeneralDraft {
  if (draft.botId !== next.id) return createBotGeneralDraft(next);
  return {
    botId: next.id,
    name: draft.name === prev.name ? next.name : draft.name,
    icon: draft.icon === prev.icon ? next.icon : draft.icon,
    target: sameTarget(draft.target, prev.target) ? next.target : draft.target,
    thinkingLevel: draft.thinkingLevel === prev.thinkingLevel ? next.thinkingLevel : draft.thinkingLevel,
    workingHours: sameWorkingHours(draft.workingHours, prev.workingHours)
      ? normalizeWorkingHours(next.workingHours)
      : draft.workingHours,
  };
}

export function BotGeneralSubTab({
  bot,
  draft,
  onDraftChange,
  onBotUpdated,
  providers,
  settings,
}: {
  bot: Bot;
  draft: BotGeneralDraft;
  onDraftChange: (next: BotGeneralDraft) => void;
  onBotUpdated: (next: Bot) => void;
  providers: ProviderInfo[];
  settings: FullSettings;
}) {
  const { api } = useAppStore();
  const fileInputRef = useRef<HTMLInputElement>(null);

  const [saving, setSaving] = useState(false);
  const [avatarBusy, setAvatarBusy] = useState(false);
  const [confirmAvatarDelete, setConfirmAvatarDelete] = useState(false);
  const [actionBusy, setActionBusy] = useState<"pause" | "compact" | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [statusMsg, setStatusMsg] = useState<string | null>(null);

  // Guard: never render mismatched draft for a different botId
  const scopedDraft = draft.botId === bot.id ? draft : createBotGeneralDraft(bot);

  // Dirty state is reported by BotsTab, which owns the draft across sub-tab switches.
  const dirty = isBotGeneralDraftDirty(scopedDraft, bot);

  const handleSave = async () => {
    if (saving) return;
    if (scopedDraft.botId !== bot.id) return;
    if (!scopedDraft.name.trim()) {
      setError("Bot name cannot be empty.");
      return;
    }
    const normalizedWh = normalizeWorkingHours(scopedDraft.workingHours);
    const whError = validateWorkingHours(normalizedWh);
    if (whError) {
      setError(whError);
      return;
    }
    const workingHoursPayload: BotWorkingHours = normalizedWh.enabled
      ? normalizedWh
      : {
          ...normalizedWh,
          startAt: normalizedWh.startAt || "09:00",
          endAt: normalizedWh.endAt || "18:00",
        };
    const targetBotId = bot.id;
    setSaving(true);
    setError(null);
    setStatusMsg(null);
    try {
      const updated = await updateBot(api, targetBotId, {
        name: scopedDraft.name.trim(),
        icon: scopedDraft.icon.trim() || "🤖",
        thinkingLevel: scopedDraft.thinkingLevel,
        workingHours: workingHoursPayload,
        ...(scopedDraft.target ? { target: scopedDraft.target } : { clearTarget: true }),
      });
      onBotUpdated(updated);
      onDraftChange(createBotGeneralDraft(updated));
      setStatusMsg(`Saved settings for "${updated.name}".`);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to save bot settings.");
    } finally {
      setSaving(false);
    }
  };

  const handleAvatarUpload = async (file: File) => {
    if (file.size > 2 * 1024 * 1024) {
      setError("Avatar image must be 2 MiB or smaller (PNG, JPEG, or WebP).");
      return;
    }
    setAvatarBusy(true);
    setError(null);
    setStatusMsg(null);
    try {
      const updated = await uploadBotAvatar(api, bot.id, file);
      onBotUpdated(updated);
      setStatusMsg("Avatar updated.");
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to upload avatar.");
    } finally {
      setAvatarBusy(false);
      if (fileInputRef.current) fileInputRef.current.value = "";
    }
  };

  const handleAvatarDelete = async () => {
    setAvatarBusy(true);
    setError(null);
    setStatusMsg(null);
    try {
      const updated = await deleteBotAvatar(api, bot.id);
      onBotUpdated(updated);
      setConfirmAvatarDelete(false);
      setStatusMsg("Avatar removed; reverted to fallback emoji.");
    } finally {
      setAvatarBusy(false);
    }
  };

  const handleTogglePause = async () => {
    setActionBusy("pause");
    setError(null);
    setStatusMsg(null);
    try {
      const updated = bot.paused ? await resumeBot(api, bot.id) : await pauseBot(api, bot.id);
      onBotUpdated(updated);
      setStatusMsg(updated.paused ? "Bot paused." : "Bot resumed.");
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to update bot pause state.");
    } finally {
      setActionBusy(null);
    }
  };

  const handleCompactNow = async () => {
    setActionBusy("compact");
    setError(null);
    setStatusMsg(null);
    try {
      const res = await compactSession(api, bot.sessionId, 8);
      setStatusMsg(
        res.compactedCount === 0
          ? "History is already compact (nothing to compact yet)."
          : `Compacted ${res.compactedCount} older messages.`,
      );
    } catch (err) {
      setError(err instanceof Error ? err.message : "Compaction failed.");
    } finally {
      setActionBusy(null);
    }
  };

  return (
    <div className="space-y-4">
      {error && <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />}
      {statusMsg && (
        <InlineBanner tone="success" message={statusMsg} onDismiss={() => setStatusMsg(null)} />
      )}

      <SettingsCard
        title="Identity & Avatar"
        badge={
          bot.paused ? (
            <StatusBadge tone="warning">Paused</StatusBadge>
          ) : bot.isRunning ? (
            <StatusBadge tone="success">Running</StatusBadge>
          ) : (
            <StatusBadge tone="neutral">Idle</StatusBadge>
          )
        }
      >
        <div className="flex flex-col gap-5 sm:flex-row sm:items-start">
          <div className="flex flex-col items-center gap-2.5">
            <div className="rounded-full ring-2 ring-[var(--border-subtle)] p-0.5">
              <BotAvatar bot={bot} fallbackLabel={scopedDraft.name} size={64} />
            </div>
            <input
              ref={fileInputRef}
              type="file"
              accept="image/png,image/jpeg,image/webp"
              className="hidden"
              onChange={(e) => {
                const f = e.target.files?.[0];
                if (f) void handleAvatarUpload(f);
              }}
            />
            <div className="flex items-center gap-1.5">
              <button
                type="button"
                disabled={avatarBusy}
                onClick={() => fileInputRef.current?.click()}
                className={BTN_SECONDARY}
              >
                <Upload className="h-3.5 w-3.5" />
                {avatarBusy ? "Uploading…" : "Upload"}
              </button>
              {bot.hasAvatar && (
                <button
                  type="button"
                  disabled={avatarBusy}
                  onClick={() => setConfirmAvatarDelete(true)}
                  className={BTN_SECONDARY}
                  title="Remove custom avatar"
                  aria-label="Remove custom avatar"
                >
                  <Trash2 className="h-3.5 w-3.5" />
                </button>
              )}
            </div>
          </div>

          <div className="flex-1 space-y-3">
            <div className="grid grid-cols-1 gap-3 sm:grid-cols-[1fr_110px]">
              <FieldLabel label="Bot Name" htmlFor={`bot-name-${bot.id}`}>
                <input
                  id={`bot-name-${bot.id}`}
                  type="text"
                  value={scopedDraft.name}
                  onChange={(e) => onDraftChange({ ...scopedDraft, name: e.target.value })}
                  className={INPUT_CLASS}
                />
              </FieldLabel>

              <FieldLabel label="Fallback Icon" htmlFor={`bot-icon-${bot.id}`}>
                <input
                  id={`bot-icon-${bot.id}`}
                  type="text"
                  value={scopedDraft.icon}
                  onChange={(e) => onDraftChange({ ...scopedDraft, icon: e.target.value })}
                  placeholder="🤖"
                  className={`${INPUT_CLASS} text-center`}
                />
              </FieldLabel>
            </div>
          </div>
        </div>
      </SettingsCard>

      <SettingsCard
        title="Agent Target"
        description="Leave as inherit to follow the space default, then the global default."
      >
        <div className="space-y-4">
          <TargetSelector
            value={scopedDraft.target}
            onChange={(target) => onDraftChange({ ...scopedDraft, target })}
            providers={providers}
            externalAgents={settings.externalAgents}
            allowInherit={true}
            inheritLabel="Space default"
            idPrefix={`bot-${bot.id}`}
          />
          <FieldLabel label="Thinking Level" htmlFor={`bot-thinking-${bot.id}`}>
            <select
              id={`bot-thinking-${bot.id}`}
              value={scopedDraft.thinkingLevel}
              onChange={(e) =>
                onDraftChange({
                  ...scopedDraft,
                  thinkingLevel: e.target.value as ThinkingLevel,
                })
              }
              className={SELECT_CLASS}
            >
              {THINKING_LEVELS.map((lvl) => (
                <option key={lvl} value={lvl}>
                  {lvl}
                </option>
              ))}
            </select>
          </FieldLabel>
        </div>
      </SettingsCard>

      <SettingsCard
        title="Actions / Lifecycle"
        description={
          bot.paused
            ? "Background wake-ups and schedules are paused. Direct messages still work."
            : "Pause background wake-ups and schedules, or compact context."
        }
        badge={<StatusBadge tone="neutral">Auto-compact enabled</StatusBadge>}
      >
        <div className="space-y-4">
          <div className="flex flex-wrap items-center gap-2.5">
            <button
              type="button"
              disabled={actionBusy !== null}
              onClick={() => void handleTogglePause()}
              className={bot.paused ? BTN_PRIMARY : BTN_SECONDARY}
            >
              {actionBusy === "pause" ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : bot.paused ? (
                <Play className="h-3.5 w-3.5" />
              ) : (
                <Pause className="h-3.5 w-3.5 text-[var(--status-warning)]" />
              )}
              {bot.paused ? "Resume" : "Pause"}
            </button>

            <button
              type="button"
              disabled={actionBusy !== null}
              onClick={() => void handleCompactNow()}
              className={BTN_SECONDARY}
            >
              {actionBusy === "compact" ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <Minimize2 className="h-3.5 w-3.5" />
              )}
              Compact now
            </button>
          </div>

          <div className="border-t border-[var(--border-subtle)] pt-3 space-y-3">
            <div className="flex items-center justify-between gap-3">
              <div className="space-y-0.5">
                <div className="text-[0.8125rem] font-medium text-[var(--text-primary)]">
                  Working Hours
                </div>
                <p className="text-[0.75rem] text-[var(--text-secondary)]">
                  {scopedDraft.workingHours.enabled
                    ? validateWorkingHours(scopedDraft.workingHours) ??
                      `${scopedDraft.workingHours.startAt} – ${scopedDraft.workingHours.endAt} local (${formatWorkingDaysSummary(scopedDraft.workingHours.days)})`
                    : "Off"}
                </p>
              </div>
              <ToggleSwitch
                id={`bot-working-hours-${bot.id}`}
                checked={scopedDraft.workingHours.enabled}
                onChange={(enabled) =>
                  onDraftChange({
                    ...scopedDraft,
                    workingHours: {
                      ...scopedDraft.workingHours,
                      enabled,
                      days:
                        enabled && scopedDraft.workingHours.days.length === 0
                          ? [1, 2, 3, 4, 5]
                          : scopedDraft.workingHours.days,
                    },
                  })
                }
                ariaLabel={`Toggle working hours for ${bot.name}`}
              />
            </div>

            {scopedDraft.workingHours.enabled && (
              <div className="space-y-3">
                <div className="flex flex-wrap items-end gap-3">
                  <div className="w-[8rem]">
                    <FieldLabel label="Start (local)" htmlFor={`bot-wh-start-${bot.id}`}>
                      <input
                        id={`bot-wh-start-${bot.id}`}
                        type="text"
                        placeholder="09:00"
                        value={scopedDraft.workingHours.startAt}
                        onChange={(e) =>
                          onDraftChange({
                            ...scopedDraft,
                            workingHours: {
                              ...scopedDraft.workingHours,
                              startAt: e.target.value,
                            },
                          })
                        }
                        className={INPUT_CLASS}
                      />
                    </FieldLabel>
                  </div>
                  <div className="w-[8rem]">
                    <FieldLabel label="End (local)" htmlFor={`bot-wh-end-${bot.id}`}>
                      <input
                        id={`bot-wh-end-${bot.id}`}
                        type="text"
                        placeholder="18:00"
                        value={scopedDraft.workingHours.endAt}
                        onChange={(e) =>
                          onDraftChange({
                            ...scopedDraft,
                            workingHours: {
                              ...scopedDraft.workingHours,
                              endAt: e.target.value,
                            },
                          })
                        }
                        className={INPUT_CLASS}
                      />
                    </FieldLabel>
                  </div>
                </div>

                <FieldLabel label="Days">
                  <div className="flex flex-wrap gap-1.5">
                    {WORKING_DAYS.map(({ num, label }) => {
                      const active = scopedDraft.workingHours.days.includes(num);
                      return (
                        <button
                          key={num}
                          type="button"
                          aria-pressed={active}
                          onClick={() => {
                            const nextDays = active
                              ? scopedDraft.workingHours.days.filter((d) => d !== num)
                              : [...scopedDraft.workingHours.days, num].sort((a, b) => a - b);
                            onDraftChange({
                              ...scopedDraft,
                              workingHours: {
                                ...scopedDraft.workingHours,
                                days: nextDays,
                              },
                            });
                          }}
                          className={`rounded-md border px-2.5 py-1 text-[0.75rem] font-medium transition-colors cursor-pointer ${
                            active
                              ? "border-[var(--accent)] bg-[var(--bg-surface-elevated)] text-[var(--text-primary)]"
                              : "border-[var(--border-subtle)] bg-[var(--bg-rail-global)] text-[var(--text-secondary)] hover:text-[var(--text-primary)]"
                          }`}
                        >
                          {label}
                        </button>
                      );
                    })}
                  </div>
                </FieldLabel>
              </div>
            )}
          </div>
        </div>
      </SettingsCard>

      <SaveBar
        dirty={dirty}
        saving={saving}
        onSave={() => void handleSave()}
        onRevert={() => {
          onDraftChange(createBotGeneralDraft(bot));
          setError(null);
          setStatusMsg(null);
        }}
      />

      <ConfirmDialog
        open={confirmAvatarDelete}
        title="Remove custom avatar?"
        description={
          <>
            Remove the custom avatar for{" "}
            <strong className="text-[var(--text-primary)]">{bot.name}</strong> and revert to its
            fallback emoji?
          </>
        }
        confirmLabel="Remove"
        confirmingLabel="Removing…"
        onConfirm={handleAvatarDelete}
        onCancel={() => setConfirmAvatarDelete(false)}
      />
    </div>
  );
}

// ============================================================================
// 2. Instructions (`agent.md`) Sub-Tab
// ============================================================================

export function BotInstructionsSubTab({ bot }: { bot: Bot }) {
  const { api } = useAppStore();
  const [loaded, setLoaded] = useState<string>("");
  const [draft, setDraft] = useState<string>("");
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [preview, setPreview] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [savedMsg, setSavedMsg] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError(null);
    setSavedMsg(null);
    getBotAgentMd(api, bot.id)
      .then((res) => {
        if (cancelled || res.botId !== bot.id) return;
        setLoaded(res.content);
        setDraft(res.content);
      })
      .catch((err) => {
        if (cancelled) return;
        setError(err instanceof Error ? err.message : "Failed to load agent.md.");
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [api, bot.id]);

  const dirty = draft !== loaded;
  useReportDirty(dirty);

  const handleSave = async () => {
    if (saving) return;
    setSaving(true);
    setError(null);
    setSavedMsg(null);
    try {
      const res = await updateBotAgentMd(api, bot.id, draft);
      setLoaded(res.content);
      setDraft(res.content);
      setSavedMsg("Instructions saved.");
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to save agent.md.");
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="space-y-4">
      {error && <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />}
      {savedMsg && (
        <InlineBanner tone="success" message={savedMsg} onDismiss={() => setSavedMsg(null)} />
      )}

      <SettingsCard
        title="Bot Instructions (agent.md)"
        description="System instructions injected into every turn for this bot."
        actions={
          <button
            type="button"
            onClick={() => setPreview((v) => !v)}
            className={BTN_SECONDARY}
          >
            <Eye className="h-3.5 w-3.5" />
            {preview ? "Edit" : "Preview"}
          </button>
        }
      >
        {loading ? (
          <div className="flex items-center gap-2 py-8 text-[0.8125rem] text-[var(--text-muted)]">
            <Loader2 className="h-4 w-4 animate-spin" />
            Loading instructions…
          </div>
        ) : preview ? (
          <div className="prose prose-sm max-w-none rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] p-4 text-[0.8125rem] text-[var(--text-primary)]">
            {draft.trim() ? (
              <ReactMarkdown remarkPlugins={[remarkGfm]}>{draft}</ReactMarkdown>
            ) : (
              <p className="text-[var(--text-muted)] italic">No instructions written yet.</p>
            )}
          </div>
        ) : (
          <div className="space-y-2">
            <textarea
              aria-label="Bot instructions markdown"
              value={draft}
              onChange={(e) => setDraft(e.target.value)}
              rows={14}
              placeholder="# Role & Guidelines&#10;&#10;Describe this bot's responsibilities, tone, and boundaries…"
              className={`${INPUT_CLASS} font-mono text-[0.78125rem] leading-relaxed`}
            />
            <div className="flex items-center justify-between text-[0.71875rem] text-[var(--text-muted)]">
              <span>{dirty ? "Unsaved changes" : "Saved"}</span>
              <span className="tabular-nums">{draft.length.toLocaleString()} chars</span>
            </div>
          </div>
        )}
      </SettingsCard>

      <SaveBar
        dirty={dirty}
        saving={saving}
        onSave={() => void handleSave()}
        onRevert={() => {
          setDraft(loaded);
          setError(null);
          setSavedMsg(null);
        }}
      />
    </div>
  );
}

// ============================================================================
// 3. Memory Sub-Tab (hierarchical file tree + markdown viewer/editor)
// ============================================================================

interface MemoryTreeNode {
  name: string;
  path: string;
  isDir: boolean;
  children: MemoryTreeNode[];
}

export function buildMemoryTree(paths: string[]): MemoryTreeNode[] {
  const root: MemoryTreeNode[] = [];
  const sorted = [...paths].sort((a, b) => a.localeCompare(b));

  for (const fullPath of sorted) {
    const parts = fullPath.split("/").filter(Boolean);
    let level = root;
    let accum = "";
    parts.forEach((part, idx) => {
      accum = accum ? `${accum}/${part}` : part;
      const isDir = idx < parts.length - 1;
      let node = level.find((n) => n.name === part && n.isDir === isDir);
      if (!node) {
        node = { name: part, path: accum, isDir, children: [] };
        level.push(node);
      }
      level = node.children;
    });
  }

  const sortNodes = (nodes: MemoryTreeNode[]) => {
    nodes.sort((a, b) => {
      if (a.isDir !== b.isDir) return a.isDir ? -1 : 1;
      return a.name.localeCompare(b.name);
    });
    for (const n of nodes) sortNodes(n.children);
  };
  sortNodes(root);
  return root;
}

export function BotMemorySubTab({ bot }: { bot: Bot }) {
  const { api } = useAppStore();
  const [files, setFiles] = useState<string[]>([]);
  const [selectedPath, setSelectedPath] = useState<string | null>(null);
  const [loadedContent, setLoadedContent] = useState("");
  const [draftContent, setDraftContent] = useState("");
  const [listLoading, setListLoading] = useState(true);
  const [fileLoading, setFileLoading] = useState(false);
  const [saving, setSaving] = useState(false);
  const [creating, setCreating] = useState(false);
  const [newPath, setNewPath] = useState("");
  const [collapsedDirs, setCollapsedDirs] = useState<Record<string, boolean>>({});
  const [pendingDeletePath, setPendingDeletePath] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [statusMsg, setStatusMsg] = useState<string | null>(null);

  const loadList = async (selectAfter?: string) => {
    setListLoading(true);
    setError(null);
    try {
      const res = await getBotMemory(api, bot.id);
      setFiles(res.files);
      const nextSelection =
        selectAfter && res.files.includes(selectAfter)
          ? selectAfter
          : res.files.includes("index.md")
            ? "index.md"
            : res.files[0] ?? null;
      setSelectedPath(nextSelection);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to load memory files.");
    } finally {
      setListLoading(false);
    }
  };

  useEffect(() => {
    setSelectedPath(null);
    setLoadedContent("");
    setDraftContent("");
    void loadList();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [api, bot.id]);

  useEffect(() => {
    if (!selectedPath) {
      setLoadedContent("");
      setDraftContent("");
      return;
    }
    let cancelled = false;
    setFileLoading(true);
    setError(null);
    getBotMemoryFile(api, bot.id, selectedPath)
      .then((res) => {
        if (cancelled) return;
        setLoadedContent(res.content);
        setDraftContent(res.content);
      })
      .catch((err) => {
        if (cancelled) return;
        setError(err instanceof Error ? err.message : `Failed to read ${selectedPath}.`);
      })
      .finally(() => {
        if (!cancelled) setFileLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [api, bot.id, selectedPath]);

  const tree = useMemo(() => buildMemoryTree(files), [files]);
  const dirty = selectedPath !== null && draftContent !== loadedContent;
  useReportDirty(dirty);

  const handleSave = async () => {
    if (!selectedPath || saving) return;
    setSaving(true);
    setError(null);
    setStatusMsg(null);
    try {
      const res = await putBotMemoryFile(api, bot.id, selectedPath, draftContent);
      setLoadedContent(res.content);
      setDraftContent(res.content);
      setStatusMsg(`Saved ${selectedPath}.`);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to save memory file.");
    } finally {
      setSaving(false);
    }
  };

  const handleCreateFile = async () => {
    let p = newPath.trim().replace(/^\/+/, "");
    if (!p) return;
    // Creating a file selects it, which would drop the open file's unsaved draft.
    if (!confirmDiscard(dirty)) return;
    if (!p.endsWith(".md")) p = `${p}.md`;
    setSaving(true);
    setError(null);
    try {
      await putBotMemoryFile(api, bot.id, p, `# ${p.replace(/\.md$/, "")}\n\n`);
      setCreating(false);
      setNewPath("");
      await loadList(p);
      setStatusMsg(`Created ${p}.`);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to create memory file.");
    } finally {
      setSaving(false);
    }
  };

  const handleDeleteFile = async () => {
    if (!pendingDeletePath) return;
    const path = pendingDeletePath;
    setSaving(true);
    setError(null);
    try {
      await deleteBotMemoryFile(api, bot.id, path);
      setPendingDeletePath(null);
      await loadList();
      setStatusMsg(`Deleted ${path}.`);
    } finally {
      setSaving(false);
    }
  };

  const renderNodes = (nodes: MemoryTreeNode[], depth = 0) =>
    nodes.map((node) => {
      if (node.isDir) {
        const collapsed = Boolean(collapsedDirs[node.path]);
        return (
          <div key={node.path}>
            <button
              type="button"
              onClick={() =>
                setCollapsedDirs((prev) => ({ ...prev, [node.path]: !prev[node.path] }))
              }
              style={{ paddingLeft: pxToRem(8 + depth * 12) }}
              className="flex w-full items-center gap-1.5 rounded-md py-1 pr-2 text-left text-[0.75rem] font-medium text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] cursor-pointer"
            >
              {collapsed ? (
                <Folder className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
              ) : (
                <FolderOpen className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
              )}
              <span className="truncate">{node.name}</span>
            </button>
            {!collapsed && renderNodes(node.children, depth + 1)}
          </div>
        );
      }
      const active = selectedPath === node.path;
      return (
        <button
          key={node.path}
          type="button"
          onClick={() => {
            if (node.path === selectedPath || !confirmDiscard(dirty)) return;
            setSelectedPath(node.path);
          }}
          style={{ paddingLeft: pxToRem(8 + depth * 12) }}
          className={`flex w-full items-center gap-1.5 rounded-md py-1 pr-2 text-left text-[0.75rem] transition-colors cursor-pointer ${
            active
              ? "bg-[var(--bg-active)] font-medium text-[var(--text-primary)]"
              : "text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
          }`}
        >
          <FileText className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
          <span className="truncate">{node.name}</span>
        </button>
      );
    });

  return (
    <div className="space-y-4">
      {error && <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />}
      {statusMsg && (
        <InlineBanner tone="success" message={statusMsg} onDismiss={() => setStatusMsg(null)} />
      )}

      <SettingsCard
        title="Bot Memory"
        description="Persistent hierarchical Markdown notes owned by this bot."
        actions={
          <button
            type="button"
            onClick={() => setCreating((v) => !v)}
            className={BTN_SECONDARY}
          >
            <FilePlus className="h-3.5 w-3.5" />
            New File
          </button>
        }
      >
        {creating && (
          <div className="mb-3 flex flex-wrap items-center gap-2 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] p-2.5">
            <input
              type="text"
              value={newPath}
              onChange={(e) => setNewPath(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  void handleCreateFile();
                }
              }}
              placeholder="e.g. notes/deploy.md"
              className={`${INPUT_CLASS} flex-1`}
            />
            <button
              type="button"
              disabled={!newPath.trim() || saving}
              onClick={() => void handleCreateFile()}
              className={BTN_PRIMARY}
            >
              Create
            </button>
            <button
              type="button"
              onClick={() => setCreating(false)}
              className={BTN_SECONDARY}
            >
              Cancel
            </button>
          </div>
        )}

        <div className="grid grid-cols-1 gap-3 md:grid-cols-[200px_1fr]">
          {/* Tree */}
          <div className="max-h-[21.25rem] overflow-y-auto rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] p-1.5">
            {listLoading ? (
              <div className="p-3 text-[0.75rem] text-[var(--text-muted)]">Loading…</div>
            ) : tree.length === 0 ? (
              <div className="p-3 text-[0.75rem] text-[var(--text-muted)]">No memory files yet.</div>
            ) : (
              renderNodes(tree)
            )}
          </div>

          {/* Editor */}
          <div className="space-y-2.5">
            {selectedPath ? (
              <>
                <div className="flex items-center justify-between gap-2">
                  <span className="truncate font-mono text-[0.75rem] font-medium text-[var(--text-primary)]">
                    {selectedPath}
                  </span>
                  <button
                    type="button"
                    disabled={saving}
                    onClick={() => setPendingDeletePath(selectedPath)}
                    className="inline-flex items-center gap-1 rounded px-2 py-1 text-[0.71875rem] text-[var(--text-muted)] hover:bg-[var(--status-danger-bg)] hover:text-[var(--status-danger)] cursor-pointer"
                  >
                    <Trash2 className="h-3 w-3" />
                    Delete
                  </button>
                </div>
                {fileLoading ? (
                  <div className="flex items-center gap-2 py-8 text-[0.78125rem] text-[var(--text-muted)]">
                    <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    Reading {selectedPath}…
                  </div>
                ) : (
                  <textarea
                    aria-label={`Memory file ${selectedPath}`}
                    value={draftContent}
                    onChange={(e) => setDraftContent(e.target.value)}
                    rows={12}
                    className={`${INPUT_CLASS} font-mono text-[0.78125rem] leading-relaxed`}
                  />
                )}
                <SaveBar
                  dirty={dirty}
                  saving={saving}
                  onSave={() => void handleSave()}
                  onRevert={() => setDraftContent(loadedContent)}
                />
              </>
            ) : (
              <div className="flex h-[13.75rem] items-center justify-center rounded-lg border border-dashed border-[var(--border-strong)] text-[0.78125rem] text-[var(--text-muted)]">
                Select a memory file to view or edit.
              </div>
            )}
          </div>
        </div>
      </SettingsCard>

      <ConfirmDialog
        open={pendingDeletePath !== null}
        title="Delete memory file?"
        description={
          <>
            This will permanently delete{" "}
            <strong className="font-mono text-[var(--text-primary)]">{pendingDeletePath}</strong>.
            This cannot be undone.
          </>
        }
        confirmLabel="Delete"
        confirmingLabel="Deleting…"
        onConfirm={handleDeleteFile}
        onCancel={() => setPendingDeletePath(null)}
      />
    </div>
  );
}

// ============================================================================
// 4. Plugins & MCP Sub-Tab
// ============================================================================

export function BotPluginsMcpSubTab({ bot }: { bot: Bot }) {
  const { api } = useAppStore();
  const [plugins, setPlugins] = useState<PluginInfo[]>([]);
  const [servers, setServers] = useState<McpServerSnapshot[]>([]);
  const [loading, setLoading] = useState(true);
  const [reloadingMcp, setReloadingMcp] = useState(false);
  const [installSource, setInstallSource] = useState("");
  const [installing, setInstalling] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [statusMsg, setStatusMsg] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError(null);
    setStatusMsg(null);
    Promise.all([listBotPlugins(api, bot.id), listBotMcp(api, bot.id)])
      .then(([pRes, mRes]) => {
        if (cancelled) return;
        setPlugins(pRes.plugins);
        setServers(mRes.servers);
      })
      .catch((err) => {
        if (cancelled) return;
        setError(err instanceof Error ? err.message : "Failed to load plugins & MCP servers.");
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [api, bot.id]);

  const handleTogglePlugin = async (pluginId: string, enabled: boolean) => {
    setError(null);
    try {
      const res = await setBotPluginEnabled(api, bot.id, pluginId, enabled);
      setPlugins(res.plugins);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to toggle plugin.");
    }
  };

  const handleInstall = async () => {
    if (!installSource.trim() || installing) return;
    setInstalling(true);
    setError(null);
    setStatusMsg(null);
    try {
      const res = await installBotPlugin(api, bot.id, installSource.trim());
      setPlugins(res.plugins);
      setInstallSource("");
      setStatusMsg(`Installed plugin "${res.installedName}".`);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to install plugin.");
    } finally {
      setInstalling(false);
    }
  };

  const handleReloadMcp = async () => {
    if (reloadingMcp) return;
    setReloadingMcp(true);
    setError(null);
    setStatusMsg(null);
    try {
      const res = await reloadBotMcp(api, bot.id);
      setServers(res.servers);
      setStatusMsg("MCP servers reloaded.");
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to reload MCP servers.");
    } finally {
      setReloadingMcp(false);
    }
  };

  return (
    <div className="space-y-4">
      {error && <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />}
      {statusMsg && (
        <InlineBanner tone="success" message={statusMsg} onDismiss={() => setStatusMsg(null)} />
      )}

      <SettingsCard
        title="Plugins (Skills, Subagents & Hooks)"
        description="Installed and custom plugins active for this bot."
      >
        <div className="space-y-3">
          <div className="flex gap-2">
            <input
              type="text"
              value={installSource}
              onChange={(e) => setInstallSource(e.target.value)}
              placeholder="Install plugin from local path or git URL…"
              className={INPUT_CLASS}
            />
            <button
              type="button"
              disabled={!installSource.trim() || installing}
              onClick={() => void handleInstall()}
              className={`${BTN_SECONDARY} shrink-0`}
            >
              {installing ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Plus className="h-3.5 w-3.5" />}
              Install
            </button>
          </div>

          {loading ? (
            <div className="py-4 text-[0.78125rem] text-[var(--text-muted)]">Loading plugins…</div>
          ) : plugins.length === 0 ? (
            <div className="rounded-lg border border-dashed border-[var(--border-strong)] p-4 text-center text-[0.78125rem] text-[var(--text-muted)]">
              No plugins configured for this bot.
            </div>
          ) : (
            <div className="space-y-2">
              {plugins.map((p) => (
                <div
                  key={p.id}
                  className="rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] p-3"
                >
                  <div className="flex items-start justify-between gap-3">
                    <div className="min-w-0">
                      <div className="flex flex-wrap items-center gap-1.5">
                        <span className="font-medium text-[var(--text-primary)]">{p.name}</span>
                        {p.version && <StatusBadge tone="neutral">v{p.version}</StatusBadge>}
                        {p.isCustom && <StatusBadge tone="accent">Custom</StatusBadge>}
                        {p.isDirect && <StatusBadge tone="neutral">Direct</StatusBadge>}
                      </div>
                      {p.description && (
                        <p className="mt-0.5 text-[0.75rem] text-[var(--text-secondary)]">
                          {p.description}
                        </p>
                      )}
                      <div className="mt-2 flex flex-wrap gap-1.5 text-[0.6875rem] text-[var(--text-muted)]">
                        <span>Skills: {p.skillCount}</span>
                        <span>•</span>
                        <span>Agents: {p.subagentCount}</span>
                        <span>•</span>
                        <span>Hooks: {p.hookCount}</span>
                        <span>•</span>
                        <span>MCP: {p.mcpServerCount}</span>
                      </div>
                      {(p.skillNames.length > 0 || p.subagentNames.length > 0 || p.hookEvents.length > 0) && (
                        <div className="mt-2 flex flex-wrap gap-1">
                          {p.skillNames.map((s) => (
                            <span
                              key={`sk-${s}`}
                              className="rounded bg-[var(--bg-kbd)] px-1.5 py-0.5 text-[0.6875rem] text-[var(--text-secondary)]"
                            >
                              skill:{s}
                            </span>
                          ))}
                          {p.subagentNames.map((a) => (
                            <span
                              key={`ag-${a}`}
                              className="rounded bg-[var(--bg-kbd)] px-1.5 py-0.5 text-[0.6875rem] text-[var(--text-secondary)]"
                            >
                              agent:{a}
                            </span>
                          ))}
                          {p.hookEvents.map((h) => (
                            <span
                              key={`hk-${h}`}
                              className="rounded bg-[var(--bg-kbd)] px-1.5 py-0.5 text-[0.6875rem] text-[var(--text-secondary)]"
                            >
                              hook:{h}
                            </span>
                          ))}
                        </div>
                      )}
                    </div>
                    <ToggleSwitch
                      checked={p.enabled}
                      onChange={(next) => void handleTogglePlugin(p.id, next)}
                      ariaLabel={`Enable plugin ${p.name}`}
                    />
                  </div>
                </div>
              ))}
            </div>
          )}
        </div>
      </SettingsCard>

      <SettingsCard
        title="MCP Servers"
        description="Model Context Protocol servers connected in this bot's scope."
        actions={
          <button
            type="button"
            disabled={reloadingMcp}
            onClick={() => void handleReloadMcp()}
            className={BTN_SECONDARY}
          >
            <RefreshCw className={`h-3.5 w-3.5 ${reloadingMcp ? "animate-spin" : ""}`} />
            Reload MCP
          </button>
        }
      >
        {loading ? (
          <div className="py-4 text-[0.78125rem] text-[var(--text-muted)]">Loading MCP servers…</div>
        ) : servers.length === 0 ? (
          <div className="rounded-lg border border-dashed border-[var(--border-strong)] p-4 text-center text-[0.78125rem] text-[var(--text-muted)]">
            No MCP servers configured.
          </div>
        ) : (
          <div className="space-y-2">
            {servers.map((srv) => {
              const tone =
                srv.status.type === "Connected"
                  ? "success"
                  : srv.status.type === "Error"
                    ? "danger"
                    : "neutral";
              return (
                <div
                  key={`${srv.pluginId}:${srv.name}`}
                  className="rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] p-3"
                >
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-2">
                      <Plug className="h-3.5 w-3.5 text-[var(--text-muted)]" />
                      <span className="font-medium text-[var(--text-primary)]">{srv.name}</span>
                      <StatusBadge tone={tone}>
                        {srv.status.type === "Error" ? "Error" : srv.status.type}
                      </StatusBadge>
                    </div>
                    <span className="text-[0.71875rem] text-[var(--text-muted)] tabular-nums">
                      {srv.transportKind} • {srv.toolCount} tools
                    </span>
                  </div>
                  {srv.status.type === "Error" && (
                    <p className="mt-1.5 text-[0.75rem] text-[var(--status-danger-text)]">
                      {srv.status.value}
                    </p>
                  )}
                  {srv.secretIssue && <SecretIssueNotice issue={srv.secretIssue} />}
                  {srv.toolNames.length > 0 && (
                    <div className="mt-2 flex flex-wrap gap-1">
                      {srv.toolNames.slice(0, 12).map((t) => (
                        <span
                          key={t}
                          className="rounded bg-[var(--bg-kbd)] px-1.5 py-0.5 font-mono text-[0.65625rem] text-[var(--text-secondary)]"
                        >
                          {t}
                        </span>
                      ))}
                      {srv.toolNames.length > 12 && (
                        <span className="text-[0.6875rem] text-[var(--text-muted)]">
                          +{srv.toolNames.length - 12} more
                        </span>
                      )}
                    </div>
                  )}
                </div>
              );
            })}
          </div>
        )}
      </SettingsCard>
    </div>
  );
}

// ============================================================================
// 5. Inbox Settings Sub-Tab
// ============================================================================

const SEVERITIES: InboxSeverity[] = ["Low", "Info", "Warning", "Urgent"];
const DIGEST_PRESETS = [
  { label: "5m", secs: 300 },
  { label: "15m", secs: 900 },
  { label: "30m", secs: 1800 },
  { label: "1h", secs: 3600 },
  { label: "6h", secs: 21600 },
];

export function BotInboxSubTab({ bot }: { bot: Bot }) {
  const { api } = useAppStore();
  const [loaded, setLoaded] = useState<BotInboxSettings | null>(null);
  const [severity, setSeverity] = useState<InboxSeverity>("Warning");
  const [digestSecs, setDigestSecs] = useState<number>(900);
  const [mutedTypes, setMutedTypes] = useState<string[]>([]);
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [savedMsg, setSavedMsg] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError(null);
    setSavedMsg(null);
    getBotInboxSettings(api, bot.id)
      .then((res) => {
        if (cancelled || res.botId !== bot.id) return;
        setLoaded(res);
        setSeverity(res.immediateMinSeverity);
        setDigestSecs(res.digestIntervalSecs);
        setMutedTypes(res.mutedEventTypes);
      })
      .catch((err) => {
        if (cancelled) return;
        setError(err instanceof Error ? err.message : "Failed to load inbox settings.");
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [api, bot.id]);

  const dirty =
    loaded !== null &&
    (severity !== loaded.immediateMinSeverity ||
      digestSecs !== loaded.digestIntervalSecs ||
      JSON.stringify(mutedTypes) !== JSON.stringify(loaded.mutedEventTypes));
  useReportDirty(dirty);

  const handleSave = async () => {
    if (saving) return;
    setSaving(true);
    setError(null);
    setSavedMsg(null);
    try {
      const updated = await updateBotInboxSettings(api, bot.id, {
        immediateMinSeverity: severity,
        digestIntervalSecs: Math.max(60, Math.floor(digestSecs || 900)),
        mutedEventTypes: mutedTypes,
      });
      setLoaded(updated);
      setSeverity(updated.immediateMinSeverity);
      setDigestSecs(updated.digestIntervalSecs);
      setMutedTypes(updated.mutedEventTypes);
      setSavedMsg("Inbox wake-up policy saved.");
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to save inbox settings.");
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="space-y-4">
      {error && <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />}
      {savedMsg && (
        <InlineBanner tone="success" message={savedMsg} onDismiss={() => setSavedMsg(null)} />
      )}

      <SettingsCard
        title="Bot Inbox & Wake-Up Routing"
        description="Control which events wake this bot immediately versus batching into a periodic digest."
      >
        {loading ? (
          <div className="flex items-center gap-2 py-6 text-[0.78125rem] text-[var(--text-muted)]">
            <Loader2 className="h-4 w-4 animate-spin" />
            Loading inbox settings…
          </div>
        ) : (
          <div className="space-y-4">
            <FieldLabel
              label="Immediate Wake Minimum Severity"
              hint="Events at or above this level wake the bot right away (communication events and finished sessions always wake immediately)"
              htmlFor={`bot-inbox-sev-${bot.id}`}
            >
              <div className="flex flex-wrap gap-1.5">
                {SEVERITIES.map((s) => (
                  <button
                    key={s}
                    type="button"
                    onClick={() => setSeverity(s)}
                    className={`inline-flex items-center gap-1.5 rounded-lg border px-3 py-1.5 text-[0.78125rem] font-medium transition-colors cursor-pointer ${
                      severity === s
                        ? "border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--accent-text)]"
                        : "border-[var(--border-subtle)] bg-[var(--bg-surface)] text-[var(--text-secondary)] hover:bg-[var(--bg-hover)]"
                    }`}
                  >
                    <Bell className="h-3 w-3" />
                    {s}
                  </button>
                ))}
              </div>
            </FieldLabel>

            <FieldLabel
              label="Digest Interval (seconds)"
              hint="Lower-severity events are batched on this cadence (communication events and finished sessions are never batched; mute them to opt out)"
              htmlFor={`bot-inbox-digest-${bot.id}`}
            >
              <div className="space-y-2">
                <div className="flex flex-wrap gap-1.5">
                  {DIGEST_PRESETS.map((p) => (
                    <button
                      key={p.secs}
                      type="button"
                      onClick={() => setDigestSecs(p.secs)}
                      className={`rounded-md border px-2.5 py-1 text-[0.75rem] font-medium transition-colors cursor-pointer ${
                        digestSecs === p.secs
                          ? "border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--accent-text)]"
                          : "border-[var(--border-subtle)] bg-[var(--bg-rail-space)] text-[var(--text-secondary)] hover:bg-[var(--bg-hover)]"
                      }`}
                    >
                      {p.label}
                    </button>
                  ))}
                </div>
                <input
                  id={`bot-inbox-digest-${bot.id}`}
                  type="number"
                  min={60}
                  step={60}
                  value={digestSecs}
                  onChange={(e) => setDigestSecs(Number(e.target.value) || 60)}
                  className={INPUT_CLASS}
                />
              </div>
            </FieldLabel>

            <FieldLabel
              label="Muted Event Types"
              hint="Events with these types will be ignored by this bot"
            >
              <TagListEditor
                items={mutedTypes}
                onChange={setMutedTypes}
                placeholder="e.g. session.idle, issue.commented…"
                emptyText="No muted event types."
              />
            </FieldLabel>
          </div>
        )}
      </SettingsCard>

      <SaveBar
        dirty={dirty}
        saving={saving}
        onSave={() => void handleSave()}
        onRevert={() => {
          if (!loaded) return;
          setSeverity(loaded.immediateMinSeverity);
          setDigestSecs(loaded.digestIntervalSecs);
          setMutedTypes(loaded.mutedEventTypes);
        }}
      />
    </div>
  );
}

// ============================================================================
// 6. Schedules Sub-Tab
// ============================================================================

function formatScheduleKind(task: ScheduledTask): string {
  switch (task.kind.type) {
    case "Once":
      return "One-shot";
    case "Interval":
      return `Every ${task.kind.value.intervalSecs}s`;
    case "Cron":
      return `Cron: ${task.kind.value.expr} (${task.kind.value.timezone.toLowerCase() === "utc" ? "UTC" : "server time"})`;
  }
}

function browserTimeZone(): string {
  try {
    return Intl.DateTimeFormat().resolvedOptions().timeZone || "an unknown timezone";
  } catch {
    return "an unknown timezone";
  }
}

export function BotSchedulesSubTab({ bot }: { bot: Bot }) {
  const { api } = useAppStore();
  const [schedules, setSchedules] = useState<ScheduledTask[]>([]);
  const [loading, setLoading] = useState(true);
  const [showCreate, setShowCreate] = useState(false);
  const [mode, setMode] = useState<"cron" | "interval" | "once">("cron");
  const [label, setLabel] = useState("");
  const [prompt, setPrompt] = useState("");
  const [cronExpr, setCronExpr] = useState("0 9 * * 1-5");
  const [timezone, setTimezone] = useState<"local" | "utc">("local");
  const [intervalSecs, setIntervalSecs] = useState(3600);
  const [delaySecs, setDelaySecs] = useState(300);
  const [severity, setSeverity] = useState<InboxSeverity>("Urgent");
  const [busy, setBusy] = useState(false);
  const [pendingCancelTask, setPendingCancelTask] = useState<{ id: string; label: string } | null>(
    null,
  );
  const [error, setError] = useState<string | null>(null);
  const [statusMsg, setStatusMsg] = useState<string | null>(null);

  const load = async () => {
    setLoading(true);
    setError(null);
    try {
      const res = await listBotSchedules(api, bot.id, true);
      setSchedules(res.schedules);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to load schedules.");
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    void load();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [api, bot.id]);

  const handleCreate = async () => {
    if (!prompt.trim() || busy) return;
    setBusy(true);
    setError(null);
    setStatusMsg(null);
    try {
      const req: CreateScheduleRequest = {
        prompt: prompt.trim(),
        label: label.trim() || undefined,
        severity,
        ...(mode === "cron"
          ? { cron: cronExpr.trim(), timezone }
          : mode === "interval"
            ? { intervalSecs: Math.max(5, Math.floor(intervalSecs)) }
            : { delaySecs: Math.max(5, Math.floor(delaySecs)) }),
      };
      const created = await createBotSchedule(api, bot.id, req);
      setSchedules((prev) => [created, ...prev]);
      setShowCreate(false);
      setLabel("");
      setPrompt("");
      setStatusMsg("Schedule created.");
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to create schedule.");
    } finally {
      setBusy(false);
    }
  };

  const handleToggle = async (task: ScheduledTask) => {
    setBusy(true);
    setError(null);
    try {
      const updated = task.enabled
        ? await pauseBotSchedule(api, bot.id, task.id)
        : await resumeBotSchedule(api, bot.id, task.id);
      setSchedules((prev) => prev.map((s) => (s.id === task.id ? updated : s)));
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to update schedule.");
    } finally {
      setBusy(false);
    }
  };

  const handleCancel = async () => {
    if (!pendingCancelTask) return;
    const taskId = pendingCancelTask.id;
    setBusy(true);
    setError(null);
    try {
      await deleteBotSchedule(api, bot.id, taskId);
      setSchedules((prev) => prev.filter((s) => s.id !== taskId));
      setPendingCancelTask(null);
      setStatusMsg("Schedule cancelled.");
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="space-y-4">
      {error && <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />}
      {statusMsg && (
        <InlineBanner tone="success" message={statusMsg} onDismiss={() => setStatusMsg(null)} />
      )}

      <SettingsCard
        title="Scheduled Wake-Ups"
        description="Automatic cron, interval, or one-shot prompts delivered to this bot."
        actions={
          <button
            type="button"
            onClick={() => setShowCreate((v) => !v)}
            className={BTN_PRIMARY}
          >
            <Plus className="h-3.5 w-3.5" />
            New Schedule
          </button>
        }
      >
        {showCreate && (
          <div className="mb-4 space-y-3 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] p-3.5">
            <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
              <FieldLabel label="Label (optional)">
                <input
                  type="text"
                  value={label}
                  onChange={(e) => setLabel(e.target.value)}
                  placeholder="e.g. Daily triage"
                  className={INPUT_CLASS}
                />
              </FieldLabel>

              <FieldLabel label="Trigger Kind">
                <select
                  value={mode}
                  onChange={(e) => setMode(e.target.value as "cron" | "interval" | "once")}
                  className={SELECT_CLASS}
                >
                  <option value="cron">Cron expression</option>
                  <option value="interval">Repeating interval</option>
                  <option value="once">One-shot delay</option>
                </select>
              </FieldLabel>
            </div>

            {mode === "cron" ? (
              <div className="grid grid-cols-1 gap-3 sm:grid-cols-[1fr_140px]">
                <FieldLabel label="Cron Expression" hint="5-field or @daily / @hourly">
                  <input
                    type="text"
                    value={cronExpr}
                    onChange={(e) => setCronExpr(e.target.value)}
                    placeholder="0 9 * * 1-5"
                    className={`${INPUT_CLASS} font-mono`}
                  />
                </FieldLabel>
                <FieldLabel
                  label="Timezone"
                  hint={`The server evaluates cron in its own clock or UTC; your browser is on ${browserTimeZone()}.`}
                >
                  <select
                    value={timezone}
                    onChange={(e) => setTimezone(e.target.value as "local" | "utc")}
                    className={SELECT_CLASS}
                  >
                    <option value="local">Server local time</option>
                    <option value="utc">UTC</option>
                  </select>
                </FieldLabel>
              </div>
            ) : mode === "interval" ? (
              <FieldLabel label="Interval (seconds, min 5)">
                <input
                  type="number"
                  min={5}
                  value={intervalSecs}
                  onChange={(e) => setIntervalSecs(Number(e.target.value) || 60)}
                  className={INPUT_CLASS}
                />
              </FieldLabel>
            ) : (
              <FieldLabel label="Delay from now (seconds)">
                <input
                  type="number"
                  min={5}
                  value={delaySecs}
                  onChange={(e) => setDelaySecs(Number(e.target.value) || 60)}
                  className={INPUT_CLASS}
                />
              </FieldLabel>
            )}

            <FieldLabel label="Severity">
              <select
                value={severity}
                onChange={(e) => setSeverity(e.target.value as InboxSeverity)}
                className={SELECT_CLASS}
              >
                {SEVERITIES.map((s) => (
                  <option key={s} value={s}>
                    {s}
                  </option>
                ))}
              </select>
            </FieldLabel>

            <FieldLabel label="Wake-Up Prompt">
              <textarea
                rows={3}
                value={prompt}
                onChange={(e) => setPrompt(e.target.value)}
                placeholder="Check open PRs and summarize blockers…"
                className={INPUT_CLASS}
              />
            </FieldLabel>

            <div className="flex justify-end gap-2">
              <button
                type="button"
                onClick={() => setShowCreate(false)}
                className={BTN_SECONDARY}
              >
                Cancel
              </button>
              <button
                type="button"
                disabled={!prompt.trim() || busy}
                onClick={() => void handleCreate()}
                className={BTN_PRIMARY}
              >
                Create Schedule
              </button>
            </div>
          </div>
        )}

        {loading ? (
          <div className="py-4 text-[0.78125rem] text-[var(--text-muted)]">Loading schedules…</div>
        ) : schedules.length === 0 ? (
          <div className="rounded-lg border border-dashed border-[var(--border-strong)] p-6 text-center text-[0.78125rem] text-[var(--text-muted)]">
            No scheduled wake-ups for this bot.
          </div>
        ) : (
          <div className="space-y-2">
            {schedules.map((s) => (
              <div
                key={s.id}
                className="flex flex-wrap items-start justify-between gap-3 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] p-3"
              >
                <div className="min-w-0 flex-1 space-y-1">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <Clock className="h-3.5 w-3.5 text-[var(--text-muted)]" />
                    <span className="font-medium text-[var(--text-primary)]">
                      {s.label || "Scheduled Wake-Up"}
                    </span>
                    <StatusBadge tone={s.enabled ? "success" : "warning"}>
                      {s.enabled ? "Active" : "Paused"}
                    </StatusBadge>
                    <StatusBadge tone="neutral">{formatScheduleKind(s)}</StatusBadge>
                  </div>
                  <p className="text-[0.78125rem] text-[var(--text-secondary)]">{s.prompt}</p>
                  <div className="flex flex-wrap gap-3 text-[0.6875rem] text-[var(--text-muted)] tabular-nums">
                    <span>Runs: {s.runCount}{s.maxRuns ? ` / ${s.maxRuns}` : ""}</span>
                    {s.nextRunAt && (
                      <span>Next: {new Date(s.nextRunAt).toLocaleString()}</span>
                    )}
                  </div>
                </div>
                <div className="flex shrink-0 items-center gap-1.5">
                  <button
                    type="button"
                    disabled={busy}
                    onClick={() => void handleToggle(s)}
                    className={BTN_SECONDARY}
                  >
                    {s.enabled ? (
                      <>
                        <Pause className="h-3 w-3" />
                        Pause
                      </>
                    ) : (
                      <>
                        <Play className="h-3 w-3" />
                        Resume
                      </>
                    )}
                  </button>
                  <button
                    type="button"
                    disabled={busy}
                    onClick={() =>
                      setPendingCancelTask({
                        id: s.id,
                        label: s.label || s.prompt.slice(0, 60) || "this schedule",
                      })
                    }
                    className={BTN_DANGER}
                    title="Cancel schedule"
                    aria-label="Cancel schedule"
                  >
                    <Trash2 className="h-3 w-3" />
                  </button>
                </div>
              </div>
            ))}
          </div>
        )}
      </SettingsCard>

      <ConfirmDialog
        open={pendingCancelTask !== null}
        title="Cancel schedule?"
        description={
          <>
            Cancel{" "}
            <strong className="text-[var(--text-primary)]">{pendingCancelTask?.label}</strong>? It
            will stop running and be permanently removed.
          </>
        }
        confirmLabel="Cancel Schedule"
        confirmingLabel="Cancelling…"
        onConfirm={handleCancel}
        onCancel={() => setPendingCancelTask(null)}
      />
    </div>
  );
}
