import { useEffect, useId, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { Loader2, X } from "lucide-react";

export interface ConfirmDialogProps {
  open: boolean;
  title: string;
  description: ReactNode;
  confirmLabel?: string;
  confirmingLabel?: string;
  cancelLabel?: string;
  tone?: "danger" | "primary";
  error?: string | null;
  onConfirm: () => Promise<void> | void;
  onCancel: () => void;
}

export function ConfirmDialog({
  open,
  title,
  description,
  confirmLabel = "Delete",
  confirmingLabel,
  cancelLabel = "Cancel",
  tone = "danger",
  error: externalError = null,
  onConfirm,
  onCancel,
}: ConfirmDialogProps) {
  const [submitting, setSubmitting] = useState(false);
  const [internalError, setInternalError] = useState<string | null>(null);
  const submittingRef = useRef(false);
  const mountedRef = useRef(true);
  const cancelBtnRef = useRef<HTMLButtonElement | null>(null);
  const previousFocusRef = useRef<HTMLElement | null>(null);
  const titleId = useId();
  const descId = useId();

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // Reset internal state whenever the dialog closes.
  useEffect(() => {
    if (!open) {
      submittingRef.current = false;
      setSubmitting(false);
      setInternalError(null);
    }
  }, [open]);

  // Move focus into the dialog on open (to the safe Cancel button) and restore on close/unmount.
  useEffect(() => {
    if (!open) return;
    previousFocusRef.current =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    cancelBtnRef.current?.focus();
    return () => {
      const prev = previousFocusRef.current;
      previousFocusRef.current = null;
      if (prev && prev.isConnected) {
        prev.focus();
      }
    };
  }, [open]);

  // Escape key cancels unless an async confirmation is in flight.
  useEffect(() => {
    if (!open) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      e.stopPropagation();
      if (!submittingRef.current) {
        onCancel();
      }
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, [open, onCancel]);

  if (!open) return null;

  const displayedError = internalError ?? externalError;
  const resolvedConfirmingLabel =
    confirmingLabel ?? (confirmLabel === "Delete" ? "Deleting…" : `${confirmLabel}…`);

  const handleConfirm = async () => {
    if (submittingRef.current) return;
    submittingRef.current = true;
    setSubmitting(true);
    setInternalError(null);
    try {
      await onConfirm();
    } catch (err) {
      if (mountedRef.current) {
        setInternalError(err instanceof Error ? err.message : "Action failed.");
      }
    } finally {
      submittingRef.current = false;
      if (mountedRef.current) {
        setSubmitting(false);
      }
    }
  };

  const handleCancel = () => {
    if (submittingRef.current) return;
    onCancel();
  };

  const confirmBtnClass =
    tone === "primary"
      ? "inline-flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3.5 py-1.5 text-[0.8125rem] font-medium text-white hover:bg-[var(--accent-hover)] disabled:opacity-50 cursor-pointer disabled:cursor-not-allowed"
      : "inline-flex items-center gap-1.5 rounded-lg bg-[var(--status-danger)] px-3.5 py-1.5 text-[0.8125rem] font-medium text-white transition-opacity hover:opacity-90 disabled:opacity-50 cursor-pointer disabled:cursor-not-allowed";

  const dialog = (
    <div
      role="dialog"
      aria-modal="true"
      aria-labelledby={titleId}
      aria-describedby={descId}
      onClick={(e) => {
        if (e.target === e.currentTarget) handleCancel();
      }}
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[2px]"
    >
      <div
        className="w-full max-w-[25rem] rounded-xl border border-[var(--border-strong)] bg-[var(--bg-surface-elevated)] p-5"
        style={{ boxShadow: "var(--shadow-lg)" }}
      >
        <div className="flex items-start justify-between gap-2">
          <h2 id={titleId} className="text-[0.9375rem] font-semibold text-[var(--text-primary)]">
            {title}
          </h2>
          <button
            type="button"
            disabled={submitting}
            onClick={handleCancel}
            aria-label="Close"
            className="inline-flex h-6 w-6 shrink-0 items-center justify-center rounded-md text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-50 cursor-pointer disabled:cursor-not-allowed"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <div id={descId} className="mt-2 text-[0.8125rem] leading-relaxed text-[var(--text-secondary)]">
          {description}
        </div>

        {displayedError && (
          <p
            role="alert"
            className="mt-3 rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-3 py-2 text-[0.78125rem] text-[var(--status-danger-text)]"
          >
            {displayedError}
          </p>
        )}

        <div className="mt-4 flex items-center justify-end gap-2">
          <button
            ref={cancelBtnRef}
            type="button"
            disabled={submitting}
            onClick={handleCancel}
            className="rounded-lg border border-[var(--border-subtle)] px-3 py-1.5 text-[0.8125rem] font-medium text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-50 cursor-pointer disabled:cursor-not-allowed"
          >
            {cancelLabel}
          </button>
          <button
            type="button"
            disabled={submitting}
            onClick={() => void handleConfirm()}
            className={confirmBtnClass}
          >
            {submitting && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
            {submitting ? resolvedConfirmingLabel : confirmLabel}
          </button>
        </div>
      </div>
    </div>
  );

  return typeof document !== "undefined" ? createPortal(dialog, document.body) : dialog;
}
