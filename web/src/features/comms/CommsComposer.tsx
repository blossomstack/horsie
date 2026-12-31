import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ClipboardEvent,
  type DragEvent,
  type KeyboardEvent,
} from "react";
import {
  AlertCircle,
  FileText,
  Loader2,
  Paperclip,
  Send,
  Sparkles,
  X,
} from "lucide-react";
import type { Bot, Space } from "../../api";
import {
  sendCommsMessage,
  uploadCommsAttachment,
  type CommsFeedItem,
} from "../../api/comms";
import { BotAvatar } from "../../components/BotAvatar";
import { uiScale } from "../../utils/rem";
import {
  buildAmbiguityTargetChips,
  buildMentionCandidates,
  detectMentionTrigger,
  filterMentionCandidates,
  formatAttachmentSize,
  insertMention,
  isSafeRasterImageMime,
  prependCommsTarget,
  readStoredCommsDraft,
  writeStoredCommsDraft,
  type CommsMentionCandidate,
  type CommsMentionTrigger,
} from "./commsUtils";

interface StagedAttachment {
  localId: string;
  file: File;
  filename: string;
  mimeType: string;
  sizeBytes: number;
  isImage: boolean;
  previewUrl?: string;
}

interface AmbiguityPrompt {
  reason: string;
  suggestedTargets: string[];
}

interface CommsComposerProps {
  spaces: Space[];
  botsBySpace: Record<string, Bot>;
  externalDraftRequest?: { text: string; seq: number } | null;
  onDeliveredItems: (items: CommsFeedItem[]) => void;
}

let stagedCounter = 0;
function nextLocalAttachmentId(): string {
  stagedCounter += 1;
  return `staged-${Date.now()}-${stagedCounter}`;
}

