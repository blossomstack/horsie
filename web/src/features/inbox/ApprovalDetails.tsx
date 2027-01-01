import { useState } from "react";
import { ChevronDown, ChevronUp, Clock, ShieldAlert, Terminal } from "lucide-react";
import type { ApprovalRequest } from "../../api";
import { formatApprovalArgsPreview, formatRemainingCountdown, truncatePreview } from "./inboxUtils";

const PREVIEW_MAX_CHARS = 220;

/** Tool name, reason, command preview and countdown for an approval (inbox and chat). */
export function ApprovalDetails({
  approval,
  expiresAt,
  nowMs,
}: {
  approval: ApprovalRequest;
  expiresAt?: string;
  nowMs?: number;
}) {
  const [expanded, setExpanded] = useState(false);
  const full = formatApprovalArgsPreview(approval.toolName, approval.arguments);
  const preview = truncatePreview(full, PREVIEW_MAX_CHARS);
  const countdown = expiresAt ? formatRemainingCountdown(expiresAt, nowMs ?? Date.now()) : null;
  const timedOut = countdown === "Timed out";
  const isCommand = full.startsWith("$ ");

  return (
    <div className="mt-3 rounded-xl border border-[var(--status-warning-border)] bg-[var(--status-warning-bg)]/45 p-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex min-w-0 items-center gap-1.5 text-[0.75rem] font-semibold text-[var(--text-primary)]">
          <ShieldAlert className="h-3.5 w-3.5 shrink-0 text-[var(--status-warning)]" />
          <span>Allow</span>
          <code className="truncate rounded bg-[var(--bg-surface)] px-1.5 py-0.5 font-mono text-[0.71875rem] text-[var(--text-primary)] ring-1 ring-[var(--border-subtle)]">
            {approval.toolName}
          </code>
          <span>?</span>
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

      {full && (
        <div className="mt-2">
          <div className="overflow-hidden rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-surface)]">
            {isCommand && (
              <div className="flex items-center gap-1.5 border-b border-[var(--border-subtle)] px-2.5 py-1 text-[0.6875rem] text-[var(--text-muted)]">
                <Terminal className="h-3 w-3" />
                Command
              </div>
            )}
            <pre className="m-0 max-h-60 overflow-auto px-2.5 py-2 font-mono text-[0.71875rem] leading-relaxed whitespace-pre-wrap break-all text-[var(--text-primary)]">
              {expanded ? full : preview.text}
            </pre>
          </div>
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
    </div>
  );
}

export function isApprovalTimedOut(expiresAt: string | undefined, nowMs: number): boolean {
  return Boolean(expiresAt) && formatRemainingCountdown(expiresAt as string, nowMs) === "Timed out";
}
