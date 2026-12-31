import {
  AlertTriangle,
  Check,
  CheckSquare,
  HelpCircle,
  Loader2,
  ShieldAlert,
  Square,
  Terminal,
  X,
} from "lucide-react";
import { useEffect, useState } from "react";
import type { ApprovalRequest, QuestionRequest } from "../../api";
import type { ApprovalDecision, SubmitQuestionAnswerRequest } from "../../api/chat";
import { formatToolDisplayName } from "./state";

interface AskUserCardProps {
  request: QuestionRequest;
  onSubmit: (requestId: string, answer: SubmitQuestionAnswerRequest) => Promise<void>;
}

export function AskUserCard({ request, onSubmit }: AskUserCardProps) {
  const [selected, setSelected] = useState<string[]>([]);
  const [freeform, setFreeform] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // Reset form only when a genuinely different question arrives
  useEffect(() => {
    setSelected([]);
    setFreeform("");
    setError(null);
    setSubmitting(false);
  }, [request.id]);

  const toggleOption = (id: string) => {
    setError(null);
    if (request.allowMultiple) {
      setSelected((prev) =>
        prev.includes(id) ? prev.filter((item) => item !== id) : [...prev, id],
      );
    } else {
      setSelected((prev) => (prev[0] === id ? [] : [id]));
    }
  };

  const canSubmit =
    selected.length > 0 || (request.allowFreeform && freeform.trim().length > 0);

  const handleSubmit = async (declined = false) => {
    if (submitting) return;
    if (!declined && !canSubmit) return;
    setSubmitting(true);
    setError(null);
    try {
      await onSubmit(request.id, {
        selectedOptions: declined ? [] : selected,
        freeformText: !declined && freeform.trim() ? freeform.trim() : undefined,
        declined,
      });
    } catch (err) {
      // Preserve typed input & selection on failure!
      setError(err instanceof Error ? err.message : "Failed to submit answer. Please retry.");
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div
      role="region"
      aria-label="Agent question"
      className="rounded-xl border border-[var(--accent)]/40 bg-[var(--bg-surface)] p-4 shadow-[var(--shadow-md)]"
    >
      <div className="flex items-start gap-2.5">
        <div className="mt-0.5 flex h-6 w-6 shrink-0 items-center justify-center rounded-md bg-[var(--accent-soft)] text-[var(--accent-text)]">
          <HelpCircle className="h-3.5 w-3.5" />
        </div>
        <div className="min-w-0 flex-1">
          <div className="text-[0.6875rem] font-semibold uppercase tracking-wider text-[var(--accent-text)]">
            Question from agent
          </div>
          <p className="mt-1 text-[0.84375rem] font-medium leading-[1.5] text-[var(--text-primary)] whitespace-pre-wrap">
            {request.prompt}
          </p>
        </div>
      </div>

      {request.options.length > 0 && (
        <div className="mt-3 space-y-1.5">
          {request.options.map((opt) => {
            const isSelected = selected.includes(opt.id);
            return (
              <button
                key={opt.id}
                type="button"
                disabled={submitting}
                onClick={() => toggleOption(opt.id)}
                aria-pressed={isSelected}
                className={`flex w-full items-start gap-2.5 rounded-lg border px-3 py-2 text-left transition-colors ${
                  isSelected
                    ? "border-[var(--accent)] bg-[var(--accent-soft)]"
                    : "border-[var(--border-subtle)] bg-[var(--bg-canvas)] hover:border-[var(--border-strong)] hover:bg-[var(--bg-hover)]"
                }`}
              >
                <span className="mt-0.5 shrink-0 text-[var(--accent-text)]">
                  {request.allowMultiple ? (
                    isSelected ? (
                      <CheckSquare className="h-4 w-4" />
                    ) : (
                      <Square className="h-4 w-4 text-[var(--text-muted)]" />
                    )
                  ) : (
                    <span
                      className={`flex h-4 w-4 items-center justify-center rounded-full border ${
                        isSelected
                          ? "border-[var(--accent)] bg-[var(--accent)] text-white"
                          : "border-[var(--border-strong)]"
                      }`}
                    >
                      {isSelected && <Check className="h-2.5 w-2.5" />}
                    </span>
                  )}
                </span>
                <span className="min-w-0 flex-1">
                  <span className="block text-[0.8125rem] font-medium text-[var(--text-primary)]">
                    {opt.label}
                  </span>
                  {opt.description && (
                    <span className="mt-0.5 block text-[0.75rem] text-[var(--text-secondary)]">
                      {opt.description}
                    </span>
                  )}
                </span>
              </button>
            );
          })}
        </div>
      )}

      {request.allowFreeform && (
        <div className="mt-3">
          <textarea
            value={freeform}
            onChange={(e) => {
              setFreeform(e.target.value);
              setError(null);
            }}
            disabled={submitting}
            rows={2}
            placeholder={
              request.options.length > 0
                ? "Add a note or custom answer (optional)…"
                : "Type your answer…"
            }
            aria-label="Freeform answer"
            className="w-full resize-y rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-input)] px-3 py-2 text-[0.8125rem] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:border-[var(--accent)]"
          />
        </div>
      )}

      {error && (
        <div
          role="alert"
          className="mt-2.5 flex items-center gap-2 rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-3 py-2 text-[0.75rem] text-[var(--status-danger-text)]"
        >
          <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
          <span className="flex-1">{error}</span>
        </div>
      )}

      <div className="mt-3 flex items-center justify-end gap-2">
        <button
          type="button"
          disabled={submitting}
          onClick={() => void handleSubmit(true)}
          className="rounded-lg border border-[var(--border-subtle)] px-3 py-1.5 text-[0.78125rem] font-medium text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-50"
        >
          Decline
        </button>
        <button
          type="button"
          disabled={submitting || !canSubmit}
          onClick={() => void handleSubmit(false)}
          className="inline-flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3.5 py-1.5 text-[0.78125rem] font-medium text-white transition-colors hover:bg-[var(--accent-hover)] disabled:cursor-not-allowed disabled:opacity-50"
        >
          {submitting && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
          <span>Submit</span>
        </button>
      </div>
    </div>
  );
}

interface ApprovalCardProps {
  request: ApprovalRequest;
  onDecide: (requestId: string, decision: ApprovalDecision) => Promise<void>;
}

export function ApprovalCard({ request, onDecide }: ApprovalCardProps) {
  const [submitting, setSubmitting] = useState<string | null>(null);
  const [denyReasonOpen, setDenyReasonOpen] = useState(false);
  const [denyReason, setDenyReason] = useState("");
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    setSubmitting(null);
    setDenyReasonOpen(false);
    setDenyReason("");
    setError(null);
  }, [request.id]);

  const argsObj =
    request.arguments && typeof request.arguments === "object"
      ? (request.arguments as Record<string, unknown>)
      : null;
  const commandStr =
    typeof argsObj?.command === "string"
      ? argsObj.command
      : typeof argsObj?.cmd === "string"
        ? argsObj.cmd
        : null;

  const formattedArgs =
    request.arguments != null
      ? typeof request.arguments === "string"
        ? request.arguments
        : JSON.stringify(request.arguments, null, 2)
      : "";

  const handleDecision = async (key: string, decision: ApprovalDecision) => {
    if (submitting) return;
    setSubmitting(key);
    setError(null);
    try {
      await onDecide(request.id, decision);
    } catch (err) {
      // Restore card & surface inline error on failure!
      setError(
        err instanceof Error ? err.message : "Failed to submit approval decision. Please retry.",
      );
    } finally {
      setSubmitting(null);
    }
  };

  return (
    <div
      role="region"
      aria-label="Tool approval required"
      className="rounded-xl border border-[var(--status-warning-border)] bg-[var(--bg-surface)] p-4 shadow-[var(--shadow-md)]"
    >
      <div className="flex items-start gap-2.5">
        <div className="mt-0.5 flex h-6 w-6 shrink-0 items-center justify-center rounded-md bg-[var(--status-warning-bg)] text-[var(--status-warning)]">
          <ShieldAlert className="h-3.5 w-3.5" />
        </div>
        <div className="min-w-0 flex-1">
          <div className="flex flex-wrap items-center gap-2">
            <span className="text-[0.6875rem] font-semibold uppercase tracking-wider text-[var(--status-warning-text)]">
              Approval Required
            </span>
            <span className="rounded bg-[var(--bg-kbd)] px-1.5 py-0.5 font-mono text-[0.6875rem] font-medium text-[var(--text-primary)]">
              {formatToolDisplayName(request.toolName)}
            </span>
            <span className="rounded bg-[var(--bg-kbd)] px-1.5 py-0.5 text-[0.65625rem] text-[var(--text-muted)]">
              {request.source}
            </span>
          </div>
          {request.reason && (
            <p className="mt-1 text-[0.78125rem] text-[var(--text-secondary)]">{request.reason}</p>
          )}
        </div>
      </div>

      {commandStr ? (
        <div className="mt-3 overflow-hidden rounded-lg border border-[var(--border-subtle)] bg-[#111216] text-zinc-100">
          <div className="flex items-center gap-1.5 border-b border-white/10 px-3 py-1 text-[0.6875rem] text-zinc-400">
            <Terminal className="h-3 w-3" />
            <span>Command</span>
          </div>
          <pre className="m-0 max-h-48 overflow-auto p-3 font-mono text-[0.75rem] leading-[1.5] whitespace-pre-wrap break-all">
            {commandStr}
          </pre>
        </div>
      ) : formattedArgs ? (
        <pre className="mt-3 m-0 max-h-48 overflow-auto rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] p-3 font-mono text-[0.75rem] leading-[1.5] text-[var(--text-primary)]">
          {formattedArgs}
        </pre>
      ) : null}

      {denyReasonOpen && (
        <div className="mt-2.5 flex items-center gap-2">
          <input
            type="text"
            value={denyReason}
            onChange={(e) => setDenyReason(e.target.value)}
            disabled={Boolean(submitting)}
            placeholder="Reason for denying (optional)…"
            aria-label="Deny reason"
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                e.preventDefault();
                void handleDecision("deny", {
                  type: "Deny",
                  value: denyReason.trim() || "Denied by user",
                });
              }
            }}
            className="flex-1 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-input)] px-3 py-1.5 text-[0.78125rem] text-[var(--text-primary)] placeholder:text-[var(--text-muted)]"
          />
          <button
            type="button"
            disabled={Boolean(submitting)}
            onClick={() =>
              void handleDecision("deny", {
                type: "Deny",
                value: denyReason.trim() || "Denied by user",
              })
            }
            className="inline-flex items-center gap-1 rounded-lg bg-[var(--status-danger)] px-3 py-1.5 text-[0.78125rem] font-medium text-white transition-opacity hover:opacity-90 disabled:opacity-50"
          >
            {submitting === "deny" && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
            <span>Confirm Deny</span>
          </button>
          <button
            type="button"
            disabled={Boolean(submitting)}
            onClick={() => setDenyReasonOpen(false)}
            className="inline-flex h-7 w-7 items-center justify-center rounded-md text-[var(--text-muted)] hover:bg-[var(--bg-hover)]"
            aria-label="Cancel deny"
          >
            <X className="h-3.5 w-3.5" />
          </button>
        </div>
      )}

      {error && (
        <div
          role="alert"
          className="mt-2.5 flex items-center gap-2 rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-3 py-2 text-[0.75rem] text-[var(--status-danger-text)]"
        >
          <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
          <span className="flex-1">{error}</span>
        </div>
      )}

      <div className="mt-3 flex flex-wrap items-center justify-end gap-2">
        {!denyReasonOpen && (
          <button
            type="button"
            disabled={Boolean(submitting)}
            onClick={() => setDenyReasonOpen(true)}
            className="rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-3 py-1.5 text-[0.78125rem] font-medium text-[var(--status-danger-text)] transition-opacity hover:opacity-90 disabled:opacity-50"
          >
            Deny
          </button>
        )}
        <button
          type="button"
          disabled={Boolean(submitting)}
          onClick={() => void handleDecision("session", { type: "AllowForSession" })}
          className="inline-flex items-center gap-1.5 rounded-lg border border-[var(--border-strong)] bg-[var(--bg-canvas)] px-3 py-1.5 text-[0.78125rem] font-medium text-[var(--text-primary)] transition-colors hover:bg-[var(--bg-hover)] disabled:opacity-50"
        >
          {submitting === "session" && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
          <span>Allow for Session</span>
        </button>
        <button
          type="button"
          disabled={Boolean(submitting)}
          onClick={() => void handleDecision("once", { type: "AllowOnce" })}
          className="inline-flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3.5 py-1.5 text-[0.78125rem] font-medium text-white transition-colors hover:bg-[var(--accent-hover)] disabled:opacity-50"
        >
          {submitting === "once" && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
          <span>Allow</span>
        </button>
      </div>
    </div>
  );
}
