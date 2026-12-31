import { useEffect, useRef } from "react";
import { AlertCircle, Check, Loader2, X } from "lucide-react";
import type { UserInboxItem } from "../../api";

interface ResolveWithNoteModalProps {
  item: UserInboxItem | null;
  noteDraft: string;
  submitting: boolean;
  error: string | null;
  onChangeNote: (value: string) => void;
  onClose: () => void;
  onSubmit: () => void;
}

export function ResolveWithNoteModal({
  item,
  noteDraft,
  submitting,
  error,
  onChangeNote,
  onClose,
  onSubmit,
}: ResolveWithNoteModalProps) {
  const textareaRef = useRef<HTMLTextAreaElement | null>(null);

  useEffect(() => {
    if (!item) return;
    requestAnimationFrame(() => {
      const el = textareaRef.current;
      if (el) {
        el.focus();
        el.setSelectionRange(el.value.length, el.value.length);
      }
    });
  }, [item]);

  useEffect(() => {
    if (!item) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !submitting) {
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [item, submitting, onClose]);

  if (!item) return null;

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-labelledby="resolve-note-modal-title"
      onClick={() => {
        if (!submitting) onClose();
      }}
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[1px]"
    >
      <div
        onClick={(e) => e.stopPropagation()}
        className="w-full max-w-md rounded-2xl border border-[var(--border-strong)] bg-[var(--bg-surface-elevated)] p-5 shadow-[var(--shadow-lg)]"
      >
        <div className="flex items-start justify-between gap-3">
          <div>
            <h2
              id="resolve-note-modal-title"
              className="m-0 text-[0.9375rem] font-semibold text-[var(--text-primary)]"
            >
              Mark Done with Note
            </h2>
            <p className="mt-1 mb-0 text-[0.78125rem] text-[var(--text-secondary)]">
              {item.title}
            </p>
          </div>
          <button
            type="button"
            disabled={submitting}
            onClick={onClose}
            aria-label="Close modal"
            className="inline-flex h-7 w-7 cursor-pointer items-center justify-center rounded-lg text-[var(--text-muted)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-40"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="mt-3.5">
          <label
            htmlFor="inbox-resolution-note"
            className="mb-1.5 block text-[0.75rem] font-medium text-[var(--text-secondary)]"
          >
            Note for the space maintainer
          </label>
          <textarea
            id="inbox-resolution-note"
            ref={textareaRef}
            rows={4}
            value={noteDraft}
            disabled={submitting}
            onChange={(e) => onChangeNote(e.target.value)}
            onKeyDown={(e) => {
              if ((e.metaKey || e.ctrlKey) && e.key === "Enter" && !submitting) {
                e.preventDefault();
                onSubmit();
              }
            }}
            placeholder="Share your decision, instructions, or context…"
            className="w-full resize-y rounded-xl border border-[var(--border-strong)] bg-[var(--bg-input)] px-3 py-2 text-[0.8125rem] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:border-[var(--accent)]"
          />
          <p className="mt-1 mb-0 text-[0.6875rem] text-[var(--text-muted)]">
            Press <kbd className="rounded bg-[var(--bg-kbd)] px-1 py-0.5 font-mono text-[0.65625rem]">⌘/Ctrl+Enter</kbd> to submit.
          </p>
        </div>

        {error && (
          <div
            role="alert"
            className="mt-3 flex items-center gap-2 rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-3 py-2 text-[0.75rem] text-[var(--status-danger-text)]"
          >
            <AlertCircle className="h-4 w-4 shrink-0" />
            <span>{error}</span>
          </div>
        )}

        <div className="mt-4 flex items-center justify-end gap-2">
          <button
            type="button"
            disabled={submitting}
            onClick={onClose}
            className="cursor-pointer rounded-lg border border-[var(--border-strong)] bg-[var(--bg-surface)] px-3 py-1.5 text-[0.78125rem] font-medium text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-45"
          >
            Cancel
          </button>
          <button
            type="button"
            disabled={submitting}
            onClick={onSubmit}
            className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3.5 py-1.5 text-[0.78125rem] font-medium text-white transition-colors hover:bg-[var(--accent-hover)] disabled:opacity-50"
          >
            {submitting ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <Check className="h-3.5 w-3.5" />
            )}
            Mark Done
          </button>
        </div>
      </div>
    </div>
  );
}
