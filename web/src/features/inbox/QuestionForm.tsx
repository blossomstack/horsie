import { useState, type KeyboardEvent, type ReactNode } from "react";
import { AlertCircle, Check, CheckCircle2, Loader2, MessageSquarePlus, Pencil, Send } from "lucide-react";
import type { UserInboxAnswer, UserInboxAnswerInput, UserInboxQuestion } from "../../api";
import {
  MAX_KEYBOARD_OPTIONS,
  activeQuestionId,
  answerInputs,
  answerSummary,
  canSavePartial,
  draftFromAnswer,
  dropSavedDrafts,
  initialDrafts,
  isComplete,
  isDraftAnswered,
  notePolicy,
  pickByNumber,
  savedAnswer,
  selectionHint,
  toggleOption,
  type Drafts,
  type PromptKind,
  type QuestionDraft,
} from "./questionModel";

export interface QuestionFormProps {
  /** Used for element ids and test ids. */
  formId: string;
  kind: Exclude<PromptKind, "fyi" | "preV2">;
  questions: UserInboxQuestion[];
  answers?: UserInboxAnswer[];
  /** Disables every control (offline, timed out, busy elsewhere). */
  disabled?: boolean;
  /** Inline error or notice (409, offline, validation). */
  error?: string | null;
  /**
   * Submit answers. `final` is false for "Save progress". Reject to keep the
   * drafts (the caller shows the error).
   */
  onSubmit: (answers: UserInboxAnswerInput[], note: string | undefined, final: boolean) => Promise<void>;
  /** Secondary actions rendered left of Submit (Dismiss, Decline). */
  extraActions?: ReactNode;
  submitLabel?: string;
}

const chipBase =
  "group inline-flex min-h-8 cursor-pointer items-start gap-2 rounded-lg border px-2.5 py-1.5 text-left text-[0.78125rem] transition-colors disabled:cursor-not-allowed disabled:opacity-55";
const chipIdle =
  "border-[var(--border-subtle)] bg-[var(--bg-surface)] text-[var(--text-primary)] hover:border-[var(--border-strong)] hover:bg-[var(--bg-hover)]";
const chipOn =
  "border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--text-primary)] ring-1 ring-[var(--accent)]";

/**
 * One rendering path for inbox questions, legacy Done / Not now, approvals and
 * `ask_user`, in the Inbox and inline in chat. Keyboard: 1–6 pick an option of
 * the focused (or first unanswered) question, Enter submits.
 */
