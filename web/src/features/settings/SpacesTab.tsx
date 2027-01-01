import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Check, Copy, Folder, FolderOpen, Monitor, Plus, Trash2 } from "lucide-react";
import type { AgentTarget, ProviderInfo, Space, ThinkingLevel } from "../../api";
import {
  updateSpacePermissions,
  type FullSettings,
} from "../../api/settings";
import { ConfirmDialog } from "../../components";
import { BotAvatar } from "../../components/BotAvatar";
import { useAppStore } from "../../state";
import { confirmDiscard, useReportDirty } from "./dirtyState";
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
  SettingsPageHeader,
  StatusBadge,
  TagListEditor,
  TargetSelector,
  THINKING_LEVELS,
  ToggleSwitch,
} from "./shared";
import { useComputerControlSupported } from "./computerControlSupport";

/** The space fields the form edits, as a comparable string. */
function formFieldsKey(s: Space): string {
  return JSON.stringify([
    s.name,
    s.tags ?? [],
    s.defaultTarget ?? null,
    s.defaultThinkingLevel ?? "",
    s.computerControlEnabled,
    s.computerControlAllowedApps ?? [],
  ]);
}

interface SpacesTabProps {
  settings: FullSettings;
  providers: ProviderInfo[];
  initialSpaceId?: string;
}

