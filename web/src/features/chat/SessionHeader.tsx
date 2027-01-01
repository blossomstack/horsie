import {
  Archive,
  Bot as BotIcon,
  GitFork,
  Minimize2,
  MoreHorizontal,
  PanelRight,
  Pencil,
  Settings,
  Trash2,
} from "lucide-react";
import { useEffect, useRef, useState } from "react";
import type {
  Bot,
  Session,
  SessionUsageSummary,
} from "../../api";
import { BotAvatar, ConfirmDialog, ViewHeader, ViewTitle } from "../../components";
import { formatTokenCount } from "./state";
import type { ChatMode } from "./types";

interface SessionHeaderProps {
  mode: ChatMode;
  session: Session | null;
  bot?: Bot;
  title: string;
  isRunning: boolean;
  usage: SessionUsageSummary | null;
  subagentCount: number;
  runningSubagentCount: number;
  inspectorOpen: boolean;
  onToggleInspector: () => void;
  onRenameTitle: (nextTitle: string) => Promise<void>;
  onOpenBotSettings?: () => void;
  onFork: () => Promise<void>;
  onCompact: () => Promise<void>;
  onArchive: () => Promise<void>;
  onDelete: () => Promise<void>;
}

export function SessionHeader({
  mode,
  session,
  bot,
  title,
  isRunning,
  usage,
  subagentCount,
  runningSubagentCount,
  inspectorOpen,
  onToggleInspector,
  onRenameTitle,
  onOpenBotSettings,
  onFork,
  onCompact,
  onArchive,
  onDelete,
}: SessionHeaderProps) {
  const [editingTitle, setEditingTitle] = useState(false);
  const [titleInput, setTitleInput] = useState(title);
  const [menuOpen, setMenuOpen] = useState(false);
  const [confirmDeleteOpen, setConfirmDeleteOpen] = useState(false);
  const [busyAction, setBusyAction] = useState<string | null>(null);

  const menuPopoverRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    setTitleInput(title);
    setEditingTitle(false);
  }, [title, session?.id]);

  // Close overflow menu on outside click or Escape
  useEffect(() => {
    if (!menuOpen) return;
    const onPointerDown = (e: MouseEvent) => {
      const target = e.target as Node;
      if (menuPopoverRef.current && !menuPopoverRef.current.contains(target)) {
        setMenuOpen(false);
      }
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setMenuOpen(false);
      }
    };
    window.addEventListener("mousedown", onPointerDown);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("mousedown", onPointerDown);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [menuOpen]);

  const canEditTitle = mode === "session" && Boolean(session);
  const isCodingSession = mode === "session" && Boolean(session);
  const showBotSettings = (mode === "maintainer" || mode === "horsie") && Boolean(onOpenBotSettings);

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

          {/* Session actions overflow menu */}
          {session && (
            <div className="@xl:relative" ref={menuPopoverRef}>
              <button
                type="button"
                onClick={() => setMenuOpen((v) => !v)}
                className="inline-flex h-7 w-7 items-center justify-center rounded-md border border-[var(--border-subtle)] bg-[var(--bg-canvas)] text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                aria-label="Session actions"
                aria-expanded={menuOpen}
              >
                <MoreHorizontal className="h-4 w-4" />
              </button>

              {menuOpen && (
                <div className="absolute top-full right-2 z-40 mt-1 w-48 overflow-hidden @xl:top-9 @xl:right-0 @xl:mt-0 rounded-xl border border-[var(--border-strong)] bg-[var(--bg-surface-elevated)] p-1 shadow-[var(--shadow-lg)]">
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
          )}

          {/* Space Maintainer / Horsie bot settings button */}
          {showBotSettings && (
            <button
              type="button"
              onClick={onOpenBotSettings}
              className="inline-flex h-7 w-7 items-center justify-center rounded-md border border-[var(--border-subtle)] bg-[var(--bg-canvas)] text-[var(--text-secondary)] transition-colors hover:border-[var(--border-strong)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
              title={mode === "horsie" ? "Horsie settings" : "Maintainer settings"}
              aria-label={mode === "horsie" ? "Horsie settings" : "Maintainer settings"}
            >
              <Settings className="h-3.5 w-3.5" />
            </button>
          )}
        </>
        }
      />

      <ConfirmDialog
        open={confirmDeleteOpen}
        title="Delete session?"
        description={
          <>
            This will permanently delete <strong className="text-[var(--text-primary)]">{title}</strong>{" "}
            and its message history. This cannot be undone.
          </>
        }
        confirmLabel="Delete"
        confirmingLabel="Deleting…"
        onConfirm={() => runMenuAction("delete", onDelete)}
        onCancel={() => setConfirmDeleteOpen(false)}
      />
    </>
  );
}
