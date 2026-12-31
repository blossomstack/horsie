import {
  Archive,
  Bot as BotIcon,
  Check,
  ChevronDown,
  Cpu,
  GitFork,
  Minimize2,
  MoreHorizontal,
  PanelRight,
  Pencil,
  Shield,
  Trash2,
  X,
} from "lucide-react";
import { useEffect, useRef, useState } from "react";
import type {
  AgentTarget,
  Bot,
  PermissionMode,
  ProviderInfo,
  Session,
  SessionUsageSummary,
  ThinkingLevel,
} from "../../api";
import type { RuntimeProbeInfo } from "../../api/chat";
import { BotAvatar, ViewHeader, ViewTitle } from "../../components";
import { formatTargetLabel, formatTokenCount } from "./state";
import type { ChatMode } from "./types";

interface SessionHeaderProps {
  mode: ChatMode;
  session: Session | null;
  bot?: Bot;
  title: string;
  isRunning: boolean;
  usage: SessionUsageSummary | null;
  providers: ProviderInfo[];
  externalRuntimes: RuntimeProbeInfo[];
  thinkingLevel: ThinkingLevel;
  permissionMode: PermissionMode;
  subagentCount: number;
  runningSubagentCount: number;
  inspectorOpen: boolean;
  onToggleInspector: () => void;
  onRenameTitle: (nextTitle: string) => Promise<void>;
  onChangeTarget: (target: AgentTarget) => Promise<void>;
  onChangeThinking: (level: ThinkingLevel) => Promise<void>;
  onChangePermissionMode: (mode: PermissionMode) => Promise<void>;
  onFork: () => Promise<void>;
  onCompact: () => Promise<void>;
  onArchive: () => Promise<void>;
  onDelete: () => Promise<void>;
}

const THINKING_LEVELS: ThinkingLevel[] = ["Off", "Low", "Medium", "High"];
const PERMISSION_MODES: Array<{ id: PermissionMode; label: string; hint: string }> = [
  { id: "Ask", label: "Ask", hint: "Confirm sensitive tools" },
  { id: "Auto", label: "Auto", hint: "Policy classifier decides" },
  { id: "Plan", label: "Plan", hint: "Read-only planning mode" },
  { id: "FullAuto", label: "Full Auto", hint: "Allow all tools automatically" },
];