export function SpacesTab({ settings, providers, initialSpaceId }: SpacesTabProps) {
  const { api, spaces, botsBySpace, refreshAll } = useAppStore();
  const ccSupported = useComputerControlSupported();

  const [selectedSpaceId, setSelectedSpaceId] = useState<string>(() => {
    if (initialSpaceId && spaces.some((s) => s.id === initialSpaceId)) return initialSpaceId;
    const firstUser = spaces.find((s) => !s.isRoot);
    return firstUser?.id ?? spaces[0]?.id ?? "";
  });

  // Keep selection valid if spaces list changes
  useEffect(() => {
    if (!selectedSpaceId || !spaces.some((s) => s.id === selectedSpaceId)) {
      const firstUser = spaces.find((s) => !s.isRoot);
      setSelectedSpaceId(firstUser?.id ?? spaces[0]?.id ?? "");
    }
  }, [spaces, selectedSpaceId]);

  const selectedSpace = useMemo<Space | undefined>(
    () => spaces.find((s) => s.id === selectedSpaceId),
    [spaces, selectedSpaceId],
  );

  // Create new space inline state
  const [creatingNew, setCreatingNew] = useState(false);
  const [newName, setNewName] = useState("");
  const [newTags, setNewTags] = useState<string[]>([]);
  const [createBusy, setCreateBusy] = useState(false);

  // Scoped form state keyed by spaceId
  const [formSpaceId, setFormSpaceId] = useState<string>("");
  const [name, setName] = useState("");
  const [tags, setTags] = useState<string[]>([]);
  const [defaultTarget, setDefaultTarget] = useState<AgentTarget | undefined>(undefined);
  const [defaultThinking, setDefaultThinking] = useState<ThinkingLevel | "">("");
  const [ccEnabled, setCcEnabled] = useState(false);
  const [ccAllowedApps, setCcAllowedApps] = useState<string[]>([]);

  const [saving, setSaving] = useState(false);
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [copiedPath, setCopiedPath] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [savedMsg, setSavedMsg] = useState<string | null>(null);

  // The space the form was last synced from. The app store refreshes `spaces` (new objects) on
  // every turn/session/bot event, so only overwrite the form when the selected space id changes
  // or when the form still matches what it was last synced from (i.e. no unsaved edits).
  // A layout effect, so the first paint of a newly selected space already shows its values
  // (a passive effect briefly rendered the previous/blank form, e.g. the CC switch as off).
  const syncedSpaceRef = useRef<Space | undefined>(undefined);
  useLayoutEffect(() => {
    if (!selectedSpace) return;
    const prev = syncedSpaceRef.current;
    const sameSpace = prev?.id === selectedSpace.id;
    const formMatchesPrev =
      prev !== undefined &&
      name === prev.name &&
      JSON.stringify(tags) === JSON.stringify(prev.tags ?? []) &&
      JSON.stringify(defaultTarget ?? null) === JSON.stringify(prev.defaultTarget ?? null) &&
      defaultThinking === (prev.defaultThinkingLevel ?? "") &&
      ccEnabled === prev.computerControlEnabled &&
      JSON.stringify(ccAllowedApps) === JSON.stringify(prev.computerControlAllowedApps ?? []);
    syncedSpaceRef.current = selectedSpace;
    if (sameSpace && !formMatchesPrev) return; // keep unsaved edits
    // A refresh that didn't touch the form's fields: skip the setters (new array/object refs
    // would force a synchronous re-render before paint on every store event).
    if (sameSpace && prev && formFieldsKey(prev) ===formFieldsKey(selectedSpace)) return;
    setFormSpaceId(selectedSpace.id);
    setName(selectedSpace.name);
    setTags(selectedSpace.tags ?? []);
    setDefaultTarget(selectedSpace.defaultTarget);
    setDefaultThinking(selectedSpace.defaultThinkingLevel ?? "");
    setCcEnabled(selectedSpace.computerControlEnabled);
    setCcAllowedApps(selectedSpace.computerControlAllowedApps ?? []);
    if (!sameSpace) {
      setConfirmDelete(false);
    }
    // Form values are read here, not tracked: only a new `selectedSpace` should trigger a sync.
  }, [selectedSpace]);

  const dirty = useMemo(() => {
    if (!selectedSpace || formSpaceId !== selectedSpace.id) return false;
    return (
      name.trim() !== selectedSpace.name ||
      JSON.stringify(tags) !== JSON.stringify(selectedSpace.tags ?? []) ||
      JSON.stringify(defaultTarget ?? null) !== JSON.stringify(selectedSpace.defaultTarget ?? null) ||
      (defaultThinking || undefined) !== (selectedSpace.defaultThinkingLevel || undefined) ||
      ccEnabled !== selectedSpace.computerControlEnabled ||
      JSON.stringify(ccAllowedApps) !== JSON.stringify(selectedSpace.computerControlAllowedApps ?? [])
    );
  }, [selectedSpace, formSpaceId, name, tags, defaultTarget, defaultThinking, ccEnabled, ccAllowedApps]);
  useReportDirty(dirty);

  const handleRevert = () => {
    if (!selectedSpace) return;
    setName(selectedSpace.name);
    setTags(selectedSpace.tags ?? []);
    setDefaultTarget(selectedSpace.defaultTarget);
    setDefaultThinking(selectedSpace.defaultThinkingLevel ?? "");
    setCcEnabled(selectedSpace.computerControlEnabled);
    setCcAllowedApps(selectedSpace.computerControlAllowedApps ?? []);
    setError(null);
    setSavedMsg(null);
  };

  const handleSave = async () => {
    if (!selectedSpace || saving) return;
    const targetSpaceId = selectedSpace.id;
    if (!selectedSpace.isRoot && !name.trim()) {
      setError("Space name cannot be empty.");
      return;
    }
    setSaving(true);
    setError(null);
    setSavedMsg(null);
    try {
      await api.updateSpace(targetSpaceId, {
        ...(selectedSpace.isRoot ? {} : { name: name.trim() }),
        tags,
        ...(defaultTarget ? { defaultTarget } : { clearDefaultTarget: true }),
        ...(defaultThinking
          ? { defaultThinkingLevel: defaultThinking }
          : { clearDefaultThinking: true }),
      });
      await updateSpacePermissions(api, targetSpaceId, {
        computerControlEnabled: ccEnabled,
        computerControlAllowedApps: ccAllowedApps,
      });
      await refreshAll();
      setSavedMsg(`Saved settings for "${selectedSpace.isRoot ? selectedSpace.name : name.trim()}".`);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to save space settings.");
    } finally {
      setSaving(false);
    }
  };

  const handleCreate = async () => {
    if (!newName.trim() || createBusy) return;
    setCreateBusy(true);
    setError(null);
    try {
      const created = await api.createSpace({
        name: newName.trim(),
        tags: newTags.length > 0 ? newTags : undefined,
      });
      await refreshAll();
      setCreatingNew(false);
      setNewName("");
      setNewTags([]);
      setSelectedSpaceId(created.id);
      setSavedMsg(`Created space "${created.name}".`);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to create space.");
    } finally {
      setCreateBusy(false);
    }
  };

  const handleDelete = async () => {
    if (!selectedSpace || selectedSpace.isRoot) return;
    setError(null);
    await api.deleteSpace(selectedSpace.id);
    await refreshAll();
    setConfirmDelete(false);
    setSavedMsg(`Deleted space "${selectedSpace.name}".`);
  };

  const handleCopyPath = async () => {
    if (!selectedSpace) return;
    try {
      await navigator.clipboard.writeText(selectedSpace.workspaceDir);
      setCopiedPath(true);
      setTimeout(() => setCopiedPath(false), 1800);
    } catch {
      // ignore clipboard errors
    }
  };

  const handleSelectSpace = (nextId: string) => {
    if (nextId === selectedSpaceId || !confirmDiscard(dirty)) return;
    setSelectedSpaceId(nextId);
    setConfirmDelete(false);
    setError(null);
    setSavedMsg(null);
  };

  return (
    <div className="flex h-full min-h-0 w-full flex-1 flex-col md:flex-row">
      {/* Desktop/tablet Space list sidebar */}
      <aside className="hidden min-h-0 w-[14.5rem] shrink-0 flex-col border-r border-[var(--border-subtle)] bg-[var(--bg-rail-space)] md:flex">
        <div className="flex shrink-0 flex-col gap-2.5 border-b border-[var(--border-subtle)] px-3 py-3">
          <div className="flex items-center justify-between gap-2">
            <span className="text-[0.65625rem] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
              Spaces
            </span>
            <span className="rounded-full bg-[var(--bg-surface)] px-1.5 py-0.5 text-[0.625rem] font-semibold tabular-nums text-[var(--text-muted)]">
              {spaces.length}
            </span>
          </div>
          <button
            type="button"
            onClick={() => setCreatingNew((v) => !v)}
            className={`${BTN_PRIMARY} w-full justify-center`}
          >
            <Plus className="h-3.5 w-3.5" />
            New Space
          </button>
        </div>

        <nav
          aria-label="Spaces"
          className="flex min-h-0 flex-1 flex-col gap-0.5 overflow-y-auto px-2 py-2.5"
        >
          {spaces.map((s) => {
            const active = s.id === selectedSpaceId;
            const bot = botsBySpace[s.id];
            return (
              <button
                key={s.id}
                type="button"
                aria-current={active ? "true" : undefined}
                onClick={() => handleSelectSpace(s.id)}
                className={`flex w-full cursor-pointer items-center gap-2 rounded-md border px-2.5 py-1.5 text-left text-[0.8125rem] transition-colors ${
                  active
                    ? "border-[var(--accent)]/30 bg-[var(--accent-soft)] font-medium text-[var(--text-primary)]"
                    : "border-transparent text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                }`}
              >
                {bot ? (
                  <BotAvatar bot={bot} fallbackLabel={s.name} size={20} />
                ) : (
                  <Folder
                    className={`h-3.5 w-3.5 shrink-0 ${
                      active ? "text-[var(--accent-text)]" : "text-[var(--text-muted)]"
                    }`}
                  />
                )}
                <span className="min-w-0 flex-1 truncate">{s.name}</span>
                {s.isRoot && (
                  <span className="shrink-0 rounded bg-[var(--bg-active)] px-1.5 py-0.5 text-[0.625rem] font-semibold text-[var(--text-muted)]">
                    HQ
                  </span>
                )}
              </button>
            );
          })}
          {spaces.length === 0 && (
            <div className="px-2.5 py-2 text-[0.75rem] text-[var(--text-muted)]">
              No spaces yet.
            </div>
          )}
        </nav>
      </aside>

      {/* Mobile compact space selector */}
      <div className="flex shrink-0 items-center gap-2 border-b border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-4 py-2.5 md:hidden">
        <select
          aria-label="Select space"
          value={selectedSpaceId}
          onChange={(e) => handleSelectSpace(e.target.value)}
          disabled={spaces.length === 0}
          className="min-w-0 flex-1 rounded-lg border border-[var(--border-strong)] bg-[var(--bg-input)] px-2.5 py-1.5 text-[0.8125rem] text-[var(--text-primary)]"
        >
          {spaces.map((s) => (
            <option key={s.id} value={s.id}>
              {s.isRoot ? `${s.name} (HQ)` : s.name}
            </option>
          ))}
        </select>
        <button
          type="button"
          onClick={() => setCreatingNew((v) => !v)}
          className={`${BTN_PRIMARY} shrink-0`}
        >
          <Plus className="h-3.5 w-3.5" />
          New Space
        </button>
      </div>

      {/* Right pane: selected space settings, left-aligned */}
      <div className="min-h-0 flex-1 overflow-y-auto">
        <div
          data-testid="spaces-content-container"
          className="flex w-full max-w-[47.5rem] flex-col gap-5 px-5 py-6 md:px-8"
        >
          <SettingsPageHeader
            title={selectedSpace ? selectedSpace.name : "Spaces"}
            description="Manage workspaces, default runtimes, tags, and Computer Control permissions."
          />

          {error && <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />}
          {savedMsg && (
            <InlineBanner tone="success" message={savedMsg} onDismiss={() => setSavedMsg(null)} />
          )}

          {creatingNew && (
            <SettingsCard
              title="Create Space"
              description="Spaces isolate sessions, issues, workspace files, and maintainer bots."
            >
              <div className="space-y-3">
                <FieldLabel label="Space Name" htmlFor="new-space-name">
                  <input
                    id="new-space-name"
                    type="text"
                    value={newName}
                    onChange={(e) => setNewName(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === "Enter") {
                        e.preventDefault();
                        void handleCreate();
                      }
                    }}
                    placeholder="e.g. Backend, iOS App, Research"
                    className={INPUT_CLASS}
                  />
                </FieldLabel>
                <FieldLabel label="Tags (optional)">
                  <TagListEditor
                    items={newTags}
                    onChange={setNewTags}
                    placeholder="Add a tag…"
                    emptyText="No tags yet."
                  />
                </FieldLabel>
                <div className="flex justify-end gap-2 pt-1">
                  <button
                    type="button"
                    onClick={() => setCreatingNew(false)}
                    className={BTN_SECONDARY}
                  >
                    Cancel
                  </button>
                  <button
                    type="button"
                    disabled={!newName.trim() || createBusy}
                    onClick={() => void handleCreate()}
                    className={BTN_PRIMARY}
                  >
                    {createBusy ? "Creating…" : "Create Space"}
                  </button>
                </div>
              </div>
            </SettingsCard>
          )}

          {selectedSpace ? (
        <div key={selectedSpace.id} className="space-y-4">
          <SettingsCard
            title="Space Profile"
            badge={
              selectedSpace.isRoot ? <StatusBadge tone="accent">Root Space</StatusBadge> : undefined
            }
          >
            <div className="space-y-4">
              <FieldLabel
                label="Name"
                hint={selectedSpace.isRoot ? "Root space cannot be renamed" : undefined}
                htmlFor="space-name-input"
              >
                <input
                  id="space-name-input"
                  type="text"
                  value={name}
                  disabled={Boolean(selectedSpace.isRoot)}
                  onChange={(e) => setName(e.target.value)}
                  className={INPUT_CLASS}
                />
              </FieldLabel>

              <FieldLabel label="Workspace Directory" hint="Read-only folder shared by sessions in this space">
                <div className="flex items-center gap-2">
                  <div className="flex min-w-0 flex-1 items-center gap-2 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-3 py-1.5 text-[0.78125rem] font-mono text-[var(--text-secondary)]">
                    <FolderOpen className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
                    <span className="truncate">{selectedSpace.workspaceDir}</span>
                  </div>
                  <button
                    type="button"
                    onClick={() => void handleCopyPath()}
                    className={BTN_SECONDARY}
                    title="Copy workspace path"
                  >
                    {copiedPath ? (
                      <>
                        <Check className="h-3.5 w-3.5 text-[var(--status-running)]" />
                        Copied
                      </>
                    ) : (
                      <>
                        <Copy className="h-3.5 w-3.5" />
                        Copy
                      </>
                    )}
                  </button>
                </div>
              </FieldLabel>

              <FieldLabel label="Tags">
                <TagListEditor
                  items={tags}
                  onChange={setTags}
                  placeholder="Add tag (e.g. rust, frontend, prod)…"
                  emptyText="No tags assigned."
                />
              </FieldLabel>
            </div>
          </SettingsCard>

          <SettingsCard
            title="Default Runtime & Thinking"
            description="Overrides the global default for new coding sessions and bots in this space."
          >
            <div className="space-y-4">
              <TargetSelector
                value={defaultTarget}
                onChange={setDefaultTarget}
                providers={providers}
                externalAgents={settings.externalAgents}
                allowInherit={true}
                inheritLabel="Follow global default"
                idPrefix={`space-${selectedSpace.id}`}
              />
              <FieldLabel label="Default Thinking Level" htmlFor={`space-thinking-${selectedSpace.id}`}>
                <select
                  id={`space-thinking-${selectedSpace.id}`}
                  value={defaultThinking}
                  onChange={(e) => setDefaultThinking(e.target.value as ThinkingLevel | "")}
                  className={SELECT_CLASS}
                >
                  <option value="">Follow global default ({settings.thinkingLevel})</option>
                  {THINKING_LEVELS.map((lvl) => (
                    <option key={lvl} value={lvl}>
                      {lvl}
                    </option>
                  ))}
                </select>
              </FieldLabel>
            </div>
          </SettingsCard>

          {(ccSupported || selectedSpace.computerControlEnabled) && (
          <SettingsCard
            title="Computer Control"
            description="Allow coding sessions in this space to inspect and interact with desktop windows."
            badge={
              ccEnabled ? (
                <StatusBadge tone="warning">Enabled</StatusBadge>
              ) : (
                <StatusBadge tone="neutral">Disabled</StatusBadge>
              )
            }
          >
            <div className="space-y-4">
              <div className="flex items-start justify-between gap-4">
                <div className="space-y-1">
                  <div className="flex items-center gap-1.5 text-[0.8125rem] font-medium text-[var(--text-primary)]">
                    <Monitor className="h-3.5 w-3.5 text-[var(--text-muted)]" />
                    Enable Computer Control
                  </div>
                  <p className="text-[0.75rem] text-[var(--text-secondary)]">
                    Note: Applies to <strong>coding sessions</strong> in this space (does not grant
                    desktop control to background maintainer bots).
                  </p>
                </div>
                <ToggleSwitch
                  id={`space-cc-${selectedSpace.id}`}
                  checked={ccEnabled}
                  onChange={setCcEnabled}
                  ariaLabel="Enable Computer Control for coding sessions"
                />
              </div>

              {ccEnabled && (
                <FieldLabel
                  label="Allowed Apps"
                  hint="Optional allowlist (leave empty to allow all non-blocked apps)"
                >
                  <TagListEditor
                    items={ccAllowedApps}
                    onChange={setCcAllowedApps}
                    placeholder="e.g. Safari, Simulator, Terminal…"
                    emptyText="All non-blocked apps permitted."
                  />
                </FieldLabel>
              )}
            </div>
          </SettingsCard>
          )}

          <SaveBar
            dirty={dirty}
            saving={saving}
            onSave={() => void handleSave()}
            onRevert={handleRevert}
          />

          {!selectedSpace.isRoot && (
            <SettingsCard
              title="Danger Zone"
              description="Deleting a space permanently removes its sessions, issues, and maintainer bot."
            >
              <button
                type="button"
                onClick={() => setConfirmDelete(true)}
                className={BTN_DANGER}
              >
                <Trash2 className="h-3.5 w-3.5" />
                Delete Space “{selectedSpace.name}”
              </button>
            </SettingsCard>
          )}
        </div>
      ) : (
        <div className="rounded-xl border border-dashed border-[var(--border-strong)] p-8 text-center text-[0.8125rem] text-[var(--text-muted)]">
          No spaces found. Create your first space above.
        </div>
      )}
        </div>
      </div>

      <ConfirmDialog
        open={confirmDelete && Boolean(selectedSpace && !selectedSpace.isRoot)}
        title="Delete space?"
        description={
          <>
            This will permanently delete{" "}
            <strong className="text-[var(--text-primary)]">{selectedSpace?.name}</strong> and all of
            its sessions, issues, and maintainer bot. This cannot be undone.
          </>
        }
        confirmLabel="Delete Space"
        confirmingLabel="Deleting…"
        onConfirm={handleDelete}
        onCancel={() => setConfirmDelete(false)}
      />
    </div>
  );
}