export function QuestionForm({
  formId,
  kind,
  questions,
  answers,
  disabled = false,
  error,
  onSubmit,
  extraActions,
  submitLabel = "Submit",
}: QuestionFormProps) {
  const [drafts, setDrafts] = useState<Drafts>(() => initialDrafts(questions, answers));
  const [note, setNote] = useState("");
  const [noteOpen, setNoteOpen] = useState(false);
  // "final" | "partial" | a legacy option id while in flight.
  const [submitting, setSubmitting] = useState<string | null>(null);
  const [focusedQid, setFocusedQid] = useState<string | null>(null);

  const policy = notePolicy(kind);
  const locked = disabled || submitting !== null;
  const complete = isComplete(questions, answers, drafts);
  const partial = canSavePartial(questions, answers, drafts);
  const denySelected =
    kind === "approval" && drafts[questions[0]?.id]?.optionIds.includes("deny");
  const showNote = policy === "optional" ? noteOpen : policy === "denyReason" && denySelected;
  const noteForSubmit = showNote && note.trim() ? note.trim() : undefined;

  const updateDraft = (qid: string, next: QuestionDraft) => {
    setDrafts((prev) => ({ ...prev, [qid]: next }));
  };

  const submit = async (final: boolean) => {
    if (locked) return;
    if (final ? !complete : !partial) return;
    const inputs = answerInputs(questions, drafts);
    setSubmitting(final ? "final" : "partial");
    try {
      await onSubmit(inputs, noteForSubmit, final);
      if (!final) {
        setDrafts((prev) => dropSavedDrafts(prev, inputs));
      }
    } catch {
      // Keep drafts and note for a retry; the caller renders the error.
    } finally {
      setSubmitting(null);
    }
  };

  const submitLegacy = async (optionId: string) => {
    if (locked) return;
    const q = questions[0];
    if (!q) return;
    setSubmitting(optionId);
    try {
      await onSubmit([{ questionId: q.id, optionIds: [optionId] }], noteForSubmit, true);
    } catch {
      // Caller shows the error.
    } finally {
      setSubmitting(null);
    }
  };

  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (e.defaultPrevented || e.altKey || e.metaKey || e.ctrlKey) {
      // Cmd/Ctrl+Enter submits from a text field.
      if ((e.metaKey || e.ctrlKey) && e.key === "Enter" && kind !== "legacy") {
        e.preventDefault();
        void submit(true);
      }
      return;
    }
    const target = e.target as HTMLElement;
    const inTextField = target.tagName === "TEXTAREA" || target.tagName === "INPUT";
    if (e.key === "Enter") {
      if (target.tagName === "TEXTAREA") return;
      // Enter on an option chip submits (Space toggles it); other buttons keep their native Enter.
      if (target.tagName === "BUTTON" && !target.dataset.chip && !target.dataset.submitOnEnter) {
        return;
      }
      if (kind === "legacy") return;
      e.preventDefault();
      void submit(true);
      return;
    }
    if (inTextField || locked) return;
    if (/^[1-9]$/.test(e.key)) {
      const n = Number(e.key);
      if (n > MAX_KEYBOARD_OPTIONS) return;
      if (kind === "legacy") {
        const opt = questions[0]?.options[n - 1];
        if (opt) {
          e.preventDefault();
          void submitLegacy(opt.id);
        }
        return;
      }
      e.preventDefault();
      setDrafts((prev) => pickByNumber(questions, prev, focusedQid, n));
    }
  };

  const activeQid = activeQuestionId(questions, drafts, focusedQid);

  return (
    <div
      data-testid={`question-form-${formId}`}
      // Focusable so digits/Enter work after clicking anywhere in the form.
      tabIndex={-1}
      onKeyDown={onKeyDown}
      className="mt-3 flex flex-col gap-3 outline-none"
    >
      {kind !== "legacy" &&
        questions.map((q, qi) => {
          const saved = savedAnswer(answers, q.id);
          const draft = drafts[q.id];
          // The approval card's header already says what is being allowed.
          const showPrompt = kind !== "approval" || questions.length > 1;
          if (!draft && saved) {
            return (
              <div
                key={q.id}
                data-testid={`answered-${formId}-${q.id}`}
                className="flex flex-wrap items-center gap-x-2 gap-y-1 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-3 py-2 text-[0.78125rem]"
              >
                <CheckCircle2 className="h-3.5 w-3.5 shrink-0 text-[var(--status-running)]" />
                <span className="text-[var(--text-secondary)]">{q.prompt}</span>
                <span className="font-medium text-[var(--text-primary)]">{answerSummary(saved)}</span>
                <button
                  type="button"
                  disabled={locked}
                  onClick={() => updateDraft(q.id, draftFromAnswer(q, saved))}
                  className="ml-auto inline-flex cursor-pointer items-center gap-1 rounded-md px-1.5 py-0.5 text-[0.71875rem] font-medium text-[var(--accent-text)] hover:bg-[var(--accent-soft)] disabled:opacity-50"
                  aria-label={`Change answer to ${q.prompt}`}
                >
                  <Pencil className="h-3 w-3" />
                  Change
                </button>
              </div>
            );
          }
          if (!draft) return null;
          const isActive = activeQid === q.id && questions.length > 1;
          const promptId = `${formId}-q-${q.id}-prompt`;
          return (
            <div
              key={q.id}
              role="group"
              aria-labelledby={promptId}
              data-question-id={q.id}
              onFocus={() => setFocusedQid(q.id)}
              className={`rounded-lg ${isActive ? "ring-1 ring-[var(--border-strong)] ring-offset-4 ring-offset-[var(--bg-surface-elevated)]" : ""}`}
            >
              <div className="mb-1.5 flex flex-wrap items-baseline gap-x-2">
                {showPrompt ? (
                  <span id={promptId} className="text-[0.8125rem] font-medium text-[var(--text-primary)]">
                    {questions.length > 1 && (
                      <span className="mr-1 text-[var(--text-muted)] tabular-nums">{qi + 1}.</span>
                    )}
                    {q.prompt}
                  </span>
                ) : (
                  <span id={promptId} className="sr-only">
                    {q.prompt}
                  </span>
                )}
                <span className="text-[0.6875rem] text-[var(--text-muted)]">{selectionHint(q)}</span>
              </div>

              {q.options.length > 0 && (
                <div
                  role={q.multi ? "group" : "radiogroup"}
                  aria-labelledby={promptId}
                  className="flex flex-wrap gap-1.5"
                >
                  {q.options.map((opt, oi) => {
                    const on = draft.optionIds.includes(opt.id);
                    const danger = kind === "approval" && opt.id === "deny";
                    return (
                      <button
                        key={opt.id}
                        type="button"
                        role={q.multi ? "checkbox" : "radio"}
                        aria-checked={on}
                        data-chip="true"
                        disabled={locked}
                        title={opt.description}
                        onClick={() => updateDraft(q.id, toggleOption(q, draft, opt.id))}
                        className={`${chipBase} ${
                          on
                            ? danger
                              ? "border-[var(--status-danger)] bg-[var(--status-danger-bg)] text-[var(--status-danger-text)] ring-1 ring-[var(--status-danger)]"
                              : chipOn
                            : chipIdle
                        }`}
                      >
                        <span
                          aria-hidden="true"
                          className={`mt-px inline-flex h-4 w-4 shrink-0 items-center justify-center border text-white ${
                            q.multi ? "rounded" : "rounded-full"
                          } ${
                            on
                              ? danger
                                ? "border-[var(--status-danger)] bg-[var(--status-danger)]"
                                : "border-[var(--accent)] bg-[var(--accent)]"
                              : "border-[var(--border-strong)]"
                          }`}
                        >
                          {on && <Check className="h-2.5 w-2.5 stroke-[3]" />}
                        </span>
                        <span className="min-w-0">
                          <span className="font-medium">{opt.label}</span>
                          {opt.description && (
                            <span className="block text-[0.71875rem] text-[var(--text-secondary)]">
                              {opt.description}
                            </span>
                          )}
                        </span>
                        {oi < MAX_KEYBOARD_OPTIONS && (
                          <kbd
                            aria-hidden="true"
                            className="ml-0.5 mt-px hidden rounded border border-[var(--border-subtle)] bg-[var(--bg-kbd)] px-1 font-mono text-[0.625rem] leading-4 text-[var(--text-muted)] sm:inline"
                          >
                            {oi + 1}
                          </kbd>
                        )}
                      </button>
                    );
                  })}
                  {q.allowOther && (
                    <button
                      type="button"
                      aria-expanded={draft.otherOpen}
                      disabled={locked}
                      // Collapsing discards the text so it isn't sent.
                      onClick={() =>
                        updateDraft(q.id, {
                          ...draft,
                          otherOpen: !draft.otherOpen,
                          otherText: draft.otherOpen ? "" : draft.otherText,
                        })
                      }
                      className={`${chipBase} ${draft.otherOpen || draft.otherText.trim() ? chipOn : chipIdle}`}
                    >
                      Other…
                    </button>
                  )}
                </div>
              )}

              {q.allowOther && draft.otherOpen && (
                <input
                  type="text"
                  value={draft.otherText}
                  disabled={locked}
                  autoFocus={q.options.length > 0}
                  aria-label={q.options.length > 0 ? `Other answer for ${q.prompt}` : `Answer for ${q.prompt}`}
                  placeholder={q.options.length > 0 ? "Other…" : "Type your answer…"}
                  onChange={(e) => updateDraft(q.id, { ...draft, otherText: e.target.value })}
                  className="mt-1.5 w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg-input)] px-2.5 py-1.5 text-[0.78125rem] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:border-[var(--accent)]"
                />
              )}

              {saved && (
                <button
                  type="button"
                  disabled={locked}
                  onClick={() =>
                    setDrafts((prev) => {
                      const next = { ...prev };
                      delete next[q.id];
                      return next;
                    })
                  }
                  className="mt-1 cursor-pointer text-[0.71875rem] text-[var(--text-muted)] hover:text-[var(--text-primary)] disabled:opacity-50"
                >
                  Keep “{answerSummary(saved)}”
                </button>
              )}
            </div>
          );
        })}

      {showNote && (
        <textarea
          rows={2}
          value={note}
          disabled={locked}
          autoFocus={policy === "optional"}
          aria-label={policy === "denyReason" ? "Reason for denying" : "Note"}
          placeholder={policy === "denyReason" ? "Reason for denying (optional)…" : "Add a note (optional)…"}
          onChange={(e) => setNote(e.target.value)}
          className="w-full resize-y rounded-lg border border-[var(--border-strong)] bg-[var(--bg-input)] px-2.5 py-2 text-[0.78125rem] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:border-[var(--accent)]"
        />
      )}

      {error && (
        <div
          role="alert"
          className="flex items-center gap-1.5 rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-2.5 py-1.5 text-[0.75rem] text-[var(--status-danger-text)]"
        >
          <AlertCircle className="h-3.5 w-3.5 shrink-0" />
          <span>{error}</span>
        </div>
      )}

      <div className="flex flex-wrap items-center gap-1.5">
        {kind === "legacy" ? (
          questions[0]?.options.map((opt, oi) => (
            <button
              key={opt.id}
              type="button"
              disabled={locked}
              onClick={() => void submitLegacy(opt.id)}
              className={
                oi === 0
                  ? "inline-flex cursor-pointer items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3 py-1.5 text-[0.75rem] font-medium text-white transition-colors hover:bg-[var(--accent-hover)] disabled:opacity-50"
                  : "inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-[var(--border-strong)] bg-[var(--bg-surface)] px-3 py-1.5 text-[0.75rem] font-medium text-[var(--text-primary)] transition-colors hover:bg-[var(--bg-hover)] disabled:opacity-50"
              }
            >
              {submitting === opt.id ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : oi === 0 ? (
                <Check className="h-3.5 w-3.5" />
              ) : null}
              {opt.label}
            </button>
          ))
        ) : (
          <button
            type="button"
            data-submit-on-enter="true"
            disabled={locked || !complete}
            onClick={() => void submit(true)}
            className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3 py-1.5 text-[0.75rem] font-medium text-white transition-colors hover:bg-[var(--accent-hover)] disabled:cursor-not-allowed disabled:opacity-45"
          >
            {submitting === "final" ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <Send className="h-3.5 w-3.5" />
            )}
            {submitting === "final" ? "Submitting…" : submitLabel}
          </button>
        )}

        {partial && (
          <button
            type="button"
            disabled={locked}
            onClick={() => void submit(false)}
            className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-[var(--border-strong)] bg-[var(--bg-surface)] px-3 py-1.5 text-[0.75rem] font-medium text-[var(--text-primary)] transition-colors hover:bg-[var(--bg-hover)] disabled:opacity-50"
          >
            {submitting === "partial" && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
            Save progress
          </button>
        )}

        {policy === "optional" && !noteOpen && (
          <button
            type="button"
            disabled={locked}
            onClick={() => setNoteOpen(true)}
            className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg px-2 py-1.5 text-[0.75rem] font-medium text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-50"
          >
            <MessageSquarePlus className="h-3.5 w-3.5" />
            Add note
          </button>
        )}

        {extraActions}

        {kind !== "legacy" && questions.length > 0 && (
          <span className="ml-auto hidden text-[0.6875rem] text-[var(--text-muted)] sm:inline">
            {openQuestionCount(questions, drafts) > 0
              ? `${answeredDraftCount(questions, drafts)}/${openQuestionCount(questions, drafts)} answered · 1–6 to pick · Enter to submit`
              : "Enter to submit"}
          </span>
        )}
      </div>
    </div>
  );
}

function openQuestionCount(questions: UserInboxQuestion[], drafts: Drafts): number {
  return questions.filter((q) => q.id in drafts).length;
}

function answeredDraftCount(questions: UserInboxQuestion[], drafts: Drafts): number {
  return questions.filter((q) => isDraftAnswered(drafts[q.id])).length;
}
