import { useState } from "react";
import { AlertCircle, Check, HelpCircle, Loader2, Send, X } from "lucide-react";
import type { QuestionRequest } from "../../api";
import { submitQuestionAnswer } from "../../api/inbox";

interface InlineQuestionControlsProps {
  question: QuestionRequest;
  onAnswered: () => void;
}

export function InlineQuestionControls({
  question,
  onAnswered,
}: InlineQuestionControlsProps) {
  const [selected, setSelected] = useState<string[]>([]);
  const [freeform, setFreeform] = useState<string>("");
  const [submitting, setSubmitting] = useState<"submit" | "decline" | null>(null);
  const [error, setError] = useState<string | null>(null);

  const showFreeform = question.allowFreeform || question.options.length === 0;
  const trimmedFreeform = freeform.trim();
  const canSubmit = !submitting && (selected.length > 0 || trimmedFreeform.length > 0);

  const toggleOption = (optionId: string) => {
    setError(null);
    setSelected((prev) => {
      if (question.allowMultiple) {
        return prev.includes(optionId)
          ? prev.filter((id) => id !== optionId)
          : [...prev, optionId];
      }
      return prev.includes(optionId) ? [] : [optionId];
    });
  };

  const handleSubmit = async (declined: boolean) => {
    if (submitting) return;
    if (!declined && selected.length === 0 && trimmedFreeform.length === 0) return;

    setSubmitting(declined ? "decline" : "submit");
    setError(null);
    try {
      const res = await submitQuestionAnswer(question.id, {
        selectedOptions: declined ? [] : selected,
        freeformText: declined ? undefined : trimmedFreeform || undefined,
        declined,
      });
      if (!res.delivered) {
        setError("This question is no longer pending.");
      }
      onAnswered();
    } catch (err) {
      // Keep selection & freeform text intact on error!
      setError(err instanceof Error ? err.message : "Failed to submit answer.");
    } finally {
      setSubmitting(null);
    }
  };

  return (
    <div className="mt-3 rounded-xl border border-[var(--accent)]/30 bg-[var(--accent-soft)]/50 p-3">
      <div className="flex items-start gap-2">
        <HelpCircle className="mt-0.5 h-4 w-4 shrink-0 text-[var(--accent-text)]" />
        <p className="m-0 text-[0.8125rem] font-medium text-[var(--text-primary)] whitespace-pre-wrap">
          {question.prompt}
        </p>
      </div>

      {question.options.length > 0 && (
        <div
          role={question.allowMultiple ? "group" : "radiogroup"}
          aria-label={question.prompt}
          className="mt-2.5 flex flex-col gap-1.5"
        >
          {question.options.map((opt) => {
            const isSelected = selected.includes(opt.id);
            return (
              <button
                key={opt.id}
                type="button"
                role={question.allowMultiple ? "checkbox" : "radio"}
                aria-checked={isSelected}
                disabled={Boolean(submitting)}
                onClick={() => toggleOption(opt.id)}
                className={`flex w-full cursor-pointer items-start gap-2.5 rounded-lg border px-3 py-2 text-left transition-colors disabled:opacity-55 ${
                  isSelected
                    ? "border-[var(--accent)] bg-[var(--bg-surface)] ring-1 ring-[var(--accent)]"
                    : "border-[var(--border-subtle)] bg-[var(--bg-surface)] hover:border-[var(--border-strong)] hover:bg-[var(--bg-hover)]"
                }`}
              >
                <span
                  aria-hidden="true"
                  className={`mt-0.5 inline-flex h-4 w-4 shrink-0 items-center justify-center border text-white ${
                    question.allowMultiple ? "rounded" : "rounded-full"
                  } ${
                    isSelected
                      ? "border-[var(--accent)] bg-[var(--accent)]"
                      : "border-[var(--border-strong)] bg-transparent"
                  }`}
                >
                  {isSelected && <Check className="h-2.5 w-2.5 stroke-[3]" />}
                </span>
                <span className="min-w-0 flex-1">
                  <span className="block text-[0.78125rem] font-medium text-[var(--text-primary)]">
                    {opt.label}
                  </span>
                  {opt.description && (
                    <span className="mt-0.5 block text-[0.71875rem] text-[var(--text-secondary)]">
                      {opt.description}
                    </span>
                  )}
                </span>
              </button>
            );
          })}
        </div>
      )}

      {showFreeform && (
        <div className="mt-2.5">
          <textarea
            rows={2}
            value={freeform}
            disabled={Boolean(submitting)}
            onChange={(e) => {
              setFreeform(e.target.value);
              if (error) setError(null);
            }}
            onKeyDown={(e) => {
              if ((e.metaKey || e.ctrlKey) && e.key === "Enter" && canSubmit) {
                e.preventDefault();
                void handleSubmit(false);
              }
            }}
            placeholder={
              question.options.length > 0
                ? "Add a custom response (optional)…"
                : "Type your answer…"
            }
            className="w-full resize-y rounded-lg border border-[var(--border-strong)] bg-[var(--bg-input)] px-2.5 py-2 text-[0.78125rem] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:border-[var(--accent)]"
          />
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
          disabled={!canSubmit}
          onClick={() => void handleSubmit(false)}
          className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3 py-1.5 text-[0.75rem] font-medium text-white transition-colors hover:bg-[var(--accent-hover)] disabled:cursor-not-allowed disabled:opacity-45"
        >
          {submitting === "submit" ? (
            <Loader2 className="h-3.5 w-3.5 animate-spin" />
          ) : (
            <Send className="h-3.5 w-3.5" />
          )}
          Submit Answer
        </button>

        <button
          type="button"
          disabled={Boolean(submitting)}
          onClick={() => void handleSubmit(true)}
          className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-[var(--border-strong)] bg-[var(--bg-surface)] px-3 py-1.5 text-[0.75rem] font-medium text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-45"
        >
          {submitting === "decline" ? (
            <Loader2 className="h-3.5 w-3.5 animate-spin" />
          ) : (
            <X className="h-3.5 w-3.5" />
          )}
          Decline
        </button>
      </div>
    </div>
  );
}
