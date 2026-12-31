import { useState } from "react";
import {
  AlertCircle,
  Check,
  ChevronDown,
  ChevronUp,
  Clock,
  Loader2,
  ShieldAlert,
  ShieldCheck,
  X,
} from "lucide-react";
import type { ApprovalRequest } from "../../api";
import { submitApprovalDecision, type ApprovalDecision } from "../../api/inbox";
import {
  formatApprovalArgsPreview,
  formatRemainingCountdown,
  truncatePreview,
} from "./inboxUtils";

interface InlineApprovalControlsProps {
  approval: ApprovalRequest;
  expiresAt?: string;
  nowMs: number;
  onResolved: () => void;
}

const ARGS_PREVIEW_MAX_CHARS = 180;

export function InlineApprovalControls({
  approval,
  expiresAt,
  nowMs,
  onResolved,
}: InlineApprovalControlsProps) {
  const [expanded, setExpanded] = useState(false);
  const [submitting, setSubmitting] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const fullPreview = formatApprovalArgsPreview(approval.toolName, approval.arguments);
  const preview = truncatePreview(fullPreview, ARGS_PREVIEW_MAX_CHARS);
  const countdown = expiresAt ? formatRemainingCountdown(expiresAt, nowMs) : null;
  const timedOut = countdown === "Timed out";

  const handleDecision = async (key: string, decision: ApprovalDecision) => {
    if (submitting) return;
    setSubmitting(key);
    setError(null);
    try {
      const res = await submitApprovalDecision(approval.id, decision);
      if (!res.delivered) {
        setError("This approval is no longer pending.");
      }
      onResolved();
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to submit approval decision.");
    } finally {
      setSubmitting(null);
    }
  };

  return (
    <div className="mt-3 rounded-xl border border-[var(--status-warning-border)] bg-[var(--status-warning-bg)]/55 p-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-1.5 text-[0.75rem] font-semibold text-[var(--text-primary)]">
          <ShieldAlert className="h-3.5 w-3.5 text-[var(--status-warning)]" />
          <span>Tool approval required:</span>
          <code className="rounded bg-[var(--bg-surface)] px-1.5 py-0.5 font-mono text-[0.71875rem] text-[var(--text-primary)] ring-1 ring-[var(--border-subtle)]">
            {approval.toolName}
          </code>
        </div>

        {countdown && (
          <span
            className={`inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[0.6875rem] font-medium tabular-nums ${
              timedOut
                ? "bg-[var(--status-danger-bg)] text-[var(--status-danger-text)]"
                : "bg-[var(--bg-surface)] text-[var(--status-warning-text)] ring-1 ring-[var(--status-warning-border)]"
            }`}
          >
            <Clock className="h-3 w-3" />
            {countdown}
          </span>
        )}
      </div>

      {approval.reason && (
        <p className="mt-1.5 mb-0 text-[0.75rem] text-[var(--text-secondary)]">{approval.reason}</p>
      )}

      {fullPreview && (
        <div className="mt-2">
          <pre className="m-0 overflow-x-auto rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-2.5 py-2 font-mono text-[0.71875rem] leading-relaxed whitespace-pre-wrap break-all text-[var(--text-primary)]">
            {expanded ? fullPreview : preview.text}
          </pre>
          {preview.truncated && (
            <button
              type="button"
              onClick={() => setExpanded((v) => !v)}
              className="mt-1 inline-flex cursor-pointer items-center gap-1 text-[0.71875rem] font-medium text-[var(--accent-text)] hover:underline"
            >
              {expanded ? (
                <>
                  Show less <ChevronUp className="h-3 w-3" />
                </>
              ) : (
                <>
                  Show full command <ChevronDown className="h-3 w-3" />
                </>
              )}
            </button>
          )}
        </div>
      )}

      {error && (
        <div
          role="alert"
          className="mt-2 flex items-center gap-1.5 rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-2.5 py-1.5 text-[0.75rem] text-[var(--status-danger-text)]"
        >
          <AlertCircle className="h-3.5 w-3.5 shrink-0" />
          <span>{error}</span>
        </div>
      )}

      <div className="mt-3 flex flex-wrap items-center gap-2">
        <button
          type="button"
          disabled={Boolean(submitting) || timedOut}
          onClick={() => void handleDecision("once", { type: "AllowOnce" })}
          className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3 py-1.5 text-[0.75rem] font-medium text-white transition-colors hover:bg-[var(--accent-hover)] disabled:cursor-not-allowed disabled:opacity-50"
        >
          {submitting === "once" ? (
            <Loader2 className="h-3.5 w-3.5 animate-spin" />
          ) : (
            <Check className="h-3.5 w-3.5" />
          )}
          Allow
        </button>

        <button
          type="button"
          disabled={Boolean(submitting) || timedOut}
          onClick={() => void handleDecision("session", { type: "AllowForSession" })}
          className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-[var(--border-strong)] bg-[var(--bg-surface)] px-3 py-1.5 text-[0.75rem] font-medium text-[var(--text-primary)] transition-colors hover:bg-[var(--bg-hover)] disabled:cursor-not-allowed disabled:opacity-50"
        >
          {submitting === "session" ? (
            <Loader2 className="h-3.5 w-3.5 animate-spin" />
          ) : (
            <ShieldCheck className="h-3.5 w-3.5 text-[var(--status-running)]" />
          )}
          Allow for Session
        </button>

        <button
          type="button"
          disabled={Boolean(submitting) || timedOut}
          onClick={() =>
            void handleDecision("deny", { type: "Deny", value: "User denied" })
          }
          className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-3 py-1.5 text-[0.75rem] font-medium text-[var(--status-danger-text)] transition-colors hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
        >
          {submitting === "deny" ? (
            <Loader2 className="h-3.5 w-3.5 animate-spin" />
          ) : (
            <X className="h-3.5 w-3.5" />
          )}
          Deny
        </button>
      </div>
    </div>
  );
}
