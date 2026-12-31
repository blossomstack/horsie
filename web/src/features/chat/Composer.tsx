import {
  AlertTriangle,
  ArrowUp,
  Clock,
  File as FileIcon,
  Loader2,
  Plus,
  Square,
  X,
} from "lucide-react";
import { useCallback, useEffect, useRef } from "react";
import type { ContentBlock, Message } from "../../api";
import { uiScale } from "../../utils/rem";
import { formatBytes, getComposerAction } from "./state";
import type { LightboxImage, PendingAttachment } from "./types";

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
}: ComposerProps) {
  const textareaRef = useRef<HTMLTextAreaElement | null>(null);
  const fileInputRef = useRef<HTMLInputElement | null>(null);

  const action = getComposerAction(draft, attachments.length, isRunning, isSending);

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
      <div className="rounded-2xl border border-[var(--border-strong)] bg-[var(--bg-input)] shadow-[var(--shadow-sm)] transition-shadow focus-within:border-[var(--accent)] focus-within:ring-2 focus-within:ring-[var(--accent-soft)]">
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

        <div className="flex items-end gap-2 px-2.5 py-2">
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
            className="mb-0.5 inline-flex h-8 w-8 shrink-0 items-center justify-center rounded-lg text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-40"
            aria-label="Attach files"
            title="Attach files or images"
          >
            <Plus className="h-4.5 w-4.5" />
          </button>

          {/* Auto-growing textarea */}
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
            className="max-h-[12.5rem] min-h-[2.5rem] flex-1 resize-none border-0 bg-transparent py-2 text-[0.84375rem] leading-[1.45] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:outline-none"
          />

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
            className={`mb-0.5 inline-flex h-8 w-8 shrink-0 items-center justify-center rounded-lg transition-all ${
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