export function CommsComposer({
  spaces,
  botsBySpace,
  externalDraftRequest,
  onDeliveredItems,
}: CommsComposerProps) {
  const [draft, setDraft] = useState<string>(() => readStoredCommsDraft());
  const [staged, setStaged] = useState<StagedAttachment[]>([]);
  const [sending, setSending] = useState(false);
  const [sendError, setSendError] = useState<string | null>(null);
  const [ambiguity, setAmbiguity] = useState<AmbiguityPrompt | null>(null);
  const [dragOver, setDragOver] = useState(false);

  // Mention popover state
  const [mentionTrigger, setMentionTrigger] = useState<CommsMentionTrigger | null>(null);
  const [mentionIndex, setMentionIndex] = useState(0);
  const [dismissedAt, setDismissedAt] = useState<number | null>(null);

  const textareaRef = useRef<HTMLTextAreaElement | null>(null);
  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const sendingRef = useRef(false);
  // Cache uploaded server attachment IDs by localId so retries never re-upload the same file.
  const uploadedIdsRef = useRef<Map<string, string>>(new Map());
  // Keep track of object URLs to revoke on unmount.
  const previewUrlsRef = useRef<Set<string>>(new Set());

  const mentionPool = useMemo(
    () => buildMentionCandidates(spaces, botsBySpace),
    [spaces, botsBySpace],
  );

  const mentionCandidates = useMemo(() => {
    if (!mentionTrigger) return [];
    return filterMentionCandidates(mentionPool, mentionTrigger.query);
  }, [mentionPool, mentionTrigger]);

  const mentionOpen = mentionTrigger !== null && mentionCandidates.length > 0;

  // Persist draft to localStorage.
  useEffect(() => {
    writeStoredCommsDraft(draft);
  }, [draft]);

  // Apply external draft requests (e.g. clicking starter chips in empty state).
  useEffect(() => {
    if (!externalDraftRequest) return;
    setDraft(externalDraftRequest.text);
    setSendError(null);
    setAmbiguity(null);
    requestAnimationFrame(() => {
      const el = textareaRef.current;
      if (el) {
        el.focus();
        el.setSelectionRange(externalDraftRequest.text.length, externalDraftRequest.text.length);
      }
    });
  }, [externalDraftRequest]);

  // Revoke object URLs on unmount.
  useEffect(() => {
    const urls = previewUrlsRef.current;
    return () => {
      for (const url of urls) {
        URL.revokeObjectURL(url);
      }
      urls.clear();
    };
  }, []);

  // Auto-resize textarea.
  useEffect(() => {
    const el = textareaRef.current;
    if (!el) return;
    el.style.height = "auto";
    el.style.height = `${Math.min(el.scrollHeight, 160 * uiScale())}px`;
  }, [draft]);

  const updateMentionForCursor = useCallback(
    (text: string, cursor: number, currentDismissedAt: number | null) => {
      const trigger = detectMentionTrigger(text, cursor);
      if (!trigger) {
        setMentionTrigger(null);
        setMentionIndex(0);
        if (currentDismissedAt !== null) {
          setDismissedAt(null);
        }
        return;
      }
      if (currentDismissedAt === trigger.start) {
        setMentionTrigger(null);
        return;
      }
      setDismissedAt(null);
      setMentionTrigger(trigger);
      setMentionIndex(0);
    },
    [],
  );

  const stageFiles = useCallback((files: FileList | File[]) => {
    const list = Array.from(files);
    if (list.length === 0) return;

    const additions: StagedAttachment[] = list.map((file) => {
      const mimeType = file.type || "application/octet-stream";
      const isImage = isSafeRasterImageMime(mimeType);
      let previewUrl: string | undefined;
      if (isImage && typeof URL.createObjectURL === "function") {
        previewUrl = URL.createObjectURL(file);
        previewUrlsRef.current.add(previewUrl);
      }
      return {
        localId: nextLocalAttachmentId(),
        file,
        filename: file.name || (isImage ? "pasted-image.png" : "attachment"),
        mimeType,
        sizeBytes: file.size,
        isImage,
        previewUrl,
      };
    });

    setStaged((prev) => [...prev, ...additions]);
    setSendError(null);
  }, []);

  const removeStaged = useCallback((localId: string) => {
    uploadedIdsRef.current.delete(localId);
    setStaged((prev) => {
      const target = prev.find((item) => item.localId === localId);
      if (target?.previewUrl) {
        URL.revokeObjectURL(target.previewUrl);
        previewUrlsRef.current.delete(target.previewUrl);
      }
      return prev.filter((item) => item.localId !== localId);
    });
  }, []);

  const clearAllStaged = useCallback(() => {
    uploadedIdsRef.current.clear();
    setStaged((prev) => {
      for (const item of prev) {
        if (item.previewUrl) {
          URL.revokeObjectURL(item.previewUrl);
          previewUrlsRef.current.delete(item.previewUrl);
        }
      }
      return [];
    });
  }, []);

  const selectMention = useCallback(
    (candidate: CommsMentionCandidate) => {
      if (!mentionTrigger) return;
      const { text: nextText, cursor: nextCursor } = insertMention(
        draft,
        mentionTrigger,
        candidate.alias,
      );
      setDraft(nextText);
      setMentionTrigger(null);
      setMentionIndex(0);
      setDismissedAt(null);
      requestAnimationFrame(() => {
        const el = textareaRef.current;
        if (el) {
          el.focus();
          el.setSelectionRange(nextCursor, nextCursor);
        }
      });
    },
    [draft, mentionTrigger],
  );

  const handleApplyAmbiguityTarget = useCallback((alias: string) => {
    setDraft((prev) => {
      const next = prependCommsTarget(prev, alias);
      requestAnimationFrame(() => {
        const el = textareaRef.current;
        if (el) {
          el.focus();
          el.setSelectionRange(next.length, next.length);
        }
      });
      return next;
    });
    setAmbiguity(null);
    setSendError(null);
  }, []);

  const handleSend = useCallback(async () => {
    if (sendingRef.current) return;
    const trimmed = draft.trim();
    if (!trimmed && staged.length === 0) return;

    sendingRef.current = true;
    setSending(true);
    setSendError(null);

    try {
      const attachmentIds: string[] = [];
      for (const att of staged) {
        const cached = uploadedIdsRef.current.get(att.localId);
        if (cached) {
          attachmentIds.push(cached);
        } else {
          const uploaded = await uploadCommsAttachment(att.file, att.filename);
          uploadedIdsRef.current.set(att.localId, uploaded.attachment.id);
          attachmentIds.push(uploaded.attachment.id);
        }
      }

      const res = await sendCommsMessage({
        message: draft,
        attachmentIds: attachmentIds.length > 0 ? attachmentIds : undefined,
      });

      if (res.ambiguous) {
        // Keep draft and attachments intact so user can pick a target chip and resend.
        setAmbiguity({
          reason:
            res.routingReason?.trim() ||
            "Not sure who should handle this — pick a target below.",
          suggestedTargets: buildAmbiguityTargetChips(res.suggestedTargets ?? []),
        });
        return;
      }

      // Success: clear draft, staged attachments, and ambiguity.
      setDraft("");
      writeStoredCommsDraft("");
      clearAllStaged();
      setAmbiguity(null);
      setMentionTrigger(null);

      if (res.deliveries.length > 0) {
        onDeliveredItems(res.deliveries.map((d) => d.item));
      }
    } catch (err) {
      // Preserve draft & staged attachments on error!
      const message =
        err instanceof Error ? err.message : "Failed to send message. Please try again.";
      setSendError(message);
    } finally {
      sendingRef.current = false;
      setSending(false);
    }
  }, [draft, staged, clearAllStaged, onDeliveredItems]);

  const handleKeyDown = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    if (mentionOpen) {
      if (e.key === "ArrowDown") {
        e.preventDefault();
        setMentionIndex((idx) => (idx + 1) % mentionCandidates.length);
        return;
      }
      if (e.key === "ArrowUp") {
        e.preventDefault();
        setMentionIndex((idx) => (idx - 1 + mentionCandidates.length) % mentionCandidates.length);
        return;
      }
      if (e.key === "Enter" || e.key === "Tab") {
        e.preventDefault();
        const chosen = mentionCandidates[mentionIndex] ?? mentionCandidates[0];
        if (chosen) selectMention(chosen);
        return;
      }
      if (e.key === "Escape") {
        e.preventDefault();
        setDismissedAt(mentionTrigger?.start ?? null);
        setMentionTrigger(null);
        setMentionIndex(0);
        return;
      }
    }

    if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
      e.preventDefault();
      void handleSend();
    }
  };

  const handlePaste = (e: ClipboardEvent<HTMLTextAreaElement>) => {
    const items = e.clipboardData?.items;
    if (!items) return;
    const pastedFiles: File[] = [];
    for (let i = 0; i < items.length; i += 1) {
      const item = items[i];
      if (item.kind === "file" && item.type.startsWith("image/")) {
        const file = item.getAsFile();
        if (file) {
          const ext = file.type.split("/")[1]?.replace(/[^a-z0-9]/gi, "") || "png";
          const named = file.name
            ? file
            : new File([file], `pasted-image-${Date.now()}.${ext}`, { type: file.type });
          pastedFiles.push(named);
        }
      }
    }
    if (pastedFiles.length > 0) {
      stageFiles(pastedFiles);
    }
  };

  const handleDragOver = (e: DragEvent<HTMLDivElement>) => {
    e.preventDefault();
    if (!dragOver) setDragOver(true);
  };

  const handleDragLeave = (e: DragEvent<HTMLDivElement>) => {
    if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
      setDragOver(false);
    }
  };

  const handleDrop = (e: DragEvent<HTMLDivElement>) => {
    e.preventDefault();
    setDragOver(false);
    if (e.dataTransfer?.files?.length) {
      stageFiles(e.dataTransfer.files);
    }
  };

  const canSend = !sending && (draft.trim().length > 0 || staged.length > 0);

  return (
    <div
      onDragOver={handleDragOver}
      onDragLeave={handleDragLeave}
      onDrop={handleDrop}
      className="relative shrink-0 border-t border-[var(--border-subtle)] bg-[var(--bg-surface)] px-4 py-3"
    >
      {/* Drag-and-drop overlay */}
      {dragOver && (
        <div className="pointer-events-none absolute inset-2 z-30 flex items-center justify-center rounded-xl border-2 border-dashed border-[var(--accent)] bg-[var(--accent-soft)] backdrop-blur-[1px]">
          <span className="text-[0.8125rem] font-semibold text-[var(--accent-text)]">
            Drop files or images to attach
          </span>
        </div>
      )}

      {/* @mention autocomplete popover */}
      {mentionOpen && (
        <div
          role="listbox"
          aria-label="Mention targets"
          className="absolute bottom-full left-4 right-4 z-20 mb-2 max-h-60 max-w-md overflow-y-auto rounded-xl border border-[var(--border-strong)] bg-[var(--bg-surface-elevated)] p-1 shadow-[var(--shadow-lg)]"
        >
          <div className="px-2.5 py-1 text-[0.65625rem] font-semibold tracking-wider text-[var(--text-muted)] uppercase">
            Mention target
          </div>
          {mentionCandidates.map((candidate, idx) => {
            const active = idx === mentionIndex;
            return (
              <button
                key={candidate.alias}
                type="button"
                role="option"
                aria-selected={active}
                onMouseEnter={() => setMentionIndex(idx)}
                onMouseDown={(e) => {
                  e.preventDefault();
                  selectMention(candidate);
                }}
                className={`flex w-full cursor-pointer items-center gap-2.5 rounded-lg px-2.5 py-1.5 text-left transition-colors ${
                  active
                    ? "bg-[var(--accent-soft)] text-[var(--text-primary)]"
                    : "text-[var(--text-primary)] hover:bg-[var(--bg-hover)]"
                }`}
              >
                {candidate.bot ? (
                  <BotAvatar bot={candidate.bot} fallbackLabel={candidate.label} size={22} />
                ) : (
                  <span className="inline-flex h-[1.375rem] w-[1.375rem] shrink-0 items-center justify-center rounded-full bg-[var(--bg-active)] text-[0.8125rem]">
                    {candidate.icon}
                  </span>
                )}
                <div className="min-w-0 flex-1">
                  <div className="flex items-center gap-1.5">
                    <span className="truncate text-[0.8125rem] font-semibold text-[var(--accent-text)]">
                      @{candidate.alias}
                    </span>
                    {candidate.label !== candidate.alias && (
                      <span className="truncate text-[0.75rem] text-[var(--text-secondary)]">
                        {candidate.label}
                      </span>
                    )}
                  </div>
                  <div className="truncate text-[0.6875rem] text-[var(--text-muted)]">
                    {candidate.subtitle}
                  </div>
                </div>
              </button>
            );
          })}
        </div>
      )}

      {/* Auto-router ambiguity resolution banner */}
      {ambiguity && (
        <div className="mb-2.5 rounded-xl border border-[var(--status-warning-border)] bg-[var(--status-warning-bg)] px-3 py-2.5">
          <div className="flex items-start justify-between gap-2">
            <div className="flex items-start gap-2 text-[0.78125rem] text-[var(--status-warning-text)]">
              <Sparkles className="mt-0.5 h-3.5 w-3.5 shrink-0" />
              <span>{ambiguity.reason}</span>
            </div>
            <button
              type="button"
              onClick={() => setAmbiguity(null)}
              aria-label="Dismiss routing suggestion"
              className="rounded p-0.5 text-[var(--status-warning-text)] opacity-75 hover:opacity-100"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          </div>
          <div className="mt-2 flex flex-wrap gap-1.5">
            {ambiguity.suggestedTargets.map((target) => (
              <button
                key={target}
                type="button"
                onClick={() => handleApplyAmbiguityTarget(target)}
                className="cursor-pointer rounded-full border border-[var(--border-strong)] bg-[var(--bg-surface)] px-2.5 py-0.5 text-[0.75rem] font-semibold text-[var(--accent-text)] transition-colors hover:border-[var(--accent)] hover:bg-[var(--accent-soft)]"
              >
                @{target}
              </button>
            ))}
          </div>
        </div>
      )}

      {/* Send error banner */}
      {sendError && (
        <div
          role="alert"
          className="mb-2.5 flex items-center justify-between gap-2 rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-3 py-2 text-[0.78125rem] text-[var(--status-danger-text)]"
        >
          <div className="flex items-center gap-2">
            <AlertCircle className="h-4 w-4 shrink-0" />
            <span>{sendError}</span>
          </div>
          <button
            type="button"
            onClick={() => setSendError(null)}
            aria-label="Dismiss error"
            className="rounded p-0.5 opacity-75 hover:opacity-100"
          >
            <X className="h-3.5 w-3.5" />
          </button>
        </div>
      )}

      {/* Staged attachments strip */}
      {staged.length > 0 && (
        <div className="mb-2 flex flex-wrap gap-2">
          {staged.map((att) => (
            <div
              key={att.localId}
              className="group relative flex items-center gap-2 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-2 py-1.5 text-[0.75rem]"
            >
              {att.isImage && att.previewUrl ? (
                <img
                  src={att.previewUrl}
                  alt={att.filename}
                  className="h-9 w-9 rounded object-cover"
                />
              ) : (
                <FileText className="h-4 w-4 shrink-0 text-[var(--text-muted)]" />
              )}
              <div className="min-w-0 max-w-[10rem]">
                <div className="truncate font-medium text-[var(--text-primary)]">
                  {att.filename}
                </div>
                <div className="text-[0.65625rem] text-[var(--text-muted)] tabular-nums">
                  {formatAttachmentSize(att.sizeBytes)}
                </div>
              </div>
              <button
                type="button"
                onClick={() => removeStaged(att.localId)}
                disabled={sending}
                aria-label={`Remove ${att.filename}`}
                className="ml-0.5 inline-flex h-5 w-5 cursor-pointer items-center justify-center rounded-full text-[var(--text-muted)] transition-colors hover:bg-[var(--bg-active)] hover:text-[var(--text-primary)] disabled:opacity-40"
              >
                <X className="h-3 w-3" />
              </button>
            </div>
          ))}
        </div>
      )}

      {/* Input box */}
      <div className="flex items-end gap-2 rounded-xl border border-[var(--border-strong)] bg-[var(--bg-input)] px-2.5 py-2 shadow-[var(--shadow-sm)] focus-within:border-[var(--accent)]">
        <input
          ref={fileInputRef}
          type="file"
          multiple
          className="hidden"
          onChange={(e) => {
            if (e.target.files?.length) {
              stageFiles(e.target.files);
              e.target.value = "";
            }
          }}
        />
        <button
          type="button"
          onClick={() => fileInputRef.current?.click()}
          disabled={sending}
          title="Attach files or images"
          aria-label="Attach files"
          className="inline-flex h-8 w-8 shrink-0 cursor-pointer items-center justify-center rounded-lg text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-40"
        >
          <Paperclip className="h-4 w-4" />
        </button>

        <textarea
          ref={textareaRef}
          rows={1}
          value={draft}
          disabled={sending}
          placeholder="Message @Horsie, @Space, @all — or type freely to auto-route…"
          onChange={(e) => {
            const nextVal = e.target.value;
            setDraft(nextVal);
            if (sendError) setSendError(null);
            updateMentionForCursor(nextVal, e.target.selectionStart ?? nextVal.length, dismissedAt);
          }}
          onClick={(e) => {
            const target = e.currentTarget;
            updateMentionForCursor(target.value, target.selectionStart ?? target.value.length, dismissedAt);
          }}
          onKeyUp={(e) => {
            if (
              e.key === "ArrowLeft" ||
              e.key === "ArrowRight" ||
              e.key === "Home" ||
              e.key === "End"
            ) {
              const target = e.currentTarget;
              updateMentionForCursor(
                target.value,
                target.selectionStart ?? target.value.length,
                dismissedAt,
              );
            }
          }}
          onKeyDown={handleKeyDown}
          onPaste={handlePaste}
          className="max-h-40 min-h-[2rem] flex-1 resize-none border-0 bg-transparent py-1 text-[0.84375rem] leading-snug text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:outline-none disabled:opacity-60"
        />

        <button
          type="button"
          onClick={() => void handleSend()}
          disabled={!canSend}
          aria-label="Send message"
          className="inline-flex h-8 shrink-0 cursor-pointer items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3 text-[0.78125rem] font-medium text-white transition-colors hover:bg-[var(--accent-hover)] disabled:cursor-not-allowed disabled:opacity-45"
        >
          {sending ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Send className="h-3.5 w-3.5" />}
          <span className="hidden sm:inline">Send</span>
        </button>
      </div>

      <div className="mt-1.5 flex items-center justify-between px-1 text-[0.6875rem] text-[var(--text-muted)]">
        <span>
          Type <kbd className="rounded bg-[var(--bg-kbd)] px-1 py-0.5 font-mono text-[0.65625rem]">@</kbd> to mention · Paste or drop images
        </span>
        <span className="hidden sm:inline">
          <kbd className="rounded bg-[var(--bg-kbd)] px-1 py-0.5 font-mono text-[0.65625rem]">Enter</kbd> to send ·{" "}
          <kbd className="rounded bg-[var(--bg-kbd)] px-1 py-0.5 font-mono text-[0.65625rem]">Shift+Enter</kbd> newline
        </span>
      </div>
    </div>
  );
}
