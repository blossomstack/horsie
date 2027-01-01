import {
  AlertTriangle,
  ArrowUp,
  Check,
  ChevronDown,
  Clock,
  Cpu,
  File as FileIcon,
  Loader2,
  Plus,
  Shield,
  Square,
  X,
} from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import type {
  AgentTarget,
  ContentBlock,
  Message,
  PermissionMode,
  ProviderInfo,
  ThinkingLevel,
} from "../../api";
import type { RuntimeProbeInfo } from "../../api/chat";
import { uiScale } from "../../utils/rem";
import { formatBytes, formatTargetLabel, getComposerAction } from "./state";
import type { LightboxImage, PendingAttachment } from "./types";

const THINKING_LEVELS: ThinkingLevel[] = ["Off", "Low", "Medium", "High"];
const PERMISSION_MODES: Array<{ id: PermissionMode; label: string; hint: string }> = [
  { id: "Ask", label: "Ask", hint: "Confirm sensitive tools" },
  { id: "Auto", label: "Auto", hint: "Policy classifier decides" },
  { id: "Plan", label: "Plan", hint: "Read-only planning mode" },
  { id: "FullAuto", label: "Full Auto", hint: "Allow all tools automatically" },
];

interface ComposerProps {
  sessionId: string;
  draft: string;
  onDraftChange: (next: string) => void;
  attachments: PendingAttachment[];
  onAddFiles: (files: FileList | File[]) => void;
  onRemoveAttachment: (localId: string) => void;
  onOpenLightbox: (img: LightboxImage) => void;
  pendingMessages: Message[];
  onCancelPendingMessage: (messageId: string) => void;
  isRunning: boolean;
  isSending: boolean;
  sendError: string | null;
  onDismissError: () => void;
  onSend: () => void;
  onStop: () => void;
  disabled?: boolean;
  placeholder?: string;
  currentTarget?: AgentTarget;
  modelId?: string;
  providers?: ProviderInfo[];
  externalRuntimes?: RuntimeProbeInfo[];
  thinkingLevel?: ThinkingLevel;
  permissionMode?: PermissionMode;
  onChangeTarget?: (target: AgentTarget) => Promise<void>;
  onChangeThinking?: (level: ThinkingLevel) => Promise<void>;
  onChangePermissionMode?: (mode: PermissionMode) => Promise<void>;
}

function summarizePendingMessage(msg: Message): string {
  const parts: string[] = [];
  let fileCount = 0;
  for (const b of msg.content as ContentBlock[]) {
    if (b.type === "Text" && b.value.text.trim()) {
      parts.push(b.value.text.trim());
    } else if (b.type === "Image" || b.type === "File") {
      fileCount += 1;
    }
  }
  const text = parts.join(" ").replace(/\s+/g, " ");
  if (text && fileCount > 0) {
    return `${text} (+${fileCount} ${fileCount === 1 ? "attachment" : "attachments"})`;
  }
  if (text) return text;
  if (fileCount > 0) return `${fileCount} ${fileCount === 1 ? "attachment" : "attachments"}`;
  return "Queued message";
}