export function SessionHeader({
  mode,
  session,
  bot,
  title,
  isRunning,
  usage,
  providers,
  externalRuntimes,
  thinkingLevel,
  permissionMode,
  subagentCount,
  runningSubagentCount,
  inspectorOpen,
  onToggleInspector,
  onRenameTitle,
  onChangeTarget,
  onChangeThinking,
  onChangePermissionMode,
  onFork,
  onCompact,
  onArchive,
  onDelete,
}: SessionHeaderProps) {
  const [editingTitle, setEditingTitle] = useState(false);
  const [titleInput, setTitleInput] = useState(title);
  const [modelOpen, setModelOpen] = useState(false);
  const [permOpen, setPermOpen] = useState(false);
  const [menuOpen, setMenuOpen] = useState(false);
  const [confirmDeleteOpen, setConfirmDeleteOpen] = useState(false);
  const [busyAction, setBusyAction] = useState<string | null>(null);

  const modelPopoverRef = useRef<HTMLDivElement | null>(null);
  const permPopoverRef = useRef<HTMLDivElement | null>(null);
  const menuPopoverRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    setTitleInput(title);
    setEditingTitle(false);
  }, [title, session?.id]);

  // Close popovers on outside click or Escape
  useEffect(() => {
    if (!modelOpen && !permOpen && !menuOpen) return;
    const onPointerDown = (e: MouseEvent) => {
      const target = e.target as Node;
      if (modelOpen && modelPopoverRef.current && !modelPopoverRef.current.contains(target)) {
        setModelOpen(false);
      }
      if (permOpen && permPopoverRef.current && !permPopoverRef.current.contains(target)) {
        setPermOpen(false);
      }
      if (menuOpen && menuPopoverRef.current && !menuPopoverRef.current.contains(target)) {
        setMenuOpen(false);
      }
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setModelOpen(false);
        setPermOpen(false);
        setMenuOpen(false);
      }
    };
    window.addEventListener("mousedown", onPointerDown);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("mousedown", onPointerDown);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [modelOpen, permOpen, menuOpen]);

  const canEditTitle = mode === "session" && Boolean(session);
  const isCodingSession = mode === "session" && Boolean(session);

  const saveTitle = async () => {
    const trimmed = titleInput.trim();
    setEditingTitle(false);
    if (!trimmed || trimmed === title) {
      setTitleInput(title);
      return;
    }
    try {
      await onRenameTitle(trimmed);
    } catch {
      setTitleInput(title);
    }
  };

  const currentTarget = session?.target ?? bot?.target;
  const targetLabel = formatTargetLabel(currentTarget, session?.modelId);

  const runMenuAction = async (key: string, fn: () => Promise<void>) => {
    setBusyAction(key);
    try {
      await fn();
      setMenuOpen(false);
      setConfirmDeleteOpen(false);
    } finally {
      setBusyAction(null);
    }
  };

  const contextPct =
    usage && usage.contextWindow && usage.contextWindow > 0
      ? Math.min(100, Math.round((usage.contextUsed / usage.contextWindow) * 100))
      : null;

  return (
    <>
      <ViewHeader
        title={
          <div className="flex min-w-0 items-center gap-2">
            {bot && (
              <span className="hidden shrink-0 @xl:inline-flex">
                <BotAvatar bot={bot} size={20} />
              </span>
            )}
            {editingTitle ? (
              <div className="flex min-w-0 items-center gap-1">
                <input
                  type="text"
                  value={titleInput}
                  autoFocus
                  onChange={(e) => setTitleInput(e.target.value)}
                  onBlur={() => void saveTitle()}
                  onKeyDown={(e) => {
                    if (e.key === "Enter") {
                      e.preventDefault();
                      void saveTitle();
                    } else if (e.key === "Escape") {
                      setTitleInput(title);
                      setEditingTitle(false);
                    }
                  }}
                  aria-label="Session title"
                  className="w-56 max-w-full rounded-md border border-[var(--accent)] bg-[var(--bg-input)] px-2 py-0.5 text-[0.84375rem] font-semibold text-[var(--text-primary)]"
                />
              </div>
            ) : (
              <div className="flex min-w-0 items-center gap-1.5">
                <ViewTitle title={title}>{title}</ViewTitle>
                {canEditTitle && (
                  <button
                    type="button"
                    onClick={() => setEditingTitle(true)}
                    className="inline-flex h-6 w-6 shrink-0 items-center justify-center rounded-md text-[var(--text-muted)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                    title="Rename session"
                    aria-label="Rename session"
                  >
                    <Pencil className="h-3 w-3" />
                  </button>
                )}
                {isRunning && (
                  <span
                    title="Running"
                    className="inline-flex shrink-0 items-center gap-1.5 rounded-full bg-[var(--status-running)]/12 px-2 py-0.5 text-[0.6875rem] font-medium text-[var(--status-running)]"
                  >
                    <span className="h-1.5 w-1.5 rounded-full bg-[var(--status-running)] animate-pulse-dot" />
                    <span className="hidden @xl:inline">Running</span>
                  </span>
                )}
              </div>
            )}
          </div>
        }
        actions={
        <>
          {/* Context usage pill */}
          {usage && usage.contextUsed > 0 && (
            <div
              className="hidden items-center gap-1.5 rounded-md border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-2 py-1 text-[0.6875rem] tabular-nums text-[var(--text-muted)] @4xl:inline-flex"
              title={`Context used: ${usage.contextUsed.toLocaleString()} tokens${
                usage.contextWindow ? ` / ${usage.contextWindow.toLocaleString()}` : ""
              }`}
            >
              <span>
                {formatTokenCount(usage.contextUsed)}
                {usage.contextWindow ? ` / ${formatTokenCount(usage.contextWindow)}` : ""}
              </span>
              {contextPct != null && (
                <span
                  className={`font-medium ${
                    contextPct >= 85
                      ? "text-[var(--status-warning)]"
                      : "text-[var(--text-secondary)]"
                  }`}
                >
                  {contextPct}%
                </span>
              )}
            </div>
          )}

          {/* Runtime / Model / Thinking selector */}
          {/* In a narrow bar the popover anchors to the whole title bar (the header is the positioned
              ancestor) so it stays on screen; from @xl it hangs off the button. */}
          <div className="@xl:relative" ref={modelPopoverRef}>
            <button
              type="button"
              onClick={() => {
                setModelOpen((v) => !v);
                setPermOpen(false);
                setMenuOpen(false);
              }}
              className="inline-flex h-7 max-w-[12rem] items-center gap-1.5 rounded-md border border-[var(--border-subtle)] bg-[var(--bg-canvas)] px-2 text-[0.75rem] text-[var(--text-secondary)] transition-colors hover:border-[var(--border-strong)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
              aria-label="Select model and thinking level"
              title={targetLabel}
              aria-expanded={modelOpen}
            >
              <Cpu className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
              <span className="hidden truncate font-medium @2xl:inline">{targetLabel}</span>
              <ChevronDown className="h-3 w-3 shrink-0 opacity-60" />
            </button>

            {modelOpen && (
              <div
                data-testid="model-popover"
                className="absolute top-full right-2 z-40 mt-1 w-72 max-w-[calc(100vw-1rem)] overflow-hidden @xl:top-9 @xl:right-0 @xl:mt-0 rounded-xl border border-[var(--border-strong)] bg-[var(--bg-surface-elevated)] shadow-[var(--shadow-lg)]">
                {/* Thinking level */}
                <div className="border-b border-[var(--border-subtle)] p-2.5">
                  <div className="mb-1.5 text-[0.65625rem] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
                    Thinking Level
                  </div>
                  <div className="grid grid-cols-4 gap-1">
                    {THINKING_LEVELS.map((lvl) => {
                      const active = thinkingLevel === lvl;
                      return (
                        <button
                          key={lvl}
                          type="button"
                          onClick={() => void onChangeThinking(lvl)}
                          className={`rounded-md py-1 text-[0.71875rem] font-medium transition-colors ${
                            active
                              ? "bg-[var(--accent)] text-white"
                              : "bg-[var(--bg-rail-space)] text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                          }`}
                        >
                          {lvl}
                        </button>
                      );
                    })}
                  </div>
                </div>

                {/* External runtimes + Native providers */}
                <div className="max-h-72 overflow-y-auto p-2">
                  {/* External CLI runtimes */}
                  <div className="mb-1 px-1.5 text-[0.65625rem] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
                    Agent Runtimes
                  </div>
                  {(
                    [
                      { id: "claude_code", type: "ClaudeCode" as const, label: "Claude Code" },
                      { id: "pi", type: "Pi" as const, label: "Pi" },
                      { id: "agy", type: "Agy" as const, label: "Agy" },
                    ] as const
                  ).map((rt) => {
                    const probe = externalRuntimes.find((r) => r.runtimeId === rt.id);
                    const models = probe?.discoveredModels ?? [];
                    const isSelectedRuntime = currentTarget?.type === rt.type;

                    return (
                      <div key={rt.id} className="mb-1">
                        <button
                          type="button"
                          onClick={() => {
                            void onChangeTarget({
                              type: rt.type,
                              value: { model: probe?.defaultModel },
                            });
                            setModelOpen(false);
                          }}
                          className={`flex w-full items-center justify-between rounded-md px-2 py-1.5 text-left text-[0.75rem] transition-colors ${
                            isSelectedRuntime && !currentTarget.value.model
                              ? "bg-[var(--accent-soft)] font-medium text-[var(--accent-text)]"
                              : "text-[var(--text-primary)] hover:bg-[var(--bg-hover)]"
                          }`}
                        >
                          <span>{rt.label}</span>
                          {probe && !probe.available && (
                            <span className="text-[0.65625rem] text-[var(--text-muted)]">
                              not found
                            </span>
                          )}
                          {isSelectedRuntime && <Check className="h-3.5 w-3.5 text-[var(--accent)]" />}
                        </button>
                        {models.length > 0 && (
                          <div className="ml-3 mt-0.5 space-y-0.5 border-l border-[var(--border-subtle)] pl-2">
                            {models.slice(0, 6).map((m) => {
                              const selected =
                                currentTarget?.type === rt.type &&
                                currentTarget.value.model === m;
                              return (
                                <button
                                  key={m}
                                  type="button"
                                  onClick={() => {
                                    void onChangeTarget({
                                      type: rt.type,
                                      value: { model: m },
                                    });
                                    setModelOpen(false);
                                  }}
                                  className={`flex w-full items-center justify-between rounded px-2 py-1 text-left text-[0.71875rem] transition-colors ${
                                    selected
                                      ? "bg-[var(--accent-soft)] font-medium text-[var(--accent-text)]"
                                      : "text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                                  }`}
                                >
                                  <span className="truncate">{m}</span>
                                  {selected && <Check className="h-3 w-3 shrink-0" />}
                                </button>
                              );
                            })}
                          </div>
                        )}
                      </div>
                    );
                  })}

                  {/* Native providers */}
                  {providers.length > 0 && (
                    <>
                      <div className="mb-1 mt-2.5 px-1.5 text-[0.65625rem] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
                        Native Providers
                      </div>
                      {providers.map((prov) => (
                        <div key={prov.id} className="mb-1.5">
                          <div className="px-2 py-0.5 text-[0.6875rem] font-medium text-[var(--text-muted)]">
                            {prov.name}
                          </div>
                          {prov.models.map((m) => {
                            const selected =
                              currentTarget?.type === "Native" &&
                              currentTarget.value.providerId === prov.id &&
                              currentTarget.value.modelId === m.id;
                            return (
                              <button
                                key={`${prov.id}:${m.id}`}
                                type="button"
                                onClick={() => {
                                  void onChangeTarget({
                                    type: "Native",
                                    value: { providerId: prov.id, modelId: m.id },
                                  });
                                  setModelOpen(false);
                                }}
                                className={`flex w-full items-center justify-between rounded-md px-2 py-1 text-left text-[0.75rem] transition-colors ${
                                  selected
                                    ? "bg-[var(--accent-soft)] font-medium text-[var(--accent-text)]"
                                    : "text-[var(--text-primary)] hover:bg-[var(--bg-hover)]"
                                }`}
                              >
                                <span className="truncate">{m.name || m.id}</span>
                                {selected && <Check className="h-3.5 w-3.5 shrink-0" />}
                              </button>
                            );
                          })}
                        </div>
                      ))}
                    </>
                  )}
                </div>
              </div>
            )}
          </div>

          {/* Permission mode selector */}
          <div className="relative hidden @2xl:block" ref={permPopoverRef}>
            <button
              type="button"
              onClick={() => {
                setPermOpen((v) => !v);
                setModelOpen(false);
                setMenuOpen(false);
              }}
              className="inline-flex h-7 items-center gap-1 rounded-md border border-[var(--border-subtle)] bg-[var(--bg-canvas)] px-2 text-[0.75rem] text-[var(--text-secondary)] transition-colors hover:border-[var(--border-strong)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
              aria-label="Permission mode"
              aria-expanded={permOpen}
            >
              <Shield className="h-3.5 w-3.5 text-[var(--text-muted)]" />
              <span className="font-medium">
                {PERMISSION_MODES.find((p) => p.id === permissionMode)?.label ?? permissionMode}
              </span>
            </button>

            {permOpen && (
              <div className="absolute right-0 top-9 z-40 w-56 overflow-hidden rounded-xl border border-[var(--border-strong)] bg-[var(--bg-surface-elevated)] p-1.5 shadow-[var(--shadow-lg)]">
                {PERMISSION_MODES.map((pm) => {
                  const active = permissionMode === pm.id;
                  return (
                    <button
                      key={pm.id}
                      type="button"
                      onClick={() => {
                        void onChangePermissionMode(pm.id);
                        setPermOpen(false);
                      }}
                      className={`flex w-full items-start justify-between rounded-lg px-2.5 py-1.5 text-left transition-colors ${
                        active
                          ? "bg-[var(--accent-soft)] text-[var(--accent-text)]"
                          : "text-[var(--text-primary)] hover:bg-[var(--bg-hover)]"
                      }`}
                    >
                      <div>
                        <div className="text-[0.78125rem] font-medium">{pm.label}</div>
                        <div className="text-[0.6875rem] text-[var(--text-muted)]">{pm.hint}</div>
                      </div>
                      {active && <Check className="mt-0.5 h-3.5 w-3.5 shrink-0" />}
                    </button>
                  );
                })}
              </div>
            )}
          </div>

          {/* Subagent Inspector toggle (Cmd+Shift+B) */}
          <button
            type="button"
            onClick={onToggleInspector}
            className={`inline-flex h-7 items-center gap-1.5 rounded-md border px-2 text-[0.75rem] transition-colors ${
              inspectorOpen
                ? "border-[var(--accent)]/40 bg-[var(--accent-soft)] text-[var(--accent-text)]"
                : "border-[var(--border-subtle)] bg-[var(--bg-canvas)] text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
            }`}
            title="Toggle Subagent Inspector (⌘⇧B)"
            aria-label="Toggle Subagent Inspector"
            aria-pressed={inspectorOpen}
          >
            {runningSubagentCount > 0 ? (
              <BotIcon className="h-3.5 w-3.5 animate-pulse text-[var(--accent)]" />
            ) : (
              <PanelRight className="h-3.5 w-3.5" />
            )}
            {subagentCount > 0 && (
              <span className="tabular-nums font-medium">{subagentCount}</span>
            )}
          </button>

          {/* Session actions overflow menu. Without a session it only carries the permission
              modes, which it needs to do only when the title bar hides their selector. */}
          <div className={`@xl:relative ${session ? "" : "@2xl:hidden"}`} ref={menuPopoverRef}>
            <button
              type="button"
              onClick={() => {
                setMenuOpen((v) => !v);
                setModelOpen(false);
                setPermOpen(false);
              }}
              className="inline-flex h-7 w-7 items-center justify-center rounded-md border border-[var(--border-subtle)] bg-[var(--bg-canvas)] text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
              aria-label="Session actions"
              aria-expanded={menuOpen}
            >
              <MoreHorizontal className="h-4 w-4" />
            </button>

            {menuOpen && (
              <div className="absolute top-full right-2 z-40 mt-1 w-48 overflow-hidden @xl:top-9 @xl:right-0 @xl:mt-0 rounded-xl border border-[var(--border-strong)] bg-[var(--bg-surface-elevated)] p-1 shadow-[var(--shadow-lg)]">
                {session && (
                  <>
                    <button
                      type="button"
                      disabled={Boolean(busyAction)}
                      onClick={() => void runMenuAction("fork", onFork)}
                      className="flex w-full items-center gap-2 rounded-lg px-2.5 py-1.5 text-left text-[0.78125rem] text-[var(--text-primary)] transition-colors hover:bg-[var(--bg-hover)] disabled:opacity-50"
                    >
                      <GitFork className="h-3.5 w-3.5 text-[var(--text-muted)]" />
                      <span>Fork session</span>
                    </button>
                    <button
                      type="button"
                      disabled={Boolean(busyAction)}
                      onClick={() => void runMenuAction("compact", onCompact)}
                      className="flex w-full items-center gap-2 rounded-lg px-2.5 py-1.5 text-left text-[0.78125rem] text-[var(--text-primary)] transition-colors hover:bg-[var(--bg-hover)] disabled:opacity-50"
                    >
                      <Minimize2 className="h-3.5 w-3.5 text-[var(--text-muted)]" />
                      <span>Compact history</span>
                    </button>
                  </>
                )}
                {/* The permission selector is hidden in a narrow title bar; offer it here instead. */}
                <div className="@2xl:hidden" role="group" aria-label="Permission mode (menu)">
                  {session && <div className="my-1 border-t border-[var(--border-subtle)]" />}
                  <div className="px-2.5 pt-1 pb-0.5 text-[0.65625rem] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
                    Permission mode
                  </div>
                  {PERMISSION_MODES.map((pm) => (
                    <button
                      key={pm.id}
                      type="button"
                      onClick={() => {
                        void onChangePermissionMode(pm.id);
                        setMenuOpen(false);
                      }}
                      aria-pressed={permissionMode === pm.id}
                      className="flex w-full items-center justify-between gap-2 rounded-lg px-2.5 py-1.5 text-left text-[0.78125rem] text-[var(--text-primary)] transition-colors hover:bg-[var(--bg-hover)]"
                    >
                      <span className="flex items-center gap-2">
                        <Shield className="h-3.5 w-3.5 text-[var(--text-muted)]" />
                        {pm.label}
                      </span>
                      {permissionMode === pm.id && <Check className="h-3.5 w-3.5 text-[var(--accent)]" />}
                    </button>
                  ))}
                </div>
                {isCodingSession && (
                  <>
                    <div className="my-1 border-t border-[var(--border-subtle)]" />
                    <button
                      type="button"
                      disabled={Boolean(busyAction)}
                      onClick={() => void runMenuAction("archive", onArchive)}
                      className="flex w-full items-center gap-2 rounded-lg px-2.5 py-1.5 text-left text-[0.78125rem] text-[var(--text-primary)] transition-colors hover:bg-[var(--bg-hover)] disabled:opacity-50"
                    >
                      <Archive className="h-3.5 w-3.5 text-[var(--text-muted)]" />
                      <span>Archive session</span>
                    </button>
                    <button
                      type="button"
                      disabled={Boolean(busyAction)}
                      onClick={() => {
                        setMenuOpen(false);
                        setConfirmDeleteOpen(true);
                      }}
                      className="flex w-full items-center gap-2 rounded-lg px-2.5 py-1.5 text-left text-[0.78125rem] text-[var(--status-danger-text)] transition-colors hover:bg-[var(--status-danger-bg)] disabled:opacity-50"
                    >
                      <Trash2 className="h-3.5 w-3.5" />
                      <span>Delete session…</span>
                    </button>
                  </>
                )}
              </div>
            )}
          </div>
        </>
        }
      />

      {/* Delete Confirmation Modal */}
      {confirmDeleteOpen && (
        <div
          role="dialog"
          aria-modal="true"
          aria-label="Delete session confirmation"
          onClick={() => setConfirmDeleteOpen(false)}
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-xs"
        >
          <div
            onClick={(e) => e.stopPropagation()}
            className="w-full max-w-sm rounded-xl border border-[var(--border-strong)] bg-[var(--bg-surface-elevated)] p-5 shadow-[var(--shadow-lg)]"
          >
            <div className="flex items-start justify-between gap-2">
              <h2 className="text-[0.9375rem] font-semibold text-[var(--text-primary)]">
                Delete session?
              </h2>
              <button
                type="button"
                onClick={() => setConfirmDeleteOpen(false)}
                className="inline-flex h-6 w-6 items-center justify-center rounded-md text-[var(--text-muted)] hover:bg-[var(--bg-hover)]"
                aria-label="Close"
              >
                <X className="h-4 w-4" />
              </button>
            </div>
            <p className="mt-2 text-[0.8125rem] text-[var(--text-secondary)]">
              This will permanently delete <strong className="text-[var(--text-primary)]">{title}</strong>{" "}
              and its message history. This cannot be undone.
            </p>
            <div className="mt-4 flex justify-end gap-2">
              <button
                type="button"
                onClick={() => setConfirmDeleteOpen(false)}
                className="rounded-lg border border-[var(--border-subtle)] px-3 py-1.5 text-[0.78125rem] font-medium text-[var(--text-secondary)] hover:bg-[var(--bg-hover)]"
              >
                Cancel
              </button>
              <button
                type="button"
                disabled={busyAction === "delete"}
                onClick={() => void runMenuAction("delete", onDelete)}
                className="rounded-lg bg-[var(--status-danger)] px-3.5 py-1.5 text-[0.78125rem] font-medium text-white transition-opacity hover:opacity-90 disabled:opacity-50"
              >
                {busyAction === "delete" ? "Deleting…" : "Delete"}
              </button>
            </div>
          </div>
        </div>
      )}
    </>
  );
}