export function Composer({
  sessionId,
  draft,
  onDraftChange,
  attachments,
  onAddFiles,
  onRemoveAttachment,
  onOpenLightbox,
  pendingMessages,
  onCancelPendingMessage,
  isRunning,
  isSending,
  sendError,
  onDismissError,
  onSend,
  onStop,
  disabled = false,
  placeholder,
  currentTarget,
  modelId,
  providers = [],
  externalRuntimes = [],
  thinkingLevel = "Medium",
  permissionMode = "Ask",
  onChangeTarget,
  onChangeThinking,
  onChangePermissionMode,
}: ComposerProps) {
  const textareaRef = useRef<HTMLTextAreaElement | null>(null);
  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const modelPopoverRef = useRef<HTMLDivElement | null>(null);
  const permPopoverRef = useRef<HTMLDivElement | null>(null);

  const [modelOpen, setModelOpen] = useState(false);
  const [permOpen, setPermOpen] = useState(false);

  const action = getComposerAction(draft, attachments.length, isRunning, isSending);
  const targetLabel = formatTargetLabel(currentTarget, modelId);
  const showModelSelector = Boolean(onChangeTarget && onChangeThinking);
  const showPermissionSelector = Boolean(onChangePermissionMode);

  // Close popovers when switching sessions
  useEffect(() => {
    setModelOpen(false);
    setPermOpen(false);
  }, [sessionId]);

  // Close popovers on outside click or Escape
  useEffect(() => {
    if (!modelOpen && !permOpen) return;
    const onPointerDown = (e: MouseEvent) => {
      const target = e.target as Node;
      if (modelOpen && modelPopoverRef.current && !modelPopoverRef.current.contains(target)) {
        setModelOpen(false);
      }
      if (permOpen && permPopoverRef.current && !permPopoverRef.current.contains(target)) {
        setPermOpen(false);
      }
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setModelOpen(false);
        setPermOpen(false);
      }
    };
    window.addEventListener("mousedown", onPointerDown);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("mousedown", onPointerDown);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [modelOpen, permOpen]);

  // Auto-resize textarea smoothly up to 200px (at the default text size)
  useEffect(() => {
    const el = textareaRef.current;
    if (!el) return;
    el.style.height = "auto";
    const scale = uiScale();
    const nextHeight = Math.min(200 * scale, Math.max(40 * scale, el.scrollHeight));
    el.style.height = `${nextHeight}px`;
  }, [draft, sessionId]);

  const handleKeyDown = useCallback(
    (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
      if (e.nativeEvent.isComposing || e.keyCode === 229) return;
      if (e.key === "Enter" && !e.shiftKey) {
        e.preventDefault();
        if (action === "send" && !disabled) {
          onSend();
        }
      }
    },
    [action, disabled, onSend],
  );

  const handlePaste = useCallback(
    (e: React.ClipboardEvent<HTMLTextAreaElement>) => {
      const items = e.clipboardData?.items;
      if (!items) return;
      const files: File[] = [];
      for (let i = 0; i < items.length; i += 1) {
        const item = items[i];
        if (item.kind === "file") {
          const file = item.getAsFile();
          if (file) files.push(file);
        }
      }
      if (files.length > 0) {
        e.preventDefault();
        onAddFiles(files);
      }
    },
    [onAddFiles],
  );

  const handlePrimaryClick = useCallback(() => {
    if (disabled) return;
    if (action === "send") {
      onSend();
    } else if (action === "stop") {
      onStop();
    }
  }, [action, disabled, onSend, onStop]);

  const computedPlaceholder =
    placeholder ??
    (isRunning
      ? "Type to steer or queue a follow-up…"
      : "Message…"); // the hint line under the composer explains Enter / Shift+Enter

  return (
    <div className="mx-auto w-full max-w-3xl px-4 pb-3.5 pt-2">
      {/* Queued pending messages */}
      {pendingMessages.length > 0 && (
        <div className="mb-2 flex flex-col gap-1.5" aria-label="Queued messages">
          {pendingMessages.map((pm) => (
            <div
              key={pm.id}
              className="flex items-center gap-2 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-2.5 py-1.5 text-[0.75rem] text-[var(--text-secondary)]"
            >
              <Clock className="h-3.5 w-3.5 shrink-0 text-[var(--accent-text)]" />
              <span className="shrink-0 font-medium text-[var(--text-primary)]">Queued</span>
              <span className="min-w-0 flex-1 truncate">{summarizePendingMessage(pm)}</span>
              <button
                type="button"
                onClick={() => onCancelPendingMessage(pm.id)}
                className="inline-flex h-5 w-5 shrink-0 items-center justify-center rounded text-[var(--text-muted)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                aria-label="Cancel queued message"
                title="Cancel queued message"
              >
                <X className="h-3.5 w-3.5" />
              </button>
            </div>
          ))}
        </div>
      )}

      {/* Inline send error banner */}
      {sendError && (
        <div
          role="alert"
          className="mb-2 flex items-center gap-2 rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-3 py-2 text-[0.75rem] text-[var(--status-danger-text)]"
        >
          <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
          <span className="flex-1">{sendError}</span>
          <button
            type="button"
            onClick={onDismissError}
            className="inline-flex h-5 w-5 items-center justify-center rounded hover:bg-black/10"
            aria-label="Dismiss error"
          >
            <X className="h-3.5 w-3.5" />
          </button>
        </div>
      )}

      {/* Main composer box */}
      <div className="relative rounded-2xl border border-[var(--border-strong)] bg-[var(--bg-input)] shadow-[var(--shadow-sm)] transition-shadow focus-within:border-[var(--accent)] focus-within:ring-2 focus-within:ring-[var(--accent-soft)]">
        {/* Pending attachment preview chips */}
        {attachments.length > 0 && (
          <div className="flex flex-wrap gap-2 border-b border-[var(--border-subtle)] px-3 py-2">
            {attachments.map((att) => (
              <div
                key={att.localId}
                className="group relative flex items-center gap-2 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] pr-1.5 text-[0.75rem]"
              >
                {att.isImage && att.previewUrl ? (
                  <button
                    type="button"
                    onClick={() =>
                      onOpenLightbox({
                        src: att.previewUrl!,
                        filename: att.filename,
                        mediaType: att.mediaType,
                      })
                    }
                    className="h-11 w-11 shrink-0 overflow-hidden rounded-l-lg"
                    title={`Preview ${att.filename}`}
                  >
                    <img
                      src={att.previewUrl}
                      alt={att.filename}
                      className="h-full w-full object-cover"
                    />
                  </button>
                ) : (
                  <div className="flex h-11 w-9 shrink-0 items-center justify-center rounded-l-lg bg-[var(--bg-rail-global)] text-[var(--text-muted)]">
                    <FileIcon className="h-4 w-4" />
                  </div>
                )}
                <div className="max-w-[8.75rem] py-1">
                  <div className="truncate text-[0.75rem] font-medium text-[var(--text-primary)]">
                    {att.filename}
                  </div>
                  <div className="text-[0.65625rem] text-[var(--text-muted)]">
                    {formatBytes(att.sizeBytes)}
                  </div>
                </div>
                <button
                  type="button"
                  onClick={() => onRemoveAttachment(att.localId)}
                  className="inline-flex h-5 w-5 items-center justify-center rounded-full text-[var(--text-muted)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                  aria-label={`Remove ${att.filename}`}
                >
                  <X className="h-3.5 w-3.5" />
                </button>
              </div>
            ))}
          </div>
        )}

        {/* Auto-growing textarea */}
        <div className="px-3.5 pt-2.5 pb-1">
          <textarea
            ref={textareaRef}
            value={draft}
            onChange={(e) => onDraftChange(e.target.value)}
            onKeyDown={handleKeyDown}
            onPaste={handlePaste}
            disabled={disabled}
            rows={1}
            placeholder={computedPlaceholder}
            aria-label="Message composer"
            className="max-h-[12.5rem] min-h-[2.25rem] w-full resize-none border-0 bg-transparent py-1 text-[0.84375rem] leading-[1.45] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:outline-none"
          />
        </div>

        {/* Bottom action row: left controls (+, Model/Thinking, Permission Mode), right Send/Stop */}
        <div className="flex items-end justify-between gap-2 px-2.5 pb-2 pt-1">
          <div className="flex min-w-0 flex-1 flex-wrap items-center gap-1.5">
            {/* File picker (+) */}
            <input
              ref={fileInputRef}
              type="file"
              multiple
              className="hidden"
              onChange={(e) => {
                if (e.target.files && e.target.files.length > 0) {
                  onAddFiles(e.target.files);
                  e.target.value = "";
                }
              }}
            />
            <button
              type="button"
              disabled={disabled || isSending}
              onClick={() => fileInputRef.current?.click()}
              className="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-lg text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-40"
              aria-label="Attach files"
              title="Attach files or images"
            >
              <Plus className="h-4 w-4" />
            </button>

            {/* Runtime / Model / Thinking selector (upward popover) */}
            {showModelSelector && (
              <div className="min-w-0 sm:relative" ref={modelPopoverRef}>
                <button
                  type="button"
                  disabled={disabled}
                  onClick={() => {
                    setModelOpen((v) => !v);
                    setPermOpen(false);
                  }}
                  className="inline-flex h-7 max-w-[11rem] items-center gap-1.5 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-canvas)]/70 px-2 text-[0.75rem] text-[var(--text-secondary)] transition-colors hover:border-[var(--border-strong)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-40 sm:max-w-[14rem]"
                  aria-label="Select model and thinking level"
                  title={`${targetLabel} · Thinking: ${thinkingLevel}`}
                  aria-expanded={modelOpen}
                >
                  <Cpu className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
                  <span className="truncate font-medium">{targetLabel}</span>
                  <ChevronDown className="h-3 w-3 shrink-0 opacity-60" />
                </button>

                {modelOpen && (
                  <div
                    data-testid="model-popover"
                    className="absolute bottom-full left-0 z-40 mb-1.5 w-72 max-w-full overflow-hidden rounded-xl border border-[var(--border-strong)] bg-[var(--bg-surface-elevated)] shadow-[var(--shadow-lg)] sm:max-w-[calc(100vw-2rem)]"
                  >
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
                              onClick={() => void onChangeThinking?.(lvl)}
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
                                void onChangeTarget?.({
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
                              {isSelectedRuntime && (
                                <Check className="h-3.5 w-3.5 text-[var(--accent)]" />
                              )}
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
                                        void onChangeTarget?.({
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
                                      void onChangeTarget?.({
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
            )}

            {/* Permission mode selector (upward popover) */}
            {showPermissionSelector && (
              <div className="shrink-0 sm:relative" ref={permPopoverRef}>
                <button
                  type="button"
                  disabled={disabled}
                  onClick={() => {
                    setPermOpen((v) => !v);
                    setModelOpen(false);
                  }}
                  className="inline-flex h-7 items-center gap-1 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-canvas)]/70 px-2 text-[0.75rem] text-[var(--text-secondary)] transition-colors hover:border-[var(--border-strong)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-40"
                  aria-label="Permission mode"
                  aria-expanded={permOpen}
                >
                  <Shield className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
                  <span className="font-medium">
                    {PERMISSION_MODES.find((p) => p.id === permissionMode)?.label ?? permissionMode}
                  </span>
                  <ChevronDown className="h-3 w-3 shrink-0 opacity-60" />
                </button>

                {permOpen && (
                  <div
                    data-testid="permission-popover"
                    className="absolute bottom-full left-0 z-40 mb-1.5 w-56 max-w-full overflow-hidden rounded-xl border border-[var(--border-strong)] bg-[var(--bg-surface-elevated)] p-1.5 shadow-[var(--shadow-lg)] sm:max-w-[calc(100vw-2rem)]"
                  >
                    {PERMISSION_MODES.map((pm) => {
                      const active = permissionMode === pm.id;
                      return (
                        <button
                          key={pm.id}
                          type="button"
                          onClick={() => {
                            void onChangePermissionMode?.(pm.id);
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
                            <div className="text-[0.6875rem] text-[var(--text-muted)]">
                              {pm.hint}
                            </div>
                          </div>
                          {active && <Check className="mt-0.5 h-3.5 w-3.5 shrink-0" />}
                        </button>
                      );
                    })}
                  </div>
                )}
              </div>
            )}
          </div>

          {/* Unified Send <-> Stop button */}
          <button
            type="button"
            disabled={disabled || action === "disabled" || action === "sending"}
            onClick={handlePrimaryClick}
            data-composer-action={action}
            aria-label={
              action === "stop"
                ? "Stop generation"
                : action === "sending"
                  ? "Sending message"
                  : isRunning
                    ? "Send steering message"
                    : "Send message"
            }
            title={
              action === "stop"
                ? "Stop current turn"
                : isRunning
                  ? "Send to steer / queue (Enter)"
                  : "Send message (Enter)"
            }
            className={`inline-flex h-8 w-8 shrink-0 items-center justify-center rounded-lg transition-all ${
              action === "stop"
                ? "bg-[var(--status-danger)] text-white hover:opacity-90"
                : action === "send"
                  ? "bg-[var(--accent)] text-white hover:bg-[var(--accent-hover)]"
                  : action === "sending"
                    ? "bg-[var(--accent)]/70 text-white cursor-wait"
                    : "bg-[var(--bg-kbd)] text-[var(--text-muted)] cursor-not-allowed opacity-60"
            }`}
          >
            {action === "sending" ? (
              <Loader2 className="h-4 w-4 animate-spin" />
            ) : action === "stop" ? (
              <Square className="h-3.5 w-3.5 fill-current" />
            ) : (
              <ArrowUp className="h-4 w-4" />
            )}
          </button>
        </div>
      </div>

      {/* Subtle status / keyboard hint */}
      <div className="mt-1.5 flex items-center justify-between px-1 text-[0.6875rem] text-[var(--text-muted)]">
        <span>
          {isRunning
            ? "Running — type to steer or press Stop"
            : "Enter to send · Shift+Enter newline · Paste or drop images"}
        </span>
      </div>
    </div>
  );
}
